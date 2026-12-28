//! What the state machine needs from outside.

use std::sync::Arc;

use consensus::TimeoutInfo;
use ctypes::{Commit, ConsensusParams, Part, PartSet, Proposal, PubKey, Time, ValidatorSet, Vote};

use crate::{Halt, Proposed, RoundState};

/// The state of the chain after a block: what this needs of CometBFT's
/// `state.State`.
#[derive(Debug, Clone)]
pub struct Chain {
    /// The chain ID.
    pub chain_id: String,
    /// The height of the first block.
    pub initial_height: i64,
    /// The height of the last block, or 0 if there is none.
    pub last_block_height: i64,
    /// Who votes on the next block.
    pub validators: ValidatorSet,
    /// Who voted on the last block.
    pub last_validators: ValidatorSet,
    /// The parameters for the next block.
    pub params: ConsensusParams,
}

/// A message about a block of some height and round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    /// A proposer announces a block.
    Proposal(Proposal),
    /// A part of a block.
    Part {
        /// The height of the block.
        height: i64,
        /// The round it was sent in.
        round: i32,
        /// The part.
        part: Part,
    },
    /// A prevote or precommit.
    Vote(Vote),
}

/// What happened, for peers and subscribers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// There is another step, or the same one with a timeout scheduled.
    NewRoundStep,
    /// A round began.
    NewRound,
    /// The proposed block is complete.
    CompleteProposal,
    /// The proposal did not come in time.
    TimeoutPropose,
    /// Votes for one block did not come in time.
    TimeoutWait,
    /// More than 2/3 prevoted for the same.
    Polka,
    /// Locked on the proposed block.
    Lock,
    /// Locked on the same block in a later round.
    Relock,
    /// No longer locked.
    Unlock,
    /// There is a block that more than 2/3 voted for.
    ValidBlock,
    /// A vote was added.
    Vote(Vote),
}

/// Makes, checks, stores and executes blocks.
pub trait Blocks {
    /// Makes a block to propose. `last_commit` has no signatures at the initial
    /// height. CometBFT stops if the application fails here.
    fn create_block(
        &mut self,
        chain: &Chain,
        height: i64,
        last_commit: Commit,
        proposer: &[u8],
    ) -> Result<(Proposed, PartSet), Halt>;

    /// Whether the block follows from the state of the chain
    /// (`BlockExecutor.ValidateBlock`).
    fn validate_block(&mut self, chain: &Chain, block: &Proposed) -> Result<(), String>;

    /// Whether the application accepts the block (`ProcessProposal`).
    fn accepts(&mut self, chain: &Chain, block: &Proposed) -> Result<bool, Halt>;

    /// Whether the last block changed the state, so that a block without
    /// transactions has to follow and prove it.
    fn needs_proof_block(&mut self, height: i64) -> bool;

    /// Saves a block and the commit that this node saw, unless it has the block.
    fn save_block(
        &mut self,
        block: &Proposed,
        parts: &PartSet,
        seen_commit: Commit,
    ) -> Result<(), Halt>;

    /// The commit that this node saw for a block it saved, or the one in the next
    /// block.
    fn seen_commit(&mut self, height: i64) -> Option<Commit>;

    /// Executes a block that was validated, and returns the new state.
    fn apply_block(
        &mut self,
        chain: &Chain,
        block: &Arc<Proposed>,
        parts: &PartSet,
    ) -> Result<Chain, Halt>;

    /// Reports two votes that a validator signed for the same step.
    fn report_conflict(&mut self, first: Vote, second: Vote);
}

/// What the state machine cannot do itself. It calls these in the order in which
/// CometBFT does it, which a crash at any point depends on.
pub trait Host: Blocks {
    /// The current time.
    fn now(&mut self) -> Time;

    /// Tells others what happened. `NewRoundStep` also belongs into the
    /// write-ahead log.
    fn event(&mut self, state: &RoundState, event: Event);

    /// Starts a timeout. It replaces an earlier one unless that is for a later
    /// step.
    fn schedule(&mut self, timeout: TimeoutInfo);

    /// Puts a message of this node at the end of the queue. It comes back through
    /// [`Machine::handle`](crate::Machine::handle) after it was synced to the
    /// write-ahead log, and only then may peers get it.
    fn send(&mut self, message: Input);

    /// Syncs the write-ahead log to disk. Nothing is signed if this fails.
    fn sync_log(&mut self) -> Result<(), String>;

    /// Writes to the write-ahead log that the block of this height is saved, and
    /// syncs it.
    fn log_end_of_height(&mut self, height: i64) -> Result<(), String>;

    /// The key of this validator, or `None` if it is not one.
    fn key(&mut self) -> Result<Option<PubKey>, String>;

    /// Signs a vote. If the same vote was signed before with another time, it
    /// gets that time and signature. A signer must refuse to sign conflicting
    /// votes.
    fn sign_vote(&mut self, chain_id: &str, vote: &mut Vote) -> Result<(), String>;

    /// Signs a proposal, or refuses a conflicting one.
    fn sign_proposal(&mut self, chain_id: &str, proposal: &mut Proposal) -> Result<(), String>;
}
