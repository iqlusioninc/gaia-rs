//! `gaia-rs`: follows the Cosmos Hub over RPC and verifies what it reads.

mod gaia;
mod serve;
mod sync;

use std::iter::zip;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use celestia_core_proto::abci::{Event, ExecTxResult, Validator, VoteInfo};
use clap::{Args, Parser, Subcommand};
use gaia_app::App;
use gaia_verify::chain::{Config, Follower, Verified, now};
use gaia_verify::source::{self, Paced, Rpc};
use gaia_verify::state;
use protobuf_wkt::Timestamp;

/// Wait before asking for a block that does not exist yet.
const TIP_POLL: Duration = Duration::from_secs(2);
/// Failures in a row after which `follow` gives up.
const FAILURES_MAX: u32 = 5;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Trust {
    /// CometBFT RPC server. It is not trusted.
    #[arg(long)]
    rpc: String,
    /// Minimum milliseconds between RPC requests. Zero keeps reads immediate.
    #[arg(long, default_value_t = 0)]
    rpc_interval_ms: u32,
    /// Height of the trusted header.
    #[arg(long)]
    trust_height: i64,
    /// Hash of the trusted header, from a source other than --rpc.
    #[arg(long)]
    trust_hash: String,
    /// How far a header may be ahead of the local clock, in seconds.
    #[arg(long, default_value_t = 10)]
    max_clock_drift_secs: u32,
}

#[derive(Subcommand)]
enum Command {
    /// Verify every block after the trusted header.
    Follow {
        #[command(flatten)]
        trust: Trust,
        /// Stop after this many blocks (default: never).
        #[arg(long)]
        blocks: Option<u64>,
    },
    /// Prove every store root of the state at the trusted height and rebuild
    /// the app hash from them (Gaia v29).
    Stores {
        #[command(flatten)]
        trust: Trust,
    },
    /// Restore the state at the trusted height from a cosmos-sdk snapshot
    /// (Gaia v29).
    Restore {
        #[command(flatten)]
        trust: Trust,
        /// A gaiad snapshots dump .tar.gz file or its unpacked directory.
        #[arg(long)]
        snapshot: PathBuf,
        /// Directory to create for the state.
        #[arg(long)]
        state: PathBuf,
    },
    /// Execute blocks after the trusted height, starting at the matching
    /// Gaia v29 state. Save each block only after the following header
    /// confirms its app hash and transaction results.
    Replay {
        #[command(flatten)]
        trust: Trust,
        /// Directory of the state. It is changed.
        #[arg(long)]
        state: PathBuf,
        /// Stop after this many blocks.
        #[arg(long)]
        blocks: u64,
    },
    /// Execute new blocks as a node does (Gaia v29): check each against the state of
    /// the chain, store it, execute it, and continue after a crash. The blocks come
    /// from the RPC server, or from other nodes over their P2P network (--peer).
    ///
    /// The first time, the trusted height must be the state's. After that, only
    /// blocks that the validators in the stored state signed are executed, and the
    /// trusted header is not used.
    Sync {
        #[command(flatten)]
        trust: Trust,
        /// Directory of the state. It is changed. The blocks are stored in its
        /// directory `node`.
        #[arg(long)]
        state: PathBuf,
        /// Stop after this many blocks (default: never).
        #[arg(long)]
        blocks: Option<u64>,
        /// The height of the chain's first block, from its genesis file.
        #[arg(long, default_value_t = sync::INITIAL_HEIGHT)]
        initial_height: i64,
        #[command(flatten)]
        peers: Box<sync::Peers>,
    },
    /// Run a node of a test network (Gaia v29). Its genesis file must have the app hash
    /// of the state, and the next height as the first one.
    Start {
        /// CometBFT's `genesis.json`. Its `app_state` is not used.
        #[arg(long)]
        genesis: PathBuf,
        /// Directory of the state. It is changed. The blocks are stored in its
        /// directory `node`.
        #[arg(long)]
        state: PathBuf,
        /// Stop after this many blocks (default: never).
        #[arg(long)]
        blocks: Option<u64>,
        #[command(flatten)]
        peers: Box<sync::Peers>,
    },
    /// Execute the blocks of a CometBFT v0.38 node, which connects over the
    /// ABCI socket (Gaia v29). The node must start at the state's height, or
    /// get the state from the snapshot of another one. It cannot validate.
    Serve {
        /// Directory of the state. It is changed.
        #[arg(long)]
        state: PathBuf,
        /// Where to wait for the node (its `proxy_app`). Anyone who can connect
        /// here can change the state.
        #[arg(long, default_value = "127.0.0.1:26658")]
        listen: SocketAddr,
        #[arg(long, default_value = "cosmoshub-4")]
        chain_id: String,
        #[command(flatten)]
        snapshots: serve::SnapshotOptions,
    },
}

