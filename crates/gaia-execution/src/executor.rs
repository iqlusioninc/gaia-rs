//! `BlockExecutor` of `state/execution.go`, and `Handshaker` of
//! `consensus/replay.go`.

use std::fmt;
use std::sync::Arc;

use ctypes::evidence::evidence_list_to_abci;
use ctypes::proto::abci::{
    CommitInfo, ExecTxResult, ExtendedCommitInfo, ExtendedVoteInfo, RequestFinalizeBlock,
    RequestPrepareProposal, RequestProcessProposal, RequestQuery, ResponseCheckTx,
    ResponseFinalizeBlock, ResponseInfo, ResponseQuery, Validator, VoteInfo,
};
use ctypes::{BLOCK_PART_SIZE_BYTES, BlockId, Commit, PartSet, Time, Tx, ValidatorSet, Vote};
use evidence::Pool;
use gaia_consensus::{Blocks, Chain, Halt, Proposed};
use nodestore::State;

use crate::rules;
use crate::stores::Stores;

/// Block data available to an in-process application in addition to ABCI.
/// The sets belong to this block even during recovery of an older height.
#[derive(Clone, Copy, Debug)]
pub struct BlockContext<'a> {
    /// The block whose transactions are being executed.
    pub block: &'a ctypes::Block,
    /// The set that signed the parent, empty at the initial height.
    pub last_validators: &'a ValidatorSet,
    /// The set responsible for this block.
    pub validators: &'a ValidatorSet,
}

/// The state machine that blocks are for. After an error, the node stops.
pub trait Application {
    /// The height and app hash of the last block that was committed.
    fn last_block(&mut self) -> Result<(i64, Vec<u8>), String>;

    /// Which transactions to propose (`PrepareProposal`).
    fn prepare_proposal(&mut self, request: RequestPrepareProposal)
    -> Result<Vec<Vec<u8>>, String>;

    /// Whether to vote for a block (`ProcessProposal`).
    fn process_proposal(&mut self, request: RequestProcessProposal) -> Result<bool, String>;

    /// Executes a block (`FinalizeBlock`).
    fn finalize_block(
        &mut self,
        request: RequestFinalizeBlock,
    ) -> Result<ResponseFinalizeBlock, String>;

    /// Executes with the full header and validator sets. By default, pass
    /// through the same ABCI request that an external application receives.
    fn finalize_with_context(
        &mut self,
        request: RequestFinalizeBlock,
        _context: BlockContext<'_>,
    ) -> Result<ResponseFinalizeBlock, String> {
        self.finalize_block(request)
    }

    /// Saves the state after the block that was executed (`Commit`). Returns the
    /// first height whose block is still needed, or 0 to keep all.
    fn commit(&mut self) -> Result<i64, String>;

    /// What checks transactions on the state after the last commit. Blocks do not wait
    /// for it. Without this, all are refused.
    fn checks(&mut self) -> Result<Arc<dyn CheckTx>, String> {
        Ok(Arc::new(()))
    }

    /// What answers the questions of clients. It stays the same while the application
    /// runs. Without this, all are refused.
    fn queries(&mut self) -> Arc<dyn Queries> {
        Arc::new(())
    }
}

/// Answers questions about the state after a block.
pub trait Queries: Send + Sync {
    /// `Info`
    fn info(&self) -> Result<ResponseInfo, String>;

    /// `Query`
    fn query(&self, request: RequestQuery) -> Result<ResponseQuery, String>;
}

impl Queries for () {
    fn info(&self) -> Result<ResponseInfo, String> {
        Err("the application does not answer".into())
    }

    fn query(&self, _: RequestQuery) -> Result<ResponseQuery, String> {
        Err("the application does not answer".into())
    }
}

/// Decides which transactions may wait for a block.
pub trait CheckTx: Send + Sync {
    /// `CheckTx`, after the transactions that this accepted before. `again` is for one
    /// that waited while a block was committed.
    fn check_tx(&self, tx: &[u8], again: bool) -> Result<ResponseCheckTx, String>;
}

impl CheckTx for () {
    fn check_tx(&self, _: &[u8], _: bool) -> Result<ResponseCheckTx, String> {
        Err("the application does not check transactions".into())
    }
}

/// Transactions that wait for a block: what this needs of a mempool. `()` has none.
pub trait Transactions {
    /// The next ones, up to a number of bytes in a block and to a sum of gas limits.
    /// -1 is no limit.
    fn next(&mut self, max_bytes: i64, max_gas: i64) -> Vec<Vec<u8>>;

