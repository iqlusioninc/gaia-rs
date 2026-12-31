//! Cosmos Hub trust settings for the shared adjacent block verifier.

use anyhow::Result;
use cosmos_sdk_comet::chain;
pub use cosmos_sdk_comet::chain::{Network, Time, Verified, now, signed_block};
use ctypes::Header;

use crate::CHAIN_ID;
use crate::source::Source;

const SECOND_NS: i64 = 1_000_000_000;

/// Parameters used by the Cosmos Hub follower.
pub const HUB: Network<'static> = Network {
    chain_id: CHAIN_ID,
    unbonding_period_ns: 21 * 24 * 3600 * SECOND_NS,
};

/// Light client settings.
#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// How long a verified header stays trusted, in nanoseconds. Must be
    /// shorter than the network's unbonding period. The default is for the Hub.
    pub trusting_period_ns: i64,
    /// How far a header may be ahead of the local clock, in nanoseconds.
    pub max_clock_drift_ns: i64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            trusting_period_ns: 14 * 24 * 3600 * SECOND_NS,
            max_clock_drift_ns: 10 * SECOND_NS,
        }
    }
}

/// Follows the chain one verified block at a time.
#[derive(Debug)]
pub struct Follower(chain::Follower);

impl Follower {
    /// Starts on the Cosmos Hub from the header at `height`, which must have the hash
    /// `trusted_hash`. Get that hash from somewhere other than `source`.
    pub fn new(
        source: &dyn Source,
        height: i64,
        trusted_hash: &[u8],
        config: Config,
    ) -> Result<Self> {
        Self::for_network(HUB, source, height, trusted_hash, config)
    }

    /// Start an adjacent-header follower for an explicitly chosen network.
    ///
    /// The network must use the same CometBFT block, part-set, result and
    /// consensus parameter encodings. Supply a trusted checkpoint for that
    /// chain and a trust period below its unbonding period. The verified
    /// header binds each subsequent step to the same chain ID.
    pub fn for_network(
        network: Network<'_>,
        source: &dyn Source,
        height: i64,
        trusted_hash: &[u8],
        config: Config,
    ) -> Result<Self> {
        let config = chain::Config {
            trusting_period_ns: config.trusting_period_ns,
            max_clock_drift_ns: config.max_clock_drift_ns,
        };
        chain::Follower::for_network(network, source, height, trusted_hash, config).map(Self)
    }

    /// The last verified header.
    pub fn trusted_header(&self) -> Result<&Header> {
        self.0.trusted_header()
    }

    /// Signed header and validators of the latest checkpoint. The signed
    /// validator set hash leaves proposer priorities unauthenticated.
    #[must_use]
    pub fn trusted_block(&self) -> ctypes::LightBlock {
        self.0.trusted_block()
    }

    /// Verify the next block and its previous results. A failed step
    /// leaves the trusted checkpoint unchanged.
    pub fn advance(&mut self, source: &dyn Source, now: Time) -> Result<Verified> {
        self.0.advance(source, now)
    }
}