impl Trust {
    fn rpc(&self) -> Paced<Rpc> {
        Paced::new(
            Rpc::new(&self.rpc, Duration::from_secs(20)),
            Duration::from_millis(u64::from(self.rpc_interval_ms)),
        )
    }

    fn start(&self) -> Result<(Paced<Rpc>, Follower)> {
        let rpc = self.rpc();
        let follower = self.follower(&rpc)?;
        Ok((rpc, follower))
    }

    fn follower(&self, rpc: &dyn source::Source) -> Result<Follower> {
        let hash = hex::decode(&self.trust_hash).context("--trust-hash")?;
        let config = Config {
            max_clock_drift_ns: i64::from(self.max_clock_drift_secs) * 1_000_000_000,
            ..Config::default()
        };
        Follower::new(rpc, self.trust_height, &hash, config)
    }
}

fn follow(trust: &Trust, blocks: Option<u64>) -> Result<()> {
    let (rpc, mut follower) = trust.start()?;
    let started = Instant::now();
    let (mut done, mut failures) = (0u64, 0u32);
    let mut tip = 0;
    while blocks.is_none_or(|n| done < n) {
        let height = follower.trusted_header()?.height + 1;
        let step = (|| {
            if tip < height {
                tip = source::latest_height(&rpc)?;
            }
            if tip < height {
                return Ok(None);
            }
            follower.advance(&rpc, now()).map(Some)
        })();
        match step {
            Ok(Some(v)) => {
                (done, failures) = (done + 1, 0);
                println!(
                    "verified {} hash={} txs={} app_hash={}",
                    v.height,
                    hex::encode_upper(&v.hash),
                    v.block.data.txs.len(),
                    hex::encode_upper(&v.app_hash)
                );
            }
            Ok(None) => std::thread::sleep(TIP_POLL),
            Err(e) => {
                failures += 1;
                ensure!(failures < FAILURES_MAX, "block {height}: {e:#}");
                eprintln!("block {height}: {e:#} (attempt {failures})");
                std::thread::sleep(TIP_POLL);
            }
        }
    }
    println!("verified {done} blocks in {:.1?}", started.elapsed());
    Ok(())
}

fn stores(trust: &Trust) -> Result<()> {
    let (rpc, mut follower) = trust.start()?;
    // The next header commits to the state at the trusted height.
    let next = follower.advance(&rpc, now())?;
    let roots = state::store_roots(&rpc, &state::STORES_V29, trust.trust_height, &next.app_hash)?;
    for root in &roots {
        println!("{:<24} {}", root.name, hex::encode_upper(root.hash()));
    }
    println!(
        "app hash {} rebuilt from {} stores",
        hex::encode_upper(&next.app_hash),
        roots.len()
    );
    Ok(())
}