    /// The node starts, with this state.
    fn start(&mut self, _app: &mut dyn Application, _state: &State) -> Result<(), String> {
        Ok(())
    }

    /// A block with these was committed. The states are those after it.
    fn committed(
        &mut self,
        app: &mut dyn Application,
        state: &State,
        txs: &[Tx],
        results: &[ExecTxResult],
    ) -> Result<(), String>;
}

impl Transactions for () {
    fn next(&mut self, _: i64, _: i64) -> Vec<Vec<u8>> {
        vec![]
    }

    fn committed(
        &mut self,
        _: &mut dyn Application,
        _: &State,
        _: &[Tx],
        _: &[ExecTxResult],
    ) -> Result<(), String> {
        Ok(())
    }
}

/// How blocks are compared to the local clock.
#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// Nanoseconds that a block may be ahead of the clock
    /// (`block_time_tolerance`).
    pub time_tolerance: i64,
    /// The clock.
    pub now: fn() -> Time,
}

impl Config {
    /// CometBFT's tolerance of a minute.
    #[must_use]
    pub fn new(now: fn() -> Time) -> Self {
        Self {
            time_tolerance: 60_000_000_000,
            now,
        }
    }
}

/// Why a node cannot continue after its last block.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    /// [`Stores::start`] was not called.
    #[error("there is no state of the chain")]
    NoState,
    /// The application's state is not one of this chain that the blocks lead to.
    #[error("the application is at {app}, but the blocks are {first} to {last}")]
    Height {
        /// Its height.
        app: i64,
        /// The first block in the store.
        first: i64,
        /// The last one.
        last: i64,
    },
    /// The application has another state than this node had it in.
    #[error("the application has app hash {got} after block {height}, not {expected}")]
    AppHash {
        /// The height of its state.
        height: i64,
        /// Its app hash.
        got: String,
        /// The app hash in the state of the chain or the next block.
        expected: String,
    },
    /// The stores or the application failed.
    #[error("{0}")]
    Failed(String),
}

impl From<String> for OpenError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

/// Makes, checks, stores and executes the blocks of a chain.
pub struct Executor<A, T = ()> {
    pub(crate) app: A,
    pub(crate) txs: T,
    stores: Stores,
    evidence: Pool,
    /// After the last block that was executed.
    state: State,
    config: Config,
}

impl<A, T> fmt::Debug for Executor<A, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "executor at height {}", self.state.last_block_height)
    }
}

fn error(e: impl fmt::Display) -> String {
    e.to_string()
}

fn halt(e: impl fmt::Display) -> Halt {
    Halt(e.to_string())
}

fn validator(v: &ctypes::Validator) -> Option<Validator> {
    Some(Validator {
        address: v.address.clone(),
        power: v.voting_power,
    })
}

/// Who signed the last block, for the application. `validators` are those who
/// could.
fn last_commit(
    state: &State,
    block: &Proposed,
    validators: &ValidatorSet,
) -> Result<CommitInfo, String> {
    let block = block.block();
    if block.header.height == state.initial_height {
        return Ok(CommitInfo::default());
    }
    let commit = block.last_commit.as_ref().ok_or("no last commit")?;
    if commit.signatures.len() != validators.validators.len() {
        return Err(format!(
            "the last commit of block {} is not from the last validators",
            block.header.height
        ));
    }
    let votes = validators.validators.iter().zip(&commit.signatures);
    Ok(CommitInfo {
        round: commit.round,
        votes: votes
            .map(|(v, signature)| VoteInfo {
                validator: validator(v),
                block_id_flag: signature.block_id_flag.into(),
            })
            .collect(),
    })
}

/// `FinalizeBlock`, with the number of its results checked.
fn finalize(
    app: &mut impl Application,
    state: &State,
    block: &Proposed,
    last_validators: &ValidatorSet,
    validators: &ValidatorSet,
) -> Result<ResponseFinalizeBlock, String> {
    let decided_last_commit = Some(last_commit(state, block, last_validators)?);
    let hash = block.hash().to_vec();
    let block = block.block();
    let request = RequestFinalizeBlock {
        txs: block.data.txs.iter().map(|tx| tx.0.clone()).collect(),
        decided_last_commit,
        misbehavior: evidence_list_to_abci(&block.evidence.evidence),
        hash,
        height: block.header.height,
        time: Some(block.header.time.to_proto()),
        next_validators_hash: block.header.next_validators_hash.clone(),
        proposer_address: block.header.proposer_address.clone(),
        ..RequestFinalizeBlock::default()
    };
    let context = BlockContext {
        block,
        last_validators,
        validators,
    };
    let response = app.finalize_with_context(request, context)?;
    let (txs, results) = (block.data.txs.len(), response.tx_results.len());
    if txs != results {
        return Err(format!("{results} results for {txs} transactions"));
    }
    Ok(response)
}

