//! Blocks that were proposed.

use std::fmt;

use ctypes::proto::types as pb;
use ctypes::{BLOCK_PART_SIZE_BYTES, Block, BlockId, Error, PartSet, Tx, gogo_decode};

/// A block with its hash.
#[derive(Clone, PartialEq, Eq)]
pub struct Proposed {
    block: Block,
    hash: Vec<u8>,
}

impl fmt::Debug for Proposed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hash = hex::encode_upper(&self.hash);
        write!(f, "block {hash} of height {}", self.block.header.height)
    }
}

impl Proposed {
    /// Decodes a block and does the checks that need nothing else
    /// (`types.BlockFromProto`).
    ///
    /// Celestia added the fields `square_size` and `hash` to the data of blocks,
    /// and takes `hash` as the hash of the transactions. On the Hub they are
    /// unknown fields, which CometBFT ignores. If they were not dropped here, a
    /// proposer could make this accept a block with transactions that its header
    /// does not commit to, which all other nodes refuse.
    ///
    /// `hash` is then set to [`data_hash`], because Celestia's differs: it takes
    /// some transactions for wrappers of others, and hashes only those.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let mut block = gogo_decode::<pb::Block>(bytes).map_err(|e| Error::msg(e.to_string()))?;
        if let Some(data) = &mut block.data {
            data.square_size = 0;
            data.hash = merkle_root(&data.txs);
        }
        Self::new(Block::from_proto(&block)?)
    }

    /// A block that was checked already. Its `data.hash` must be [`data_hash`].
    pub fn new(mut block: Block) -> Result<Self, Error> {
        let hash = block
            .hash()
            .ok_or_else(|| Error::msg("a block without a hash"))?;
        Ok(Self { block, hash })
    }

    /// The block. Do not encode it: its bytes are those of its [`PartSet`].
    #[must_use]
    pub fn block(&self) -> &Block {
        &self.block
    }

    /// The block encoded as CometBFT does it, in parts.
    pub fn parts(&self) -> Result<PartSet, Error> {
        let mut block = self.block.clone();
        // CometBFT's data has no such field.
        block.data.hash = None;
        block.make_part_set(BLOCK_PART_SIZE_BYTES)
    }

    /// The hash of the header.
    #[must_use]
    pub fn hash(&self) -> &[u8] {
        &self.hash
    }

    /// The identifier of the block if it is split into these parts.
    #[must_use]
    pub fn id(&self, parts: &PartSet) -> BlockId {
        BlockId {
            hash: self.hash.clone(),
            part_set_header: parts.header(),
        }
    }
}

/// The hash of a block's transactions (`Txs.Hash`).
#[must_use]
pub fn data_hash(txs: &[Tx]) -> Vec<u8> {
    merkle_root(txs.iter().map(|tx| &tx.0))
}

fn merkle_root<'a>(txs: impl IntoIterator<Item = &'a Vec<u8>>) -> Vec<u8> {
    let hashes: Vec<_> = txs.into_iter().map(|tx| hash::sha256(tx)).collect();
    ctypes::merkle_proof::hash_from_byte_slices(&hashes)
}
