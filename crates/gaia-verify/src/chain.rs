//! Block-by-block verification from a trusted header.

use anyhow::{Context as _, Result, anyhow, bail, ensure};
pub use ctypes::Time;
use ctypes::proto::abci::{Event, ExecTxResult};
use ctypes::{
    BLOCK_PART_SIZE_BYTES, Block, BlockId, Header, LightBlock, SignedHeader, ValidatorSet,
};
pub use light::verifier::now;

use crate::CHAIN_ID;
use crate::source::{self, Source};

/// Nanoseconds per second.
const SECOND_NS: i64 = 1_000_000_000;

/// The chain identity and upper bound on trust come from the application.
/// Never derive them from the RPC server providing the headers.
#[derive(Debug, Clone, Copy)]
pub struct Network<'a> {
    /// Chain ID used for the checkpoint and commit signatures.
    pub chain_id: &'a str,
    /// Staking unbonding period, in nanoseconds.
    pub unbonding_period_ns: i64,
}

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

/// What [`Follower::advance`] verified.
#[derive(Debug, Clone, PartialEq)]
pub struct Verified {
    /// The block's height.
    pub height: i64,
    /// Its header hash.
    pub hash: Vec<u8>,
    /// The app hash of the state after block `height - 1`.
    pub app_hash: Vec<u8>,
    /// The block.
    pub block: Block,
    /// The validators that signed the block's last commit, in its order.
    pub last_validators: ValidatorSet,
    previous_results: Vec<ExecTxResult>,
    previous_events: Vec<Event>,
}

impl Verified {
    /// Results of the preceding block. The signed header authenticates
    /// code, data, gas wanted and gas used. The events are diagnostic only.
    #[must_use]
    pub fn previous_results(&self) -> &[ExecTxResult] {
        &self.previous_results
    }

    /// FinalizeBlock events from the same RPC response as the preceding
    /// transaction results. No header commits to these events.
    #[must_use]
    pub fn previous_events(&self) -> &[Event] {
        &self.previous_events
    }
}

/// Follows the chain, one verified block at a time.
#[derive(Debug)]
pub struct Follower {
    config: Config,
    trusted: SignedHeader,
    /// The validators of the trusted header.
    validators: ValidatorSet,
    /// The last consensus hash whose params were checked.
    consensus_hash: Vec<u8>,
}

fn split(block: LightBlock) -> Result<(SignedHeader, ValidatorSet)> {
    Ok((
        block.signed_header.context("no signed header")?,
        block.validator_set.context("no validator set")?,
    ))
}

fn header(signed: &SignedHeader) -> Result<&Header> {
    signed.header.as_ref().context("no header")
}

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
        ensure!(!network.chain_id.is_empty(), "missing trusted chain ID");
        ensure!(height > 0, "trust height must be positive");
        ensure!(
            trusted_hash.len() == 32,
            "expected a 32-byte checkpoint hash"
        );
        ensure!(
            (1..network.unbonding_period_ns).contains(&config.trusting_period_ns),
            "trust period must be positive and below the unbonding period"
        );
        ensure!(config.max_clock_drift_ns >= 0, "negative clock drift");
        let block = source::light_block(source, height)?;
        block
            .validate_basic(network.chain_id)
            .map_err(|e| anyhow!("trusted block {height}: {e}"))?;
        let (trusted, validators) = split(block)?;
        let hash = header(&trusted)?.hash().context("header hash")?;
        ensure!(
            hash == trusted_hash,
            "header {height} has hash {}, not the trusted {}",
            hex::encode_upper(&hash),
            hex::encode_upper(trusted_hash)
        );
        let commit = trusted.commit.as_ref().context("no commit")?;
        ctypes::verify_commit_light(
            network.chain_id,
            &validators,
            &commit.block_id,
            height,
            commit,
        )
        .map_err(|e| anyhow!("commit of trusted block {height}: {e}"))?;
        Ok(Self {
            config,
            trusted,
            validators,
            consensus_hash: Vec::new(),
        })
    }

    /// The last verified header.
    pub fn trusted_header(&self) -> Result<&Header> {
        header(&self.trusted)
    }

    /// Fetches and verifies the next block. On an error the follower stays
    /// at its last verified height.
    ///
    /// Checks that:
    /// 1. more than 2/3 of the validators the previous header announced
    ///    signed the header;
    /// 2. the block encodes to the part set, and has the header, that they
    ///    signed, with matching transaction, commit and evidence roots;
    /// 3. the previous block's transaction results have the root the header
    ///    commits to;
    /// 4. the consensus params match the header, when their hash changes.
    pub fn advance(&mut self, source: &dyn Source, now: Time) -> Result<Verified> {
        let height = self
            .trusted_header()?
            .height
            .checked_add(1)
            .context("height")?;
        let (next, validators) = split(source::light_block(source, height)?)?;
        light::verifier::verify_adjacent(
            &self.trusted,
            &next,
            &validators,
            self.config.trusting_period_ns,
            now,
            self.config.max_clock_drift_ns,
        )
        .map_err(|e| anyhow!("header {height}: {e}"))?;
        let head = header(&next)?;
        let parent = self
            .trusted
            .commit
            .as_ref()
            .context("missing trusted commit")?;
        ensure!(
            head.last_block_id == parent.block_id,
            "block {height} does not extend the trusted block"
        );
        ensure!(head.app_hash.len() == 32, "invalid app hash at {height}");
        let signed_id = &next.commit.as_ref().context("no commit")?.block_id;

        let block = check_block(source, height, signed_id)?;

        let (results, events) = source::block_results(source, height - 1)?;
        ensure!(
            ctypes::results_hash(&results) == head.last_results_hash,
            "transaction results of block {} do not match header {height}",
            height - 1
        );

        if head.consensus_hash != self.consensus_hash {
            let params = source::consensus_params(source, height)?;
            ensure!(
                params.hash() == head.consensus_hash,
                "consensus params do not match header {height}"
            );
            self.consensus_hash.clone_from(&head.consensus_hash);
        }

        let verified = Verified {
            height,
            hash: signed_id.hash.clone(),
            app_hash: head.app_hash.clone(),
            block,
            last_validators: std::mem::replace(&mut self.validators, validators),
            previous_results: results,
            previous_events: events,
        };
        self.trusted = next;
        Ok(verified)
    }
}

/// Checks the block at `height` against the ID its validators signed.
fn check_block(source: &dyn Source, height: i64, signed_id: &BlockId) -> Result<Block> {
    let (reported_id, mut block) = source::block(source, height)?;
    if reported_id != *signed_id {
        bail!("server reports another ID for block {height} than its commit signs");
    }
    // Before `validate_basic`, which memoizes `Data.hash` and so changes the
    // encoding (a celestia-core field).
    let parts = block
        .make_part_set(BLOCK_PART_SIZE_BYTES)
        .map_err(|e| anyhow!("block {height}: {e}"))?;
    ensure!(
        parts.header() == signed_id.part_set_header,
        "block {height} does not encode to the signed part set"
    );
    block
        .validate_basic()
        .map_err(|e| anyhow!("block {height}: {e}"))?;
    ensure!(
        block.hash().as_deref() == Some(signed_id.hash.as_slice()),
        "block {height} does not have the signed hash"
    );
    Ok(block)
}