impl<A: Application, T: Transactions> Executor<A, T> {
    /// Continues after the last block. If the node stopped before the block was
    /// executed or the state was saved, this happens now. An application that is
    /// further behind executes the blocks that it lacks.
    ///
    /// CometBFT does not tell its evidence pool about evidence in the block that
    /// it executes here. The node then proposes the same evidence again, which
    /// nobody accepts. Here the pool knows.
    pub fn open(app: A, txs: T, stores: Stores, config: Config) -> Result<Self, OpenError> {
        let state = stores.state()?.ok_or(OpenError::NoState)?;
        let evidence = Pool::with_state(
            Arc::clone(&stores.evidence),
            stores.states.clone(),
            stores.blocks.clone(),
            state.clone(),
        )?;
        let mut executor = Self {
            app,
            txs,
            stores,
            evidence,
            state,
            config,
        };
        executor.catch_up()?;
        let Self {
            app, txs, state, ..
        } = &mut executor;
        txs.start(app, state)?;
        Ok(executor)
    }

    /// The transactions that wait for a block.
    #[must_use]
    pub fn txs(&self) -> &T {
        &self.txs
    }

    fn catch_up(&mut self) -> Result<(), OpenError> {
        let (mut height, mut app_hash) = self.app.last_block()?;
        let (first, last) = self.stores.heights();
        let state_height = self.state.last_block_height;
        // With no blocks yet, the state is that of a snapshot or the genesis file.
        let newest = last.max(state_height);
        // A block is saved before it is executed, and the application's state before
        // that of the chain. (CometBFT cannot continue here if the first block of a
        // chain that starts above 1 was saved, but not executed.)
        let following = if state_height == 0 {
            self.state.initial_height
        } else {
            state_height + 1
        };
        if last > following || (last > 0 && last < state_height) {
            return Err(OpenError::Failed(format!(
                "the last block is {last}, but the state is that after {state_height}"
            )));
        }
        let mut next = if height == 0 {
            self.state.initial_height
        } else {
            height + 1
        };
        // The genesis file may describe a state that the application already has.
        let before = following - 1;
        let ahead = height > newest && !(last == 0 && height == before);
        if ahead || (height < newest && next < first) {
            return Err(OpenError::Height {
                app: height,
                first,
                last,
            });
        }

        // Blocks that the state has, but the application does not.
        while next <= state_height {
            let (block, _) = self.stored(next)?;
            // At its first block, the application has nothing to compare yet.
            if height > 0 {
                same_app_hash(height, &app_hash, &block.block().header.app_hash)?;
            }
            let validators = if next == self.state.initial_height {
                ValidatorSet::default()
            } else {
                let validators = self.stores.states.load_validators(next - 1);
                validators.map_err(error)?
            };
            tracing::info!(height = next, "executing a block again");
            let current = self.stores.validators(next)?;
            app_hash =
                finalize(&mut self.app, &self.state, &block, &validators, &current)?.app_hash;
            self.app.commit()?;
            (height, next) = (next, next + 1);
        }

        if height <= before {
            same_app_hash(height, &app_hash, &self.state.app_hash)?;
            if last <= state_height {
                return Ok(());
            }
            let (block, id) = self.stored(last)?;
            tracing::info!(height = last, "executing the last block");
            rules::validate(
                &self.state,
                &block,
                (self.config.now)(),
                self.config.time_tolerance,
            )
            .map_err(error)?;
            self.execute(id, &block)?;
            return Ok(());
        }

        // Only the state of the chain was not saved.
        let (block, id) = self.stored(last)?;
        let response = self.stores.states.load_last_finalize_block_response(last);
        let response = response.map_err(error)?;
        same_app_hash(height, &app_hash, &response.app_hash)?;
        let state = rules::next_state(&self.state, id, &block.block().header, &response)?;
        self.finish(state, &block)?;
        Ok(())
    }

