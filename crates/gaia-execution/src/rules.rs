//! Which block may follow, and the state after it: `state/validation.go`,
//! `state/state.go` and `updateState` of `state/execution.go`.

use ctypes::proto::abci::ResponseFinalizeBlock;
use ctypes::{
    BLOCK_ID_FLAG_ABSENT, BLOCK_ID_FLAG_COMMIT, Block, BlockId, Commit, ConsensusParams, Data,
    Evidence, Header, LightBlock, Time, Tx, ValidatorSet, merkle_proof,
};
use gaia_consensus::Proposed;
use nodestore::state::{
    Timeouts, add_duration, update_state, validate_validator_updates, validator_updates_from_abci,
};
use nodestore::{GenesisDoc, State};

/// The version in the state (`TMCoreSemVer`), which v0.38.27 did not change.
const SOFTWARE: &str = "0.38.26";

/// `MaxBlockSizeBytes`. Celestia's is 128 MiB.
pub(crate) const MAX_BLOCK_SIZE: i64 = 100 << 20;

/// What a block has besides transactions, evidence and signatures:
/// `MaxOverheadForBlock`, `MaxHeaderBytes` and `MaxCommitOverheadBytes`.
const MAX_OVERHEAD: i64 = 11 + 626 + 94;

/// `MaxCommitSigBytes` with its tag and length. It has room for an ML-DSA-65
/// signature of 3309 bytes, though validators of the Hub have Ed25519 keys.
const MAX_COMMIT_SIG: i64 = 3309 + 20 + 1 + 14 + 11 + 3;

/// Why a block may not follow.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Invalid(pub String);

impl From<ctypes::Error> for Invalid {
    fn from(error: ctypes::Error) -> Self {
        Self(error.to_string())
    }
}

fn check(holds: bool, error: impl FnOnce() -> String) -> Result<(), Invalid> {
    if holds { Ok(()) } else { Err(Invalid(error())) }
}

/// The bytes that transactions may take in a block (`MaxDataBytes`), or `None`
/// if there is no room even without any, where CometBFT panics.
pub(crate) fn max_data_bytes(max_bytes: i64, evidence: i64, validators: usize) -> Option<i64> {
    let signatures = MAX_COMMIT_SIG.checked_mul(i64::try_from(validators).ok()?)?;
    let left = max_bytes
        .checked_sub(MAX_OVERHEAD)?
        .checked_sub(signatures)?
        .checked_sub(evidence)?;
    (left >= 0).then_some(left)
}

/// The largest transaction, as it is encoded in a block, that the next block can have
/// (`TxPreCheck`), and the most gas that it may ask for (`TxPostCheck`), or -1.
#[must_use]
pub fn tx_limits(state: &State) -> (i64, i64) {
    let block = &state.consensus_params.block;
    let max_bytes = match block.max_bytes {
        -1 => MAX_BLOCK_SIZE,
        max => max,
    };
    // Go panics without room for one, which `next_state` has refused already.
    let bytes = max_data_bytes(max_bytes, 0, state.validators.size()).unwrap_or(0);
    (bytes, block.max_gas)
}

/// The earliest time that validators with more than half of the power of those
/// that signed the block have reached (`MedianTime`).
///
/// The rule before v0.38.27, `old`, counts votes for no block, too, and half of
/// the power is enough. Blocks of proposers that still use it are valid.
fn median_time(commit: &Commit, validators: &ValidatorSet, old: bool) -> Result<Time, Invalid> {
    let mut times = vec![];
    let mut total = 0i64;
    for signature in &commit.signatures {
        let counts = if old {
            signature.block_id_flag != BLOCK_ID_FLAG_ABSENT
        } else {
            signature.block_id_flag == BLOCK_ID_FLAG_COMMIT
        };
        if !counts {
            continue;
        }
        let address = &signature.validator_address;
        let (_, validator) = validators.get_by_address(address).ok_or_else(|| {
            let address = hex::encode_upper(address);
            Invalid(format!(
                "commit validator not found in validator set: {address}"
            ))
        })?;
        // The set limits the sum of the power, but not how often one is named here.
        // Go's sum wraps.
        total = total.wrapping_add(validator.voting_power);
        times.push((signature.timestamp, validator.voting_power));
    }
    times.sort_by_key(|(time, _)| *time);
    let mut left = total / 2;
    for (time, power) in times {
        if left < power || (old && left == power) {
            return Ok(time);
        }
        left = left.wrapping_sub(power);
    }
    Ok(Time::ZERO)
}

