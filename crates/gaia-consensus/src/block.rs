//! Blocks that were proposed.

use std::fmt;

use ctypes::proto::types as pb;
use ctypes::{Block, BlockId, Error, PartSet, gogo_decode};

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
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let mut block = gogo_decode::<pb::Block>(bytes).map_err(|e| Error::msg(e.to_string()))?;
        if let Some(data) = &mut block.data {
            data.square_size = 0;
            data.hash = Default::default();
        }
        Self::new(Block::from_proto(&block)?)
    }

    /// A block that was checked already.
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