    fn stored(&self, height: i64) -> Result<(Proposed, BlockId), OpenError> {
        let block = self.stores.block(height)?;
        block.ok_or_else(|| OpenError::Failed(format!("block {height} is missing")))
    }

    /// Executes the block, and saves the state after it. After a crash at any point,
    /// [`Self::open`] continues.
    fn execute(&mut self, id: BlockId, block: &Proposed) -> Result<(), String> {
        let validators = &self.state.last_validators;
        let response = finalize(
            &mut self.app,
            &self.state,
            block,
            validators,
            &self.state.validators,
        )?;
        let block_ = block.block();
        let height = block_.header.height;
        self.stores
            .states
            .save_finalize_block_response(height, &response)
            .map_err(error)?;
        let state = rules::next_state(&self.state, id, &block_.header, &response)?;
        let retain = self.app.commit()?;
        let (txs, results) = (&block_.data.txs, &response.tx_results);
        self.txs.committed(&mut self.app, &state, txs, results)?;
        self.finish(state, block)?;
        if retain > self.stores.heights().0
            && let Err(e) = self.prune(retain)
        {
            tracing::error!(retain, error = %e, "failed to prune blocks");
        }
        Ok(())
    }

    /// Evidence first: once the state is saved, nothing tells the pool about this
    /// block again.
    fn finish(&mut self, state: State, block: &Proposed) -> Result<(), String> {
        self.evidence
            .update(&state, &block.block().evidence.evidence);
        self.stores.states.save(&state).map_err(error)?;
        self.state = state;
        Ok(())
    }

    fn prune(&self, retain: i64) -> nodestore::Result<()> {
        let (first, _) = self.stores.heights();
        // What evidence may still be about is kept.
        let (_, evidence_from) = self.stores.blocks.prune_blocks(retain, &self.state)?;
        self.stores
            .states
            .prune_states(first, retain, evidence_from)?;
        Ok(())
    }

    /// What a [`Runner`](gaia_consensus::Runner) starts with.
    #[must_use]
    pub fn chain(&self) -> Chain {
        let state = &self.state;
        Chain {
            chain_id: state.chain_id.clone(),
            initial_height: state.initial_height,
            last_block_height: state.last_block_height,
            validators: state.validators.clone(),
            last_validators: state.last_validators.clone(),
            params: state.consensus_params.clone(),
        }
    }

    /// The state after the last block.
    #[must_use]
    pub fn state(&self) -> &State {
        &self.state
    }

    /// The databases.
    #[must_use]
    pub fn stores(&self) -> &Stores {
        &self.stores
    }

    /// The evidence that waits for a block. Peers add to it.
    #[must_use]
    pub fn evidence(&self) -> &Pool {
        &self.evidence
    }

    /// The application.
    pub fn app(&mut self) -> &mut A {
        &mut self.app
    }

    /// Whether the block may follow (`BlockExecutor.ValidateBlock`).
    pub fn validate(&self, block: &Proposed) -> Result<(), String> {
        let Config {
            now,
            time_tolerance,
        } = self.config;
        rules::validate(&self.state, block, now(), time_tolerance).map_err(error)?;
        self.evidence
            .check_evidence(&block.block().evidence.evidence)
    }

    /// The consensus state machine must be at the same block.
    fn check_chain(&self, chain: &Chain) -> Result<(), String> {
        let (theirs, ours) = (chain.last_block_height, self.state.last_block_height);
        if theirs != ours {
            return Err(format!("consensus is after block {theirs}, not {ours}"));
        }
        Ok(())
    }

