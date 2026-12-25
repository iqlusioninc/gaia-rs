//! `gaia-rs`: follows the Cosmos Hub over RPC and verifies what it reads.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use clap::{Args, Parser, Subcommand};
use gaia_verify::chain::{Config, Follower, now};
use gaia_verify::source::{self, Rpc};
use gaia_verify::state;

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
        /// Directory of an unpacked `gaiad snapshots dump` archive. It is not
        /// trusted.
        #[arg(long)]
        snapshot: PathBuf,
        /// Directory to create for the state.
        #[arg(long)]
        state: PathBuf,
    },
}

impl Trust {
    fn start(&self) -> Result<(Rpc, Follower)> {
        let rpc = Rpc::new(&self.rpc, Duration::from_secs(20));
        let hash = hex::decode(&self.trust_hash).context("--trust-hash")?;
        let config = Config {
            max_clock_drift_ns: i64::from(self.max_clock_drift_secs) * 1_000_000_000,
            ..Config::default()
        };
        let follower = Follower::new(&rpc, self.trust_height, &hash, config)?;
        Ok((rpc, follower))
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
                    v.txs,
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

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Follow { trust, blocks } => follow(&trust, blocks),
        Command::Stores { trust } => stores(&trust),
        Command::Restore {
            trust,
            snapshot,
            state,
        } => restore(&trust, &snapshot, &state),
    }
}
