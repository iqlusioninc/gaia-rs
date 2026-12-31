//! `gaia-rs sync`: a node that gets its blocks from other nodes or an RPC server.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, ensure};
use consensus::FileWal;
use cosmos_sdk_comet_consensus::{Blocks as _, Proposed};
use cosmos_sdk_comet_execution::{
    Application as _, Config, Executor, Stores, after_snapshot, at_genesis,
};
use cosmos_sdk_comet_network::{Discovery, Mempool, Node, NodeKey, Role};
use cosmos_sdk_comet_rpc::{Index, Server};
use ctypes::PubKey;
use gaia_app::App;
use gaia_verify::CHAIN_ID;
use gaia_verify::chain::{now, signed_block};
use gaia_verify::source::{self, Source};
use gaia_verify::state::STORES_V29;
use nodestore::GenesisDoc;
use privval::{FilePv, PrivValidator as _};

use crate::gaia::Gaia;
use crate::{FAILURES_MAX, TIP_POLL, Trust};

/// The first block of cosmoshub-4.
pub(crate) const INITIAL_HEIGHT: i64 = 5_200_791;

/// Stores the state of the chain after the trusted block, which is the last one
/// that the application executed.
fn start(
    trust: &Trust,
    rpc: &dyn Source,
    stores: &Stores,
    height: i64,
    initial_height: i64,
) -> Result<()> {
    ensure!(
        height == trust.trust_height,
        "the state is at height {height}, not {}",
        trust.trust_height
    );
    let mut follower = trust.follower(rpc)?;
    let last = follower.trusted_block();
    // This also checks the parameters.
    follower.advance(rpc, now())?;
    let next = follower.trusted_block();
    let params = source::consensus_params(rpc, height + 1)?;
    ensure!(
        next.header()
            .is_some_and(|h| h.consensus_hash == params.hash()),
        "consensus params do not match header {}",
        height + 1
    );
    follower.advance(rpc, now())?;
    let after_next = follower.trusted_block();
    let state = after_snapshot(initial_height, &last, &next, &after_next, params)
        .context("incomplete headers")?;
    let commit = last.signed_header.and_then(|signed| signed.commit);
    stores
        .start(&state, commit.as_ref())
        .map_err(|e| anyhow!(e))
}

/// Fetches, checks, stores and executes the next block, if there is one.
fn step(rpc: &dyn Source, tip: &mut i64, node: &mut Executor<Gaia, Mempool>) -> Result<bool> {
    let chain = node.chain();
    let height = chain.last_block_height + 1;
    if *tip < height {
        *tip = source::latest_height(rpc)?;
    }
    if *tip < height {
        return Ok(false);
    }
    let commit = source::signed_header(rpc, height)?.commit;
    let commit = commit.context("no commit")?;
    // All signatures, because a block that this node proposes would have them.
    let id = &commit.block_id;
    ctypes::verify_commit(CHAIN_ID, &chain.validators, id, height, &commit)
        .map_err(|e| anyhow!("commit: {e}"))?;
    let (block, parts) = signed_block(rpc, height, id)?;
    let block = Arc::new(Proposed::new(block).map_err(|e| anyhow!("{e}"))?);
    node.validate_block(&chain, &block)
        .map_err(|e| anyhow!("invalid block: {e}"))?;

    // The node must stop if these fail.
    node.save_block(&block, &parts, commit)?;
    node.apply_block(&chain, &block, &parts)?;
    print_executed(node, &block);
    Ok(true)
}