    fn create(
        &mut self,
        height: i64,
        commit: Commit,
        proposer: &[u8],
    ) -> Result<(Proposed, PartSet), String> {
        let state = &self.state;
        let params = &state.consensus_params;
        let unlimited = params.block.max_bytes == -1;
        let max_bytes = if unlimited {
            rules::MAX_BLOCK_SIZE
        } else {
            params.block.max_bytes
        };
        let (evidence, size) = self.evidence.pending_evidence(params.evidence.max_bytes);
        let max_tx_bytes = rules::max_data_bytes(max_bytes, size, state.validators.size())
            .ok_or("the limit for blocks leaves no room for transactions")?;
        let max_reaped = if unlimited { -1 } else { max_tx_bytes };
        let txs = self.txs.next(max_reaped, params.block.max_gas);

        let local_last_commit = if state.last_block_height == 0 {
            ExtendedCommitInfo::default()
        } else {
            let validators = &state.last_validators.validators;
            if validators.len() != commit.signatures.len() {
                return Err("the last commit is not from the last validators".into());
            }
            let votes = validators.iter().zip(&commit.signatures);
            ExtendedCommitInfo {
                round: commit.round,
                votes: votes
                    .map(|(v, signature)| ExtendedVoteInfo {
                        validator: validator(v),
                        block_id_flag: signature.block_id_flag.into(),
                        ..ExtendedVoteInfo::default()
                    })
                    .collect(),
            }
        };
        let txs = self.app.prepare_proposal(RequestPrepareProposal {
            max_tx_bytes,
            txs,
            local_last_commit: Some(local_last_commit),
            misbehavior: evidence_list_to_abci(&evidence),
            height,
            time: Some(rules::next_time(state, &commit).map_err(error)?.to_proto()),
            next_validators_hash: state.next_validators.hash(),
            proposer_address: proposer.to_vec(),
        })?;
        let mut block =
            rules::make_block(state, height, txs, commit, evidence, proposer).map_err(error)?;
        ctypes::tx::validate_txs(&block.data.txs, max_tx_bytes).map_err(error)?;

        // The hash is only in Celestia's encoding.
        let hash = block.data.hash.take();
        let parts = block.make_part_set(BLOCK_PART_SIZE_BYTES).map_err(error)?;
        block.data.hash = hash;
        Ok((Proposed::new(block).map_err(error)?, parts))
    }
}

impl<A: Application, T: Transactions> Blocks for Executor<A, T> {
    fn create_block(
        &mut self,
        chain: &Chain,
        height: i64,
        last_commit: Commit,
        proposer: &[u8],
    ) -> Result<(Proposed, PartSet), Halt> {
        self.check_chain(chain).map_err(halt)?;
        self.create(height, last_commit, proposer).map_err(halt)
    }

    fn validate_block(&mut self, chain: &Chain, block: &Proposed) -> Result<(), String> {
        self.check_chain(chain)?;
        self.validate(block)
    }

    fn accepts(&mut self, chain: &Chain, block: &Proposed) -> Result<bool, Halt> {
        self.check_chain(chain).map_err(halt)?;
        let proposed = last_commit(&self.state, block, &self.state.last_validators);
        let hash = block.hash().to_vec();
        let block = block.block();
        self.app
            .process_proposal(RequestProcessProposal {
                txs: block.data.txs.iter().map(|tx| tx.0.clone()).collect(),
                proposed_last_commit: Some(proposed.map_err(halt)?),
                misbehavior: evidence_list_to_abci(&block.evidence.evidence),
                hash,
                height: block.header.height,
                time: Some(block.header.time.to_proto()),
                next_validators_hash: block.header.next_validators_hash.clone(),
                proposer_address: block.header.proposer_address.clone(),
                ..RequestProcessProposal::default()
            })
            .map_err(halt)
    }

    fn needs_proof_block(&mut self, height: i64) -> bool {
        // As in CometBFT, also if the last block is not in the store.
        !matches!(
            self.stores.blocks.load_block_meta(height - 1),
            Ok(Some(meta)) if meta.header.app_hash == self.state.app_hash
        )
    }

    fn save_block(
        &mut self,
        block: &Proposed,
        parts: &PartSet,
        seen_commit: Commit,
    ) -> Result<(), Halt> {
        if self.stores.heights().1 >= block.block().header.height {
            return Ok(());
        }
        self.stores
            .save_block(block, parts, &seen_commit)
            .map_err(halt)
    }

    fn seen_commit(&mut self, height: i64) -> Option<Commit> {
        self.stores.commit(height).unwrap_or_else(|e| {
            tracing::error!(height, error = %e, "failed to load a commit");
            None
        })
    }

    fn apply_block(
        &mut self,
        chain: &Chain,
        block: &Arc<Proposed>,
        parts: &PartSet,
    ) -> Result<Chain, Halt> {
        self.check_chain(chain).map_err(halt)?;
        self.execute(block.id(parts), block).map_err(halt)?;
        Ok(self.chain())
    }

    fn report_conflict(&mut self, first: Vote, second: Vote) {
        self.evidence.report_conflicting_votes(first, second);
    }
}

fn same_app_hash(height: i64, got: &[u8], expected: &[u8]) -> Result<(), OpenError> {
    if got == expected {
        return Ok(());
    }
    Err(OpenError::AppHash {
        height,
        got: hex::encode_upper(got),
        expected: hex::encode_upper(expected),
    })
}