/// Whether the block follows from the state (`validateBlock`). It does not check
/// evidence, except for its size.
///
/// `now` is the local clock, and `tolerance` how many nanoseconds the block may be
/// ahead of it.
pub fn validate(state: &State, block: &Proposed, now: Time, tolerance: i64) -> Result<(), Invalid> {
    let block = block.block();
    block.clone().validate_basic()?;
    let head = &block.header;
    check(head.version == state.version, || {
        format!(
            "wrong Block.Header.Version. Expected {:?}, got {:?}",
            state.version, head.version
        )
    })?;
    check(head.chain_id == state.chain_id, || {
        format!(
            "wrong Block.Header.ChainID. Expected {}, got {}",
            state.chain_id, head.chain_id
        )
    })?;
    let height = if state.last_block_height == 0 {
        state.initial_height
    } else {
        state.last_block_height.wrapping_add(1)
    };
    check(head.height == height, || {
        format!(
            "wrong Block.Header.Height. Expected {height}, got {}",
            head.height
        )
    })?;
    check(head.last_block_id == state.last_block_id, || {
        format!(
            "wrong Block.Header.LastBlockID. Expected {}, got {}",
            state.last_block_id, head.last_block_id
        )
    })?;
    let hashes = [
        ("AppHash", &state.app_hash, &head.app_hash),
        (
            "ConsensusHash",
            &state.consensus_params.hash(),
            &head.consensus_hash,
        ),
        (
            "LastResultsHash",
            &state.last_results_hash,
            &head.last_results_hash,
        ),
        (
            "ValidatorsHash",
            &state.validators.hash(),
            &head.validators_hash,
        ),
        (
            "NextValidatorsHash",
            &state.next_validators.hash(),
            &head.next_validators_hash,
        ),
    ];
    for (name, expected, got) in hashes {
        check(expected == got, || {
            format!(
                "wrong Block.Header.{name}. Expected {}, got {}",
                hex::encode_upper(expected),
                hex::encode_upper(got)
            )
        })?;
    }

    let commit = block
        .last_commit
        .as_ref()
        .ok_or_else(|| Invalid("nil LastCommit".into()))?;
    if height == state.initial_height {
        check(commit.signatures.is_empty(), || {
            "initial block can't have LastCommit signatures".into()
        })?;
    } else {
        ctypes::verify_commit(
            &state.chain_id,
            &state.last_validators,
            &state.last_block_id,
            state.last_block_height,
            commit,
        )?;
    }
    // In which round it was first proposed is not known, so any validator will do.
    check(state.validators.has_address(&head.proposer_address), || {
        format!(
            "block.Header.ProposerAddress {} is not a validator",
            hex::encode_upper(&head.proposer_address)
        )
    })?;

    check(head.time < add_duration(now, tolerance), || {
        format!(
            "block time {} is too far in the future (wall clock {})",
            head.time.go_string(),
            now.go_string()
        )
    })?;
    if height == state.initial_height {
        check(head.time == state.last_block_time, || {
            format!(
                "block time {} is not equal to genesis time {}",
                head.time.go_string(),
                state.last_block_time.go_string()
            )
        })?;
    } else {
        check(head.time > state.last_block_time, || {
            format!(
                "block time {} not greater than last block time {}",
                head.time.go_string(),
                state.last_block_time.go_string()
            )
        })?;
        let median = median_time(commit, &state.last_validators, false)?;
        if head.time != median && head.time != median_time(commit, &state.last_validators, true)? {
            return Err(Invalid(format!(
                "invalid block time. Expected {}, got {}",
                median.go_string(),
                head.time.go_string()
            )));
        }
    }

    let (max, size) = (
        state.consensus_params.evidence.max_bytes,
        block.evidence.byte_size(),
    );
    check(size <= max, || {
        ctypes::evidence::evidence_overflow_message(max, size)
    })
}

/// The time of the next block, after the one that `commit` is for.
pub(crate) fn next_time(state: &State, commit: &Commit) -> Result<Time, Invalid> {
    if state.last_block_height == 0 {
        // That of the genesis file.
        Ok(state.last_block_time)
    } else {
        median_time(commit, &state.last_validators, false)
    }
}