/// Other nodes.
#[derive(clap::Args)]
pub(crate) struct Peers {
    /// Get the blocks from this node, `id@host:port`, over the P2P network of
    /// CometBFT. May be repeated. The RPC server is then only used the first time.
    #[arg(long = "peer")]
    peers: Vec<String>,
    /// Ask this node, `id@host:port`, for others to connect to. May be repeated.
    #[arg(long = "seed")]
    seeds: Vec<String>,
    /// Find more nodes by asking those that are connected, and tell them of others.
    /// `--seed` does this too.
    #[arg(long)]
    discover: bool,
    /// Also find nodes with addresses that are not public.
    #[arg(long)]
    allow_private_ip: bool,
    /// Let other nodes connect here and give them blocks, for example
    /// `tcp://0.0.0.0:26656`.
    #[arg(long)]
    listen: Option<String>,
    /// Tell other nodes to connect here instead, for example if this one is behind a
    /// router: `203.0.113.7:26656`.
    #[arg(long, requires = "listen")]
    external_address: Option<String>,
    /// Answer clients here, as the RPC server of CometBFT does, for example at
    /// `127.0.0.1:26657`. Whoever can connect can ask for much and submit transactions.
    #[arg(long)]
    rpc_listen: Option<SocketAddr>,
    /// The name that other nodes see.
    #[arg(long, default_value = "gaia-rs")]
    moniker: String,
    /// Connect with several nodes that have the same IP address.
    #[arg(long)]
    allow_duplicate_ip: bool,
    /// Take part as the validator with this key, CometBFT's `priv_validator_key.json`.
    /// No other node may use the key: signing twice costs the validator its place and
    /// part of its stake. Only for test networks so far.
    #[arg(long, requires = "validator_state")]
    validator_key: Option<PathBuf>,
    /// What the validator signed last, CometBFT's `priv_validator_state.json`.
    #[arg(long, requires = "validator_key")]
    validator_state: Option<PathBuf>,
}

/// Loads the key that identifies this node to others, or makes one.
fn node_key(path: &Path) -> Result<NodeKey> {
    if !path.exists() {
        let key = NodeKey::generate();
        key.save(path).map_err(|e| anyhow!("{e}"))?;
    }
    NodeKey::load(path).map_err(|e| anyhow!("{}: {e}", path.display()))
}

/// Gets the blocks that other nodes have, and then follows the validators or is one.
fn from_peers(
    peers: Peers,
    dir: &Path,
    blocks: Option<u64>,
    mut executor: Executor<Gaia, Mempool>,
) -> Result<(u64, i64)> {
    let chain_id = executor.state().chain_id.clone();
    let signer = match (peers.validator_key, peers.validator_state) {
        (Some(key), Some(state)) => {
            Some(FilePv::load(key, state).map_err(|e| anyhow!("the validator's files: {e}"))?)
        }
        _ => None,
    };
    let node_key = node_key(&dir.join("node_key.json"))?;
    // A node that is no validator has a key of its own, which no one else needs to know.
    let public_key = match &signer {
        Some(signer) => signer.pub_key()?,
        None => PubKey::Ed25519(node_key.public_key()),
    };
    let log = dir.join("consensus");
    std::fs::create_dir_all(&log)?;
    let role = Role {
        config: cosmos_sdk_comet_consensus::Config::default(),
        log: Box::new(FileWal::open(log.join("wal"), now()).map_err(|e| anyhow!("{e}"))?),
        signer: signer.map(|signer| Box::new(signer) as _),
    };
    let config = cosmos_sdk_comet_network::Config {
        node_version: concat!("gaia-rs-", env!("CARGO_PKG_VERSION")).into(),
        chain_id,
        app_version: executor.state().version.app,
        moniker: peers.moniker,
        key: node_key,
        listen: peers.listen,
        external: peers.external_address,
        peers: peers.peers,
        discovery: (peers.discover || !peers.seeds.is_empty()).then(|| Discovery {
            seeds: peers.seeds,
            file: Some(dir.join("addrbook.json")),
            private_addresses: peers.allow_private_ip,
        }),
        allow_duplicate_ip: peers.allow_duplicate_ip,
        rpc: peers.rpc_listen.map(|address| format!("tcp://{address}")),
    };
    let queries = executor.app().queries();
    let mut last = executor.state().last_block_height;
    let mut node = Node::start(executor, role, config)?;
    if let Some(address) = node.network().address() {
        println!("listening as {address}");
    }
    // It must stop before the node, whose databases it reads.
    let server = match peers.rpc_listen {
        Some(address) => {
            let config = cosmos_sdk_comet_rpc::Config::new(address);
            let index = Index::open(dir).map_err(|e| anyhow!(e))?;
            let server = Server::start(config, node.view(), queries, public_key, index)?;
            node.listen(server.listener());
            println!("answering clients on {}", server.address());
            Some(server)
        }
        None => None,
    };
    let mut done = 0;
    while blocks.is_none_or(|n| done < n) {
        if node.step(Duration::from_secs(10))? {
            let executor = node.executor().context("the node halted")?;
            last = executor.state().last_block_height;
            let block = executor.stores().block(last).map_err(|e| anyhow!(e))?;
            print_executed(executor, &block.context("no block")?.0);
            if let Some(server) = &server {
                server.publish(last);
            }
            done += 1;
        } else {
            let connected = node.network().peers();
            let highest = node.sync_status().map_or_else(
                || "consensus runs".to_owned(),
                |status| format!("the highest has {}", status.highest),
            );
            println!(
                "waiting for block {}; {connected} peers, {highest}",
                last + 1
            );
        }
    }
    Ok((done, last))
}

