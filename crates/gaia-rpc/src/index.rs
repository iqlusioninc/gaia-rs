//! Finds transactions and blocks again, and tells subscribers about new ones
//! (`state/txindex`, `types/event_bus.go`).

use std::path::Path;
use std::sync::Arc;

use ctypes::proto::abci::TxResult;
use gaia_consensus::{Event, RoundState};
use gaia_execution::Stores;
use kvdb::{DbOptions, KvBackend, MemBackend};
use nodestore::state::validator_updates_from_abci;
use rpc::indexer::index_block;
use rpc::{BlockIndexer, EventBus, EventData, TxIndexer};

use crate::encode;

/// Where to find the transactions and blocks with some event or hash, with the keys and
/// values of CometBFT.
#[derive(Debug, Clone)]
pub struct Index {
    pub(crate) txs: Arc<TxIndexer>,
    pub(crate) blocks: Arc<BlockIndexer>,
}

impl Index {
    /// Opens the database `tx_index` in the directory, or creates it.
    pub fn open(dir: &Path) -> Result<Self, String> {
        let options = DbOptions {
            cache_size: 32 << 20,
            ..DbOptions::default()
        };
        let db = kvdb::open_backend(dir, "tx_index", &options)
            .map_err(|e| format!("open tx_index in {}: {e}", dir.display()))?;
        Ok(Self::with(db))
    }

    /// A database in memory.
    #[must_use]
    pub fn in_memory() -> Self {
        Self::with(Arc::new(MemBackend::default()))
    }

    fn with(db: Arc<dyn KvBackend>) -> Self {
        Self {
            txs: Arc::new(TxIndexer::new(Arc::clone(&db))),
            blocks: Arc::new(BlockIndexer::new(db)),
        }
    }
}

/// Adds a block to the index, and then tells the subscribers (`fireEvents`), so that they
/// find it.
pub(crate) fn publish(
    stores: &Stores,
    index: &Index,
    bus: &EventBus,
    height: i64,
) -> Result<(), String> {
    let (block, id) = stores.block(height)?.ok_or("the block is missing")?;
    let response = stores.results(height)?.ok_or("its results are missing")?;
    let block = block.block();
    let txs = (0u32..).zip(block.data.txs.iter().zip(&response.tx_results));
    let txs: Vec<_> = txs
        .map(|(index, (tx, result))| TxResult {
            height,
            index,
            tx: tx.0.clone(),
            result: Some(result.clone()),
        })
        .collect();
    index_block(&index.txs, &index.blocks, height, &response.events, &txs)?;
    if bus.num_clients() == 0 {
        return Ok(());
    }

    let updates = validator_updates_from_abci(&response.validator_updates);
    let validator_updates = updates.map_err(|e| e.to_string())?;
    let events = response.events.clone();
    let count = i64::try_from(txs.len()).unwrap_or(i64::MAX);
    bus.publish_new_block(block.clone(), id, response);
    let header = Box::new(block.header.clone());
    bus.publish_type("NewBlockHeader", EventData::NewBlockHeader { header });
    bus.publish_new_block_events(height, events, count);
    for evidence in &block.evidence.evidence {
        let evidence = Box::new(evidence.clone());
        bus.publish_type("NewEvidence", EventData::NewEvidence { height, evidence });
    }
    for tx in txs {
        bus.publish_tx(tx);
    }
    if !validator_updates.is_empty() {
        let updates = EventData::ValidatorSetUpdates { validator_updates };
        bus.publish_type("ValidatorSetUpdates", updates);
    }
    Ok(())
}

/// Tells the subscribers what happens in consensus.
pub(crate) fn publish_round(bus: &EventBus, rs: &RoundState, event: &Event) {
    if bus.num_clients() == 0 {
        return;
    }
    let (height, round, step) = (rs.height, rs.round, rs.step.as_str().to_owned());
    let place = |step| EventData::RoundState {
        height,
        round,
        step,
    };
    let (name, data) = match event {
        Event::NewRoundStep => ("NewRoundStep", place(step)),
        Event::TimeoutPropose => ("TimeoutPropose", place(step)),
        Event::TimeoutWait => ("TimeoutWait", place(step)),
        Event::Polka => ("Polka", place(step)),
        Event::Lock => ("Lock", place(step)),
        Event::Relock => ("Relock", place(step)),
        Event::Unlock => ("Unlock", place(step)),
        Event::ValidBlock => ("ValidBlock", place(step)),
        Event::NewRound => {
            let (proposer_address, proposer_index) = encode::proposer(&rs.validators);
            let data = EventData::NewRound {
                height,
                round,
                step,
                proposer_address,
                proposer_index,
            };
            ("NewRound", data)
        }
        Event::CompleteProposal => {
            let (Some(block), Some(parts)) = (&rs.proposal_block, &rs.proposal_block_parts) else {
                return;
            };
            let data = EventData::CompleteProposal {
                height,
                round,
                step,
                block_id: block.id(parts),
            };
            ("CompleteProposal", data)
        }
        Event::Vote(vote) => {
            let vote = Box::new(vote.clone());
            ("Vote", EventData::Vote { vote })
        }
    };
    bus.publish_type(name, data);
}