fn restore(trust: &Trust, snapshot: &Path, state: &Path) -> Result<()> {
    let (rpc, mut follower) = trust.start()?;
    // The next header commits to the state at the trusted height.
    let next = follower.advance(&rpc, now())?;
    let started = Instant::now();
    let restored = gaia_state::restore(
        snapshot,
        trust.trust_height,
        &next.app_hash,
        &state::STORES_V29,
        state,
    )?;
    println!("restored in {:.1?}", started.elapsed());

    let started = Instant::now();
    let store = gaia_state::open(state, &state::STORES_V29)?;
    let commit = store.last_commit_id()?;
    ensure!(commit == restored.commit, "the state reopens as {commit:?}");
    println!("reopened in {:.1?}", started.elapsed());

    for (name, nodes) in &restored.nodes {
        println!("{name:<24} {nodes:>12} nodes");
    }
    for (name, codes) in &restored.codes {
        println!("{name:<24} {:>12} codes", codes.len());
    }
    println!(
        "state {} app hash {}",
        commit.version,
        hex::encode_upper(commit.hash)
    );
    Ok(())
}

/// The block in the form the state machine executes.
fn to_execute(verified: &Verified) -> Result<gaia_app::Block> {
    let block = &verified.block;
    let header = &block.header;
    let commit = block.last_commit.as_ref().context("no last commit")?;
    let validators = &verified.last_validators.validators;
    ensure!(
        commit.signatures.len() == validators.len(),
        "the last commit is not from the last validators"
    );
    let last_commit = zip(&commit.signatures, validators)
        .map(|(signature, validator)| VoteInfo {
            validator: Some(Validator {
                address: validator.address.clone(),
                power: validator.voting_power,
            }),
            block_id_flag: signature.block_id_flag.into(),
        })
        .collect();
    Ok(gaia_app::Block {
        header: sdk::Header {
            chain_id: header.chain_id.clone(),
            height: header.height,
            time: Timestamp {
                seconds: header.time.seconds,
                nanos: header.time.nanos,
            },
            proposer_address: header.proposer_address.clone(),
            hash: verified.hash.clone(),
            app_hash: header.app_hash.clone(),
            next_validators_hash: header.next_validators_hash.clone(),
        },
        last_commit,
        txs: block.data.txs.iter().map(|tx| tx.0.clone()).collect(),
        misbehavior: ctypes::evidence::evidence_list_to_abci(&block.evidence.evidence),
    })
}

/// Prints the first event that differs from the server's, if any does.
fn report_events(ours: &[Event], expected: &[Event]) -> bool {
    let longest = ours.len().max(expected.len());
    let Some(i) = (0..longest).find(|i| ours.get(*i) != expected.get(*i)) else {
        return true;
    };
    eprintln!("event {i}: {:?}", ours.get(i));
    eprintln!("the server's: {:?}", expected.get(i));
    false
}