fn print_executed(node: &Executor<Gaia, Mempool>, block: &Proposed) {
    println!(
        "executed {} app_hash={} txs={}",
        node.state().last_block_height,
        hex::encode_upper(&node.state().app_hash),
        block.block().data.txs.len(),
    );
}

/// Prints what the network and the stores report. `RUST_LOG` selects more.
fn log() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}

/// Runs a node of a network whose genesis file has the app hash of the state in `dir`.
pub(crate) fn from_genesis(
    genesis: &Path,
    dir: &Path,
    blocks: Option<u64>,
    peers: Peers,
) -> Result<()> {
    log();
    let app = App::open(dir, &STORES_V29)?;
    let stores = Stores::open(&dir.join("node")).map_err(|e| anyhow!(e))?;
    let json = std::fs::read(genesis).with_context(|| genesis.display().to_string())?;
    let genesis = GenesisDoc::from_json(&json, now()).map_err(|e| anyhow!("{e}"))?;
    match stores.state().map_err(|e| anyhow!(e))? {
        Some(state) => ensure!(
            state.chain_id == genesis.chain_id,
            "the state is that of {}",
            state.chain_id
        ),
        None => {
            let height = app.height();
            ensure!(
                height > 0 && height + 1 == genesis.initial_height,
                "the state is at height {height}, and the first block is {}",
                genesis.initial_height
            );
            let state = at_genesis(&genesis).map_err(|e| anyhow!(e))?;
            stores.start(&state, None).map_err(|e| anyhow!(e))?;
        }
    }
    let app = Gaia::new(app, dir, genesis.chain_id);
    let node = Executor::open(app, Mempool::default(), stores, Config::new(now))?;
    let (done, last) = from_peers(peers, &dir.join("node"), blocks, node)?;
    println!("executed {done} blocks; the state is at {last}");
    Ok(())
}

pub(crate) fn sync(
    trust: &Trust,
    dir: &Path,
    blocks: Option<u64>,
    initial_height: i64,
    peers: Peers,
) -> Result<()> {
    log();
    let alone = peers.peers.is_empty()
        && peers.seeds.is_empty()
        && !peers.discover
        && peers.listen.is_none();
    ensure!(
        !alone || peers.rpc_listen.is_none(),
        "--rpc-listen needs --peer, --seed, --discover or --listen: only a node of the P2P network answers clients"
    );
    let app = App::open(dir, &STORES_V29)?;
    let stores = Stores::open(&dir.join("node")).map_err(|e| anyhow!(e))?;
    // The checkpoint and block requests share the archive's request interval.
    let rpc = trust.rpc();
    if stores.state().map_err(|e| anyhow!(e))?.is_none() {
        start(trust, &rpc, &stores, app.height(), initial_height)?;
    }
    let app = Gaia::new(app, dir, CHAIN_ID.to_owned());
    let mut node = Executor::open(app, Mempool::default(), stores, Config::new(now))?;
    println!("the state is at {}", node.state().last_block_height);

    let (done, last) = if alone {
        let done = from_rpc(&rpc, blocks, &mut node)?;
        (done, node.state().last_block_height)
    } else {
        from_peers(peers, &dir.join("node"), blocks, node)?
    };
    println!("executed {done} blocks; the state is at {last}");
    Ok(())
}

/// Executes the blocks that the RPC server has.
fn from_rpc(
    rpc: &dyn Source,
    blocks: Option<u64>,
    node: &mut Executor<Gaia, Mempool>,
) -> Result<u64> {
    let (mut done, mut failures, mut tip) = (0, 0, 0);
    while blocks.is_none_or(|n| done < n) {
        match step(rpc, &mut tip, node) {
            Ok(true) => (done, failures) = (done + 1, 0),
            Ok(false) => std::thread::sleep(TIP_POLL),
            Err(e) => {
                let height = node.state().last_block_height + 1;
                failures += 1;
                let halted = e.is::<cosmos_sdk_comet_consensus::Halt>();
                ensure!(!halted && failures < FAILURES_MAX, "block {height}: {e:#}");
                eprintln!("block {height}: {e:#} (attempt {failures})");
                std::thread::sleep(TIP_POLL);
            }
        }
    }
    Ok(done)
}
