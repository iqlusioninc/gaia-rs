//! What a node has on disk besides the application's state.

use std::path::Path;
use std::sync::Arc;

use ctypes::proto::abci::ResponseFinalizeBlock;
use ctypes::{BlockId, BlockMeta, Commit, ConsensusParams, Part, ValidatorSet};
use gaia_consensus::Proposed;
use kvdb::{DbOptions, KvBackend, MemBackend};
use nodestore::{BlockStore, State, StateStore};

/// Databases for the blocks, the state of the chain and evidence, with the keys and
/// values of CometBFT.
#[derive(Debug, Clone)]
pub struct Stores {
    pub(crate) blocks: BlockStore,
    pub(crate) states: StateStore,
    pub(crate) evidence: Arc<dyn KvBackend>,
}

impl Stores {
    /// Opens the databases in the directory, or creates them.
    pub fn open(dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let options = DbOptions {
            cache_size: 32 << 20,
            ..DbOptions::default()
        };
        let open = |name| {
            kvdb::open_backend(dir, name, &options)
                .map_err(|e| format!("open {name} in {}: {e}", dir.display()))
        };
        Self::with(open("blockstore")?, open("state")?, open("evidence")?)
    }

    /// Databases in memory.
    pub fn in_memory() -> Result<Self, String> {
        let new = || Arc::new(MemBackend::default());
        Self::with(new(), new(), new())
    }

    pub(crate) fn with(
        blocks: Arc<dyn KvBackend>,
        states: Arc<dyn KvBackend>,
        evidence: Arc<dyn KvBackend>,
    ) -> Result<Self, String> {
        Ok(Self {
            blocks: BlockStore::new(blocks).map_err(|e| e.to_string())?,
            states: StateStore::new(states),
            evidence,
        })
    }

    /// The state after the last block, or `None` if there never was one.
    pub fn state(&self) -> Result<Option<State>, String> {
        self.states.load().map_err(|e| e.to_string())
    }

    /// Starts with a state that is not from executing blocks here: one from
    /// [`at_genesis`](crate::at_genesis), or from
    /// [`after_snapshot`](crate::after_snapshot) with the commit for its last
    /// block.
    pub fn start(&self, state: &State, commit: Option<&Commit>) -> Result<(), String> {
        if self.state()?.is_some() || !self.blocks.is_empty() {
            return Err("there is a state already".into());
        }
        if state.last_block_height == 0 {
            return self.states.save(state).map_err(|e| e.to_string());
        }
        let commit = commit
            .filter(|commit| commit.block_id == state.last_block_id)
            .ok_or("no commit for the last block")?;
        self.blocks
            .save_seen_commit(state.last_block_height, commit)
            .map_err(|e| e.to_string())?;
        // Last, because the state is what shows that this was done.
        self.states.bootstrap(state).map_err(|e| e.to_string())
    }

    /// The heights of the first and last block, or zeros if there is none.
    #[must_use]
    pub fn heights(&self) -> (i64, i64) {
        (self.blocks.base(), self.blocks.height())
    }

    /// The header of the block, with its identifier and size.
    pub fn meta(&self, height: i64) -> Result<Option<BlockMeta>, String> {
        let meta = self.blocks.load_block_meta(height);
        meta.map_err(|e| e.to_string())
    }

    /// The same for the block with this hash.
    pub fn meta_by_hash(&self, hash: &[u8]) -> Result<Option<BlockMeta>, String> {
        let meta = self.blocks.load_block_meta_by_hash(hash);
        meta.map_err(|e| e.to_string())
    }

    /// The commit that this node saw for the block.
    pub fn seen_commit(&self, height: i64) -> Result<Option<Commit>, String> {
        let commit = self.blocks.load_seen_commit(height);
        commit.map_err(|e| e.to_string())
    }

    /// The validators that agree on the block at this height.
    pub fn validators(&self, height: i64) -> Result<ValidatorSet, String> {
        let validators = self.states.load_validators(height);
        validators.map_err(|e| e.to_string())
    }

    /// The parameters for the block at this height.
    pub fn params(&self, height: i64) -> Result<ConsensusParams, String> {
        let params = self.states.load_consensus_params(height);
        params.map_err(|e| e.to_string())
    }

    /// What the application answered when it executed the block.
    pub fn results(&self, height: i64) -> Result<Option<ResponseFinalizeBlock>, String> {
        let results = self.states.load_finalize_block_response(height);
        results.map_err(|e| e.to_string())
    }

    /// The identifier of the block.
    pub fn block_id(&self, height: i64) -> Result<Option<BlockId>, String> {
        Ok(self.meta(height)?.map(|meta| meta.block_id))
    }

    /// A part of the encoded block.
    pub fn part(&self, height: i64, index: usize) -> Result<Option<Part>, String> {
        let part = self.blocks.load_block_part(height, index);
        part.map_err(|e| e.to_string())
    }

    /// The commit for the block that the next one has.
    pub fn commit_in_next_block(&self, height: i64) -> Result<Option<Commit>, String> {
        let commit = self.blocks.load_block_commit(height);
        commit.map_err(|e| e.to_string())
    }

    /// The encoded block with its identifier.
    pub fn encoded_block(&self, height: i64) -> Result<Option<(Vec<u8>, BlockId)>, String> {
        let load = || -> nodestore::Result<_> {
            let Some(meta) = self.blocks.load_block_meta(height)? else {
                return Ok(None);
            };
            let mut bytes = vec![];
            for i in 0..meta.block_id.part_set_header.total {
                let Some(part) = self.blocks.load_block_part(height, i as usize)? else {
                    return Ok(None);
                };
                bytes.extend(part.bytes);
            }
            Ok(Some((bytes, meta.block_id)))
        };
        load().map_err(|e| e.to_string())
    }

    /// The block with its identifier.
    pub fn block(&self, height: i64) -> Result<Option<(Proposed, BlockId)>, String> {
        let Some((bytes, id)) = self.encoded_block(height)? else {
            return Ok(None);
        };
        // Not `BlockStore::load_block`, which decodes as Celestia does.
        let block = Proposed::decode(&bytes).map_err(|e| format!("block {height}: {e}"))?;
        Ok(Some((block, id)))
    }

    /// The commit that this node saw for the block, or else the one in the next
    /// block.
    pub fn commit(&self, height: i64) -> Result<Option<Commit>, String> {
        match self.seen_commit(height)? {
            None => self.commit_in_next_block(height),
            seen => Ok(seen),
        }
    }

    pub(crate) fn save_block(
        &self,
        block: &Proposed,
        parts: &ctypes::PartSet,
        seen: &Commit,
    ) -> Result<(), String> {
        let mut block = block.block().clone();
        // The store measures the block by encoding it. CometBFT's data has no such
        // field.
        block.data.hash = None;
        self.blocks
            .save_block(&mut block, parts, seen)
            .map_err(|e| e.to_string())
    }
}