fn replay(trust: &Trust, state: &Path, blocks: u64) -> Result<()> {
    let (rpc, mut follower) = trust.start()?;
    let mut app = App::open(state, &state::STORES_V29)?;
    ensure!(
        app.height() == trust.trust_height,
        "the state is at height {}, not {}",
        app.height(),
        trust.trust_height
    );
    let mut next = follower.advance(&rpc, now())?;
    let mut done = 0;
    while done < blocks {
        let started = Instant::now();
        let executed = app.execute(&to_execute(&next)?).with_context(|| {
            format!(
                "executed {done} blocks, but not {}; the state is unchanged by it",
                next.height
            )
        })?;
        let took = started.elapsed();
        let height = next.height;
        next = follower.advance(&rpc, now())?;
        let results = next.previous_results();
        if ctypes::results_hash(&executed.tx_results) != next.block.header.last_results_hash {
            for (i, (ours, expected)) in zip(&executed.tx_results, results).enumerate() {
                let result = |r: &ExecTxResult| (r.code, r.gas_wanted, r.gas_used, r.data.clone());
                if result(ours) != result(expected) {
                    eprintln!("transaction {i}: {:?} {}", result(ours), ours.log);
                    eprintln!("not: {:?}", result(expected));
                    report_events(&ours.events, &expected.events);
                }
            }
            bail!("the transactions of block {height} have other results");
        }
        if next.app_hash != executed.app_hash {
            for (name, root) in app.store_roots()? {
                eprintln!("{name:<24} {}", hex::encode_upper(root));
            }
            bail!(
                "block {height} gives app hash {}, not {}",
                hex::encode_upper(executed.app_hash),
                hex::encode_upper(&next.app_hash)
            );
        }
        // No header commits to these, so a difference is not an error.
        let mut same = report_events(&executed.events, next.previous_events());
        for (ours, expected) in zip(&executed.tx_results, results) {
            same &= report_events(&ours.events, &expected.events);
        }
        app.commit()?;
        done += 1;
        println!(
            "executed {height} app_hash={} txs={} events={}{} in {took:.1?}",
            hex::encode_upper(executed.app_hash),
            executed.tx_results.len(),
            executed.events.len(),
            if same {
                ""
            } else {
                " (differ from the server's)"
            },
        );
    }
    println!("executed {done} blocks; the state is at {}", app.height());
    Ok(())
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Follow { trust, blocks } => follow(&trust, blocks),
        Command::Stores { trust } => stores(&trust),
        Command::Restore {
            trust,
            snapshot,
            state,
        } => restore(&trust, &snapshot, &state),
        Command::Replay {
            trust,
            state,
            blocks,
        } => replay(&trust, &state, blocks),
        Command::Sync {
            trust,
            state,
            blocks,
            initial_height,
            peers,
        } => sync::sync(&trust, &state, blocks, initial_height, *peers),
        Command::Start {
            genesis,
            state,
            blocks,
            peers,
        } => sync::from_genesis(&genesis, &state, blocks, *peers),
        Command::Serve {
            state,
            listen,
            chain_id,
            snapshots,
        } => serve::serve(&state, &chain_id, listen, snapshots),
    }
}

#[cfg(test)]
mod archive_tests {
    use super::*;

    #[test]
    fn trust_settings_accept_a_request_interval() -> Result<()> {
        let args = [
            "gaia-rs",
            "stores",
            "--rpc",
            "https://example.com",
            "--trust-height",
            "10",
            "--trust-hash",
            "01",
        ];
        let parse =
            |extra: &[&str]| Cli::try_parse_from(args.into_iter().chain(extra.iter().copied()));
        let Command::Stores { trust } = parse(&[])?.command else {
            anyhow::bail!("expected stores")
        };
        assert_eq!(trust.rpc_interval_ms, 0);
        let Command::Stores { trust } = parse(&["--rpc-interval-ms", "1500"])?.command else {
            anyhow::bail!("expected stores")
        };
        assert_eq!(trust.rpc_interval_ms, 1500);
        assert!(parse(&["--rpc-interval-ms", "-1"]).is_err());
        assert!(parse(&["--rpc-interval-ms", "4294967296"]).is_err());
        Ok(())
    }

    #[test]
    fn sync_uses_the_configured_archive_for_the_checkpoint() -> Result<()> {
        let cli = Cli::try_parse_from([
            "gaia-rs",
            "sync",
            "--rpc",
            "https://example.com",
            "--trust-height",
            "10",
            "--trust-hash",
            &"01".repeat(32),
            "--state",
            "state",
            "--rpc-interval-ms",
            "1500",
        ])?;
        let Command::Sync { trust, .. } = cli.command else {
            anyhow::bail!("expected sync")
        };
        assert_eq!(trust.rpc_interval_ms, 1500);
        let checkpoint = |path: &str| anyhow::bail!("recorded {path}");
        let rpc = Paced::new(checkpoint, Duration::ZERO);
        let Err(err) = trust.follower(&rpc) else {
            anyhow::bail!("missing checkpoint")
        };
        assert!(format!("{err:#}").contains("recorded /commit?height=10"));
        Ok(())
    }
}
