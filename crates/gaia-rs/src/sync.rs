//! `gaia-rs sync`: a node that gets its blocks from an RPC server.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context as _, Result, anyhow, ensure};
use gaia_app::App;
use gaia_consensus::{Blocks as _, Proposed};
use gaia_execution::{Config, Executor, Gaia, Stores, after_snapshot};
use gaia_verify::CHAIN_ID;
use gaia_verify::chain::{now, signed_block};
use gaia_verify::source::{self, Rpc};
use gaia_verify::state::STORES_V29;

use crate::{FAILURES_MAX, TIP_POLL, Trust};

/// The first block of cosmoshub-4.
pub(crate) const INITIAL_HEIGHT: i64 = 5_200_791;

/// Stores the state of the chain after the trusted block, which is the last one
/// that the application executed.
fn start(trust: &Trust, stores: &Stores, height: i64, initial_height: i64) -> Result<()> {
    ensure!(
        height == trust.trust_height,
        "the state is at height {height}, not {}",
        trust.trust_height
    );
    let (rpc, mut follower) = trust.start()?;
    let last = follower.trusted_block();
    // This also checks the parameters.
    follower.advance(&rpc, now())?;
    let next = follower.trusted_block();
    let params = source::consensus_params(&rpc, height + 1)?;
    ensure!(
        next.header()
            .is_some_and(|h| h.consensus_hash == params.hash()),
        "consensus params do not match header {}",
        height + 1
    );
    follower.advance(&rpc, now())?;
    let after_next = follower.trusted_block();
    let state = after_snapshot(initial_height, &last, &next, &after_next, params)
        .context("incomplete headers")?;
    let commit = last.signed_header.and_then(|signed| signed.commit);
    stores
        .start(&state, commit.as_ref())
        .map_err(|e| anyhow!(e))
}

/// Fetches, checks, stores and executes the next block, if there is one.
fn step(rpc: &Rpc, tip: &mut i64, node: &mut Executor<Gaia>) -> Result<bool> {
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

    let started = Instant::now();
    // The node must stop if these fail.
    node.save_block(&block, &parts, commit)?;
    node.apply_block(&chain, &block, &parts)?;
    println!(
        "executed {height} app_hash={} txs={} in {:.1?}",
        hex::encode_upper(&node.state().app_hash),
        block.block().data.txs.len(),
        started.elapsed()
    );
    Ok(true)
}

pub(crate) fn sync(
    trust: &Trust,
    dir: &Path,
    blocks: Option<u64>,
    initial_height: i64,
) -> Result<()> {
    let app = App::open(dir, &STORES_V29)?;
    let stores = Stores::open(&dir.join("node")).map_err(|e| anyhow!(e))?;
    if stores.state().map_err(|e| anyhow!(e))?.is_none() {
        start(trust, &stores, app.height(), initial_height)?;
    }
    let app = Gaia::new(app, CHAIN_ID.to_owned());
    let mut node = Executor::open(app, (), stores, Config::new(now))?;
    println!("the state is at {}", node.state().last_block_height);

    let rpc = trust.rpc();
    let (mut done, mut failures, mut tip) = (0, 0, 0);
    while blocks.is_none_or(|n| done < n) {
        match step(&rpc, &mut tip, &mut node) {
            Ok(true) => (done, failures) = (done + 1, 0),
            Ok(false) => std::thread::sleep(TIP_POLL),
            Err(e) => {
                let height = node.state().last_block_height + 1;
                failures += 1;
                let halted = e.is::<gaia_consensus::Halt>();
                ensure!(!halted && failures < FAILURES_MAX, "block {height}: {e:#}");
                eprintln!("block {height}: {e:#} (attempt {failures})");
                std::thread::sleep(TIP_POLL);
            }
        }
    }
    println!(
        "executed {done} blocks; the state is at {}",
        node.state().last_block_height
    );
    Ok(())
}