/// The next block (`State.MakeBlock`). Its data is as [`Proposed::decode`] leaves
/// it.
pub(crate) fn make_block(
    state: &State,
    height: i64,
    txs: Vec<Vec<u8>>,
    commit: Commit,
    evidence: Vec<Evidence>,
    proposer: &[u8],
) -> Result<Block, Invalid> {
    let time = next_time(state, &commit)?;
    let txs: Vec<Tx> = txs.into_iter().map(Tx).collect();
    let hash = gaia_consensus::data_hash(&txs);
    let data = Data::new(txs, 0, Some(hash));
    let mut block = Block::make(height, data, Some(commit), evidence);
    block.header.populate(
        state.version,
        state.chain_id.clone(),
        time,
        state.last_block_id.clone(),
        state.validators.hash(),
        state.next_validators.hash(),
        state.consensus_params.hash(),
        state.app_hash.clone(),
        state.last_results_hash.clone(),
        proposer.to_vec(),
    );
    Ok(block)
}

/// The state after a block with this header, if the application answered so
/// (`validateValidatorUpdates` and `updateState`).
pub(crate) fn next_state(
    state: &State,
    id: BlockId,
    header: &Header,
    response: &ResponseFinalizeBlock,
) -> Result<State, String> {
    validate_validator_updates(
        &response.validator_updates,
        &state.consensus_params.validator,
    )
    .map_err(|e| format!("error in validator updates: {e}"))?;
    let updates =
        validator_updates_from_abci(&response.validator_updates).map_err(|e| e.to_string())?;
    let mut next =
        update_state(state, id, header, response, &updates).map_err(|e| e.to_string())?;
    check_sizes(&next.consensus_params)?;
    // CometBFT panics here, but only after the application's commit.
    let max_bytes = match next.consensus_params.block.max_bytes {
        -1 => MAX_BLOCK_SIZE,
        max_bytes => max_bytes,
    };
    max_data_bytes(max_bytes, 0, next.validators.size())
        .ok_or("the limit for blocks leaves no room for signatures")?;
    next.app_hash.clone_from(&response.app_hash);
    Ok(next)
}

/// Celestia's limits are higher.
fn check_sizes(params: &ConsensusParams) -> Result<(), String> {
    for size in [params.block.max_bytes, params.evidence.max_bytes] {
        if size > MAX_BLOCK_SIZE {
            return Err(format!(
                "validating new consensus params: {size} bytes are more than {MAX_BLOCK_SIZE}"
            ));
        }
    }
    Ok(())
}

/// The state before the first block of a chain. The application must have the
/// state of the genesis file already: nothing here sends it `InitChain`.
pub fn at_genesis(genesis: &GenesisDoc) -> Result<State, String> {
    let mut state = nodestore::state::make_genesis_state(genesis).map_err(|e| e.to_string())?;
    check_sizes(&state.consensus_params)?;
    SOFTWARE.clone_into(&mut state.software);
    state.version.app = genesis.consensus_params.version.app;
    state.last_results_hash = merkle_proof::hash_from_byte_slices::<&[u8]>(&[]);
    Ok(state)
}

/// The state after the block `last`, for an application whose state is that of a
/// snapshot (`lightClientStateProvider.State`).
///
/// The headers of the two blocks after it are needed, too. The caller must have
/// verified all three, and that `params` have the consensus hash of `next`.
/// `initial_height` is that of the genesis file.
pub fn after_snapshot(
    initial_height: i64,
    last: &LightBlock,
    next: &LightBlock,
    after_next: &LightBlock,
    params: ConsensusParams,
) -> Option<State> {
    let signed = last.signed_header.as_ref()?;
    let (last_header, next_header) = (signed.header.as_ref()?, next.header()?);
    Some(State {
        version: next_header.version,
        software: SOFTWARE.to_owned(),
        chain_id: last_header.chain_id.clone(),
        initial_height,
        last_block_height: last_header.height,
        last_block_id: signed.commit.as_ref()?.block_id.clone(),
        last_block_time: last_header.time,
        next_validators: after_next.validator_set.clone()?,
        validators: next.validator_set.clone()?,
        last_validators: last.validator_set.clone()?,
        last_height_validators_changed: after_next.header()?.height,
        consensus_params: params,
        last_height_consensus_params_changed: next_header.height,
        last_results_hash: next_header.last_results_hash.clone(),
        app_hash: next_header.app_hash.clone(),
        timeouts: Timeouts::default(),
    })
}
