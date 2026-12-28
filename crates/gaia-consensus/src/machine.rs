//! `consensus/state.go`. Methods have the names of Go's.

use std::sync::Arc;

use consensus::height_vote_set::HeightVoteSet;
use consensus::vote_set::VoteError;
use consensus::{RoundStep, TimeoutInfo, VoteSet};
use ctypes::vote::{PRECOMMIT_TYPE, PREVOTE_TYPE};
use ctypes::{
    BLOCK_PART_SIZE_BYTES, BlockId, Commit, Part, PartSet, PartSetHeader, Proposal, PubKey, Time,
    ValidatorSet, Vote,
};

use crate::time::{MILLISECOND, add, sub};
use crate::{Chain, Event, Host, Input, Proposed};

/// `types.MaxBlockSizeBytes`. Celestia's is larger.
const MAX_BLOCK_SIZE: i64 = 100 << 20;

/// The node must stop, where CometBFT panics with "CONSENSUS FAILURE!!!". The
/// machine must not be used afterwards.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Halt(pub String);

fn halt<T>(why: impl Into<String>) -> Result<T, Halt> {
    Err(Halt(why.into()))
}

/// Why a message was not used. This does not matter to the node.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// A proposal with an impossible round of its proof of lock.
    #[error("error invalid proposal POL round")]
    ProposalPolRound,
    /// A proposal that the proposer did not sign.
    #[error("error invalid proposal signature")]
    ProposalSignature,
    /// A proposal of a block that is too big.
    #[error("proposal block has too many parts")]
    TooManyParts,
    /// The parts have more bytes than a block may have.
    #[error("total size of proposal block parts exceeds maximum block bytes ({size} > {max})")]
    TooBig {
        /// What they have.
        size: i64,
        /// What a block may have.
        max: i64,
    },
    /// A part that does not belong to the block.
    #[error("{0}")]
    Part(ctypes::Error),
    /// The parts are not a block.
    #[error("{0}")]
    Block(ctypes::Error),
    /// A vote that is wrong.
    #[error("error adding vote")]
    Vote(String),
    /// A validator voted twice. Unless it is this one, the evidence pool got both
    /// votes.
    #[error("conflicting votes from validator {}", hex::encode_upper(.0))]
    ConflictingVotes(Vec<u8>),
    /// This node cannot tell whether conflicting votes are its own.
    #[error("pubkey is not set. Look for \"Can't get private validator pubkey\" errors")]
    NoKey,
}

/// What became of a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handled {
    /// Whether it was new, which counts in favor of the peer that sent it.
    pub added: bool,
    /// What was wrong with it.
    pub refusal: Option<Refusal>,
}

/// How long to wait, in nanoseconds: the part of `config.ConsensusConfig` that
/// the state machine uses. The default is CometBFT's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// For a proposal.
    pub propose: i64,
    /// More of it with each round.
    pub propose_delta: i64,
    /// For other prevotes after more than 2/3 without a majority.
    pub prevote: i64,
    /// More of it with each round.
    pub prevote_delta: i64,
    /// For other precommits after more than 2/3 without a majority.
    pub precommit: i64,
    /// More of it with each round.
    pub precommit_delta: i64,
    /// For other precommits after a block was committed.
    pub commit: i64,
    /// Whether not to wait for that if all precommits are there.
    pub skip_commit: bool,
    /// Whether to propose blocks without transactions.
    pub create_empty_blocks: bool,
    /// How often to do that otherwise, or 0 for never.
    pub create_empty_blocks_interval: i64,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            propose: 3000 * MILLISECOND,
            propose_delta: 500 * MILLISECOND,
            prevote: 1000 * MILLISECOND,
            prevote_delta: 500 * MILLISECOND,
            precommit: 1000 * MILLISECOND,
            precommit_delta: 500 * MILLISECOND,
            commit: 1000 * MILLISECOND,
            skip_commit: false,
            create_empty_blocks: true,
            create_empty_blocks_interval: 0,
        }
    }
}

impl Timeouts {
    /// Whether [`Machine::handle_txs_available`] has to be called.
    #[must_use]
    pub fn waits_for_txs(&self) -> bool {
        !self.create_empty_blocks || self.create_empty_blocks_interval > 0
    }
}

/// As Go does it, which has no overflow checks.
fn timeout(first: i64, delta: i64, round: i32) -> i64 {
    first.wrapping_add(delta.wrapping_mul(i64::from(round)))
}

/// Where the node is (`cstypes.RoundState`).
#[derive(Debug, Clone)]
pub struct RoundState {
    /// The height that is being decided.
    pub height: i64,
    /// The round.
    pub round: i32,
    /// The step of the round.
    pub step: RoundStep,
    /// When round 0 begins.
    pub start_time: Time,
    /// When this node saw the commit of the last block, or Go's zero time.
    pub commit_time: Time,
    /// The validators, with the priorities of this round.
    pub validators: ValidatorSet,
    /// The proposal of this round.
    pub proposal: Option<Proposal>,
    /// The proposed block, once it is complete, or the one to commit.
    pub proposal_block: Option<Arc<Proposed>>,
    /// Its parts so far.
    pub proposal_block_parts: Option<Arc<PartSet>>,
    /// The last round in which this node precommitted a block, or -1.
    pub locked_round: i32,
    /// That block.
    pub locked_block: Option<Arc<Proposed>>,
    /// Its parts.
    pub locked_block_parts: Option<Arc<PartSet>>,
    /// The last round in which more than 2/3 prevoted a block that this node had,
    /// or -1.
    pub valid_round: i32,
    /// That block.
    pub valid_block: Option<Arc<Proposed>>,
    /// Its parts.
    pub valid_block_parts: Option<Arc<PartSet>>,
    /// The votes of this height.
    pub votes: HeightVoteSet,
    /// The round whose precommits commit the block, or -1.
    pub commit_round: i32,
    /// The precommits for the last block.
    pub last_commit: Option<VoteSet>,
    /// The validators of the last block.
    pub last_validators: ValidatorSet,
    /// Whether the timeout for precommits of this round was scheduled.
    pub triggered_timeout_precommit: bool,
}

fn is(block: Option<&Arc<Proposed>>, hash: &[u8]) -> bool {
    !hash.is_empty() && block.is_some_and(|block| block.hash() == hash)
}

fn has_header(parts: Option<&Arc<PartSet>>, header: &PartSetHeader) -> bool {
    parts.is_some_and(|parts| parts.has_header(header))
}

fn empty_parts(header: &PartSetHeader) -> Option<Arc<PartSet>> {
    Some(Arc::new(PartSet::from_header(
        header,
        BLOCK_PART_SIZE_BYTES,
    )))
}

fn majority(votes: Option<&VoteSet>) -> Option<BlockId> {
    votes.and_then(VoteSet::two_thirds_majority)
}

fn has_any(votes: Option<&VoteSet>) -> bool {
    votes.is_some_and(VoteSet::has_two_thirds_any)
}

impl RoundState {
    /// Whether round `round` is over, or has reached `step`.
    fn is_past(&self, height: i64, round: i32, step: RoundStep) -> bool {
        self.height != height || round < self.round || (self.round == round && step <= self.step)
    }

    fn unlock(&mut self) {
        self.locked_round = -1;
        self.locked_block = None;
        self.locked_block_parts = None;
    }

    fn is_proposal_complete(&self) -> bool {
        match &self.proposal {
            Some(proposal) if self.proposal_block.is_some() => {
                proposal.pol_round < 0
                    || majority(self.votes.prevotes(proposal.pol_round)).is_some()
            }
            _ => false,
        }
    }
}

/// The state machine.
#[derive(Debug)]
pub struct Machine {
    timeouts: Timeouts,
    chain: Chain,
    /// Of this validator.
    key: Option<PubKey>,
    rs: RoundState,
}

type Step = Result<(), Halt>;

impl Machine {
    /// Begins at the height after `chain`. `seen_commit` is the commit of its last
    /// block. Then call [`Self::schedule_first_round`].
    pub fn new(
        timeouts: Timeouts,
        chain: Chain,
        seen_commit: Option<&Commit>,
        host: &mut impl Host,
    ) -> Result<Self, Halt> {
        let last_commit = match seen_commit {
            _ if chain.last_block_height == 0 => None,
            None => {
                let height = chain.last_block_height;
                return halt(format!(
                    "failed to reconstruct last commit; commit for height {height} not found"
                ));
            }
            Some(commit) => Some(last_votes(&chain, commit)?),
        };
        let key = host.key().map_err(Halt)?;
        let rs = first_round(&timeouts, &chain, Time::ZERO, last_commit, host)?;
        host.event(&rs, Event::NewRoundStep);
        Ok(Self {
            timeouts,
            chain,
            key,
            rs,
        })
    }

    /// Where the node is.
    #[must_use]
    pub fn round_state(&self) -> &RoundState {
        &self.rs
    }

    /// The state after the last block.
    #[must_use]
    pub fn chain(&self) -> &Chain {
        &self.chain
    }

    /// Waits for the beginning of round 0.
    pub fn schedule_first_round(&self, host: &mut impl Host) {
        let wait = sub(self.rs.start_time, host.now());
        self.schedule(host, wait, 0, RoundStep::NewHeight);
    }

    fn schedule(&self, host: &mut impl Host, duration: i64, round: i32, step: RoundStep) {
        host.schedule(TimeoutInfo {
            duration,
            height: self.rs.height,
            round,
            step,
        });
    }

    /// Records that a peer has more than 2/3 of the votes for a block
    /// (`HeightVoteSet.SetPeerMaj23`).
    pub fn set_peer_majority(
        &mut self,
        round: i32,
        vote_type: i32,
        peer: &str,
        block: BlockId,
    ) -> Result<(), String> {
        self.rs.votes.set_peer_maj23(round, vote_type, peer, block)
    }

    /// Handles a message. Its syntax was checked (`ValidateBasic`), and it is in
    /// the write-ahead log. `peer` is empty if this node made it.
    pub fn handle(
        &mut self,
        message: Input,
        peer: &str,
        host: &mut impl Host,
    ) -> Result<Handled, Halt> {
        let (added, result) = match message {
            Input::Proposal(proposal) => (false, self.set_proposal(proposal)),
            Input::Part {
                height,
                round,
                part,
            } => {
                let (added, mut result) = self.add_proposal_block_part(height, &part, host);
                let parts = self.rs.proposal_block_parts.as_ref();
                if added && parts.is_some_and(|parts| parts.is_complete()) {
                    self.handle_complete_proposal(height, host)?;
                }
                if round != self.rs.round {
                    result = Ok(());
                }
                (added, result)
            }
            Input::Vote(vote) => self.try_add_vote(&vote, peer, host)?,
        };
        Ok(Handled {
            added,
            refusal: result.err(),
        })
    }

    /// Handles a timeout that ended.
    pub fn handle_timeout(&mut self, timeout: &TimeoutInfo, host: &mut impl Host) -> Step {
        let TimeoutInfo {
            height,
            round,
            step,
            ..
        } = *timeout;
        let rs = &self.rs;
        if height != rs.height || round < rs.round || (round == rs.round && step < rs.step) {
            return Ok(());
        }
        match step {
            RoundStep::NewHeight => self.enter_new_round(height, 0, host),
            RoundStep::NewRound => self.enter_propose(height, round, host),
            RoundStep::Propose => {
                host.event(&self.rs, Event::TimeoutPropose);
                self.enter_prevote(height, round, host)
            }
            RoundStep::PrevoteWait => {
                host.event(&self.rs, Event::TimeoutWait);
                self.enter_precommit(height, round, host)
            }
            RoundStep::PrecommitWait => {
                host.event(&self.rs, Event::TimeoutWait);
                self.enter_precommit(height, round, host)?;
                self.enter_new_round(height, next(round)?, host)
            }
            _ => halt(format!("invalid timeout step: {}", step.as_str())),
        }
    }

    /// The mempool has the first transactions of this height.
    pub fn handle_txs_available(&mut self, host: &mut impl Host) -> Step {
        // Later rounds do not wait for transactions.
        if self.rs.round != 0 {
            return Ok(());
        }
        match self.rs.step {
            RoundStep::NewHeight => {
                if !self.needs_proof_block(self.rs.height, host) {
                    // Just after the timeout that begins round 0.
                    let wait = sub(self.rs.start_time, host.now()).wrapping_add(MILLISECOND);
                    self.schedule(host, wait, 0, RoundStep::NewRound);
                }
                Ok(())
            }
            RoundStep::NewRound => self.enter_propose(self.rs.height, 0, host),
            _ => Ok(()),
        }
    }

    fn enter_new_round(&mut self, height: i64, round: i32, host: &mut impl Host) -> Step {
        let rs = &mut self.rs;
        if rs.height != height
            || round < rs.round
            || (rs.round == round && rs.step != RoundStep::NewHeight)
        {
            return Ok(());
        }
        if rs.round < round {
            // Votes keep the validators of round 0. Their order is the same.
            let rounds = round
                .checked_sub(rs.round)
                .ok_or_else(|| Halt("int32 overflow".into()))?;
            rs.validators
                .increment_proposer_priority(rounds)
                .map_err(|e| Halt(e.to_string()))?;
        }
        rs.round = round;
        rs.step = RoundStep::NewRound;
        if round != 0 {
            // Round 0 may have got its proposal during `NewHeight`.
            rs.proposal = None;
            rs.proposal_block = None;
            rs.proposal_block_parts = None;
        }
        // Votes of the next round can make this node skip to it.
        rs.votes.set_round(next(round)?);
        rs.triggered_timeout_precommit = false;
        host.event(rs, Event::NewRound);

        let waits =
            self.timeouts.waits_for_txs() && round == 0 && !self.needs_proof_block(height, host);
        if !waits {
            return self.enter_propose(height, round, host);
        }
        let interval = self.timeouts.create_empty_blocks_interval;
        if interval > 0 {
            self.schedule(host, interval, round, RoundStep::NewRound);
        }
        Ok(())
    }

    fn needs_proof_block(&self, height: i64, host: &mut impl Host) -> bool {
        height == self.chain.initial_height || host.needs_proof_block(height)
    }

    fn enter_propose(&mut self, height: i64, round: i32, host: &mut impl Host) -> Step {
        if self.rs.is_past(height, round, RoundStep::Propose) {
            return Ok(());
        }
        let Timeouts {
            propose,
            propose_delta,
            ..
        } = self.timeouts;
        let wait = timeout(propose, propose_delta, round);
        self.schedule(host, wait, round, RoundStep::Propose);
        if let Some(address) = self.address()
            && self.rs.validators.has_address(&address)
            && self.proposer()?.address() == address
        {
            self.decide_proposal(height, round, &address, host)?;
        }
        self.rs.round = round;
        self.rs.step = RoundStep::Propose;
        host.event(&self.rs, Event::NewRoundStep);
        if self.rs.is_proposal_complete() {
            self.enter_prevote(height, self.rs.round, host)?;
        }
        Ok(())
    }

    /// The address of this validator.
    fn address(&self) -> Option<Vec<u8>> {
        self.key.as_ref().map(PubKey::address)
    }

    /// The key of the proposer of this round.
    fn proposer(&mut self) -> Result<PubKey, Halt> {
        match self.rs.validators.get_proposer() {
            Some(proposer) => Ok(proposer.pub_key),
            None => halt("there are no validators"),
        }
    }

    fn decide_proposal(
        &mut self,
        height: i64,
        round: i32,
        address: &[u8],
        host: &mut impl Host,
    ) -> Step {
        let rs = &self.rs;
        let (block, parts) = match (&rs.valid_block, &rs.valid_block_parts) {
            (Some(block), Some(parts)) => (Arc::clone(block), Arc::clone(parts)),
            _ => {
                let last_commit = if rs.height == self.chain.initial_height {
                    Commit::default()
                } else {
                    match &rs.last_commit {
                        Some(votes) if votes.has_two_thirds_majority() => self.commit_of(votes)?,
                        // Go: "This shouldn't happen."
                        _ => return Ok(()),
                    }
                };
                let (block, parts) =
                    host.create_block(&self.chain, rs.height, last_commit, address)?;
                (Arc::new(block), Arc::new(parts))
            }
        };
        // Go goes on if this fails. But a signature that is not preceded by the
        // reason for it in the log could be followed by a conflicting one.
        if host.sync_log().is_err() {
            return Ok(());
        }
        let id = block.id(&parts);
        let mut proposal = Proposal::new(height, round, self.rs.valid_round, id, host.now());
        if host
            .sign_proposal(&self.chain.chain_id, &mut proposal)
            .is_err()
        {
            return Ok(());
        }
        host.send(Input::Proposal(proposal));
        for index in 0..parts.total() as usize {
            let Some(part) = parts.get_part(index) else {
                return halt("a proposed block without all its parts");
            };
            // Go has the round before it entered this step, which is the same.
            host.send(Input::Part {
                height: self.rs.height,
                round: self.rs.round,
                part,
            });
        }
        Ok(())
    }

    fn commit_of(&self, precommits: &VoteSet) -> Result<Commit, Halt> {
        let commit = precommits.make_extended_commit(&self.chain.params.abci);
        Ok(commit.map_err(Halt)?.to_commit())
    }

    fn enter_prevote(&mut self, height: i64, round: i32, host: &mut impl Host) -> Step {
        if self.rs.is_past(height, round, RoundStep::Prevote) {
            return Ok(());
        }
        let id = self.prevote(host)?;
        self.sign_add_vote(PREVOTE_TYPE, id, host)?;
        self.rs.round = round;
        self.rs.step = RoundStep::Prevote;
        host.event(&self.rs, Event::NewRoundStep);
        Ok(())
    }

    /// What to prevote.
    fn prevote(&self, host: &mut impl Host) -> Result<BlockId, Halt> {
        let rs = &self.rs;
        if let (Some(block), Some(parts)) = (&rs.locked_block, &rs.locked_block_parts) {
            return Ok(block.id(parts));
        }
        let (Some(block), Some(parts)) = (&rs.proposal_block, &rs.proposal_block_parts) else {
            return Ok(BlockId::default());
        };
        if host.validate_block(&self.chain, block).is_err() || !host.accepts(&self.chain, block)? {
            return Ok(BlockId::default());
        }
        Ok(block.id(parts))
    }

    fn enter_prevote_wait(&mut self, height: i64, round: i32, host: &mut impl Host) -> Step {
        if self.rs.is_past(height, round, RoundStep::PrevoteWait) {
            return Ok(());
        }
        if !has_any(self.rs.votes.prevotes(round)) {
            return halt(format!(
                "entering prevote wait step ({height}/{round}), but prevotes does not have any +2/3 votes"
            ));
        }
        let Timeouts {
            prevote,
            prevote_delta,
            ..
        } = self.timeouts;
        let wait = timeout(prevote, prevote_delta, round);
        self.schedule(host, wait, round, RoundStep::PrevoteWait);
        self.rs.round = round;
        self.rs.step = RoundStep::PrevoteWait;
        host.event(&self.rs, Event::NewRoundStep);
        Ok(())
    }

    fn enter_precommit(&mut self, height: i64, round: i32, host: &mut impl Host) -> Step {
        if self.rs.is_past(height, round, RoundStep::Precommit) {
            return Ok(());
        }
        let id = self.precommit(round, host)?;
        self.sign_add_vote(PRECOMMIT_TYPE, id, host)?;
        self.rs.round = round;
        self.rs.step = RoundStep::Precommit;
        host.event(&self.rs, Event::NewRoundStep);
        Ok(())
    }

    /// Locks or unlocks, and returns what to precommit.
    fn precommit(&mut self, round: i32, host: &mut impl Host) -> Result<BlockId, Halt> {
        let rs = &mut self.rs;
        let Some(id) = majority(rs.votes.prevotes(round)) else {
            return Ok(BlockId::default());
        };
        host.event(rs, Event::Polka);
        let (pol_round, _) = rs.votes.pol_info();
        if pol_round < round {
            return halt(format!(
                "this POLRound should be {round} but got {pol_round}"
            ));
        }
        if id.hash.is_empty() {
            if rs.locked_block.is_some() {
                rs.unlock();
                host.event(rs, Event::Unlock);
            }
            return Ok(BlockId::default());
        }
        if is(rs.locked_block.as_ref(), &id.hash) {
            rs.locked_round = round;
            host.event(rs, Event::Relock);
            return Ok(id);
        }
        if let Some(block) = &rs.proposal_block
            && block.hash() == id.hash
        {
            if let Err(e) = host.validate_block(&self.chain, block) {
                return halt(format!(
                    "precommit step; +2/3 prevoted for an invalid block: {e}"
                ));
            }
            rs.locked_round = round;
            rs.locked_block = rs.proposal_block.clone();
            rs.locked_block_parts = rs.proposal_block_parts.clone();
            host.event(rs, Event::Lock);
            return Ok(id);
        }
        // Most prevoted for a block that is not here. Get it.
        rs.unlock();
        if !has_header(rs.proposal_block_parts.as_ref(), &id.part_set_header) {
            rs.proposal_block = None;
            rs.proposal_block_parts = empty_parts(&id.part_set_header);
        }
        host.event(rs, Event::Unlock);
        Ok(BlockId::default())
    }

    fn enter_precommit_wait(&mut self, height: i64, round: i32, host: &mut impl Host) -> Step {
        let rs = &self.rs;
        if rs.height != height
            || round < rs.round
            || (rs.round == round && rs.triggered_timeout_precommit)
        {
            return Ok(());
        }
        if !has_any(rs.votes.precommits(round)) {
            return halt(format!(
                "entering precommit wait step ({height}/{round}), but precommits does not have any +2/3 votes"
            ));
        }
        let Timeouts {
            precommit,
            precommit_delta,
            ..
        } = self.timeouts;
        let wait = timeout(precommit, precommit_delta, round);
        self.schedule(host, wait, round, RoundStep::PrecommitWait);
        self.rs.triggered_timeout_precommit = true;
        host.event(&self.rs, Event::NewRoundStep);
        Ok(())
    }

    fn enter_commit(&mut self, height: i64, commit_round: i32, host: &mut impl Host) -> Step {
        let rs = &mut self.rs;
        if rs.height != height || RoundStep::Commit <= rs.step {
            return Ok(());
        }
        let Some(id) = majority(rs.votes.precommits(commit_round)) else {
            return halt("RunActionCommit() expects +2/3 precommits");
        };
        if is(rs.locked_block.as_ref(), &id.hash) {
            rs.proposal_block = rs.locked_block.clone();
            rs.proposal_block_parts = rs.locked_block_parts.clone();
        }
        if !is(rs.proposal_block.as_ref(), &id.hash)
            && !has_header(rs.proposal_block_parts.as_ref(), &id.part_set_header)
        {
            // Wait for the block.
            rs.proposal_block = None;
            rs.proposal_block_parts = empty_parts(&id.part_set_header);
            host.event(rs, Event::ValidBlock);
        }
        rs.step = RoundStep::Commit;
        rs.commit_round = commit_round;
        rs.commit_time = host.now();
        host.event(rs, Event::NewRoundStep);
        self.try_finalize_commit(height, host)
    }

    fn try_finalize_commit(&mut self, height: i64, host: &mut impl Host) -> Step {
        let rs = &self.rs;
        if rs.height != height {
            return halt(format!(
                "tryFinalizeCommit() cs.Height: {} vs height: {height}",
                rs.height
            ));
        }
        match majority(rs.votes.precommits(rs.commit_round)) {
            Some(id) if is(rs.proposal_block.as_ref(), &id.hash) => {
                self.finalize_commit(height, &id, host)
            }
            _ => Ok(()),
        }
    }

    fn finalize_commit(&mut self, height: i64, id: &BlockId, host: &mut impl Host) -> Step {
        let rs = &self.rs;
        if rs.step != RoundStep::Commit {
            return Ok(());
        }
        let (Some(block), Some(parts), Some(precommits)) = (
            &rs.proposal_block,
            &rs.proposal_block_parts,
            rs.votes.precommits(rs.commit_round),
        ) else {
            return halt("no block to commit");
        };
        if !parts.has_header(&id.part_set_header) {
            return halt("expected ProposalBlockParts header to be commit header");
        }
        if let Err(e) = host.validate_block(&self.chain, block) {
            return halt(format!("+2/3 committed an invalid block: {e}"));
        }
        // A crash before the end of the height is logged repeats it from the log.
        // After it, the block is applied from the store.
        host.save_block(block, parts, self.commit_of(precommits)?)?;
        if let Err(e) = host.log_end_of_height(height) {
            return halt(format!(
                "failed to write {{{height}}} msg to consensus WAL due to {e}; check your file system and restart the node"
            ));
        }
        let chain = host.apply_block(&self.chain, block, parts)?;
        self.update_to_state(chain, host)?;
        // The key of a remote signer can change. Go keeps the old one if the
        // signer does not answer.
        if let Ok(key) = host.key() {
            self.key = key;
        }
        self.schedule_first_round(host);
        Ok(())
    }

    fn update_to_state(&mut self, chain: Chain, host: &mut impl Host) -> Step {
        let rs = &self.rs;
        if rs.height != chain.last_block_height {
            return halt(format!(
                "updateToState() expected state height of {} but found {}",
                rs.height, chain.last_block_height
            ));
        }
        let precommits = rs.votes.precommits(rs.commit_round);
        if majority(precommits).is_none() {
            return halt(format!(
                "wanted to form a commit, but precommits (H/R: {}/{}) didn't have 2/3+",
                chain.last_block_height, rs.commit_round
            ));
        }
        let last_commit = precommits.cloned();
        self.rs = first_round(&self.timeouts, &chain, rs.commit_time, last_commit, host)?;
        self.chain = chain;
        host.event(&self.rs, Event::NewRoundStep);
        Ok(())
    }

    fn max_block_bytes(&self) -> i64 {
        match self.chain.params.block.max_bytes {
            -1 => MAX_BLOCK_SIZE,
            max => max,
        }
    }

    fn set_proposal(&mut self, proposal: Proposal) -> Result<(), Refusal> {
        let rs = &self.rs;
        if rs.proposal.is_some() || proposal.height != rs.height || proposal.round != rs.round {
            return Ok(());
        }
        if proposal.pol_round < -1
            || (proposal.pol_round >= 0 && proposal.pol_round >= proposal.round)
        {
            return Err(Refusal::ProposalPolRound);
        }
        let proposer = self.proposer().map_err(|_| Refusal::ProposalSignature)?;
        let signed = proposal.sign_bytes(&self.chain.chain_id);
        if !signed.is_ok_and(|bytes| proposer.verify_signature(&bytes, &proposal.signature)) {
            return Err(Refusal::ProposalSignature);
        }
        let header = &proposal.block_id.part_set_header;
        let max_parts = (self.max_block_bytes() - 1) / i64::from(BLOCK_PART_SIZE_BYTES) + 1;
        if i64::from(header.total) > max_parts {
            return Err(Refusal::TooManyParts);
        }
        // They are there already if most voted for a block before this came.
        if self.rs.proposal_block_parts.is_none() {
            self.rs.proposal_block_parts = empty_parts(header);
        }
        self.rs.proposal = Some(proposal);
        Ok(())
    }

    fn add_proposal_block_part(
        &mut self,
        height: i64,
        part: &Part,
        host: &mut impl Host,
    ) -> (bool, Result<(), Refusal>) {
        let max = self.max_block_bytes();
        if self.rs.height != height {
            return (false, Ok(()));
        }
        // Parts can also be of another round, or of a proposal that is not here.
        let Some(parts) = &mut self.rs.proposal_block_parts else {
            return (false, Ok(()));
        };
        let added = match Arc::make_mut(parts).add_part(part) {
            Ok(added) => added,
            Err(e) => return (false, Err(Refusal::Part(e))),
        };
        let size = parts.byte_size();
        if size > max {
            return (added, Err(Refusal::TooBig { size, max }));
        }
        if added && parts.is_complete() {
            match Proposed::decode(parts.get_bytes().unwrap_or_default()) {
                Ok(block) => self.rs.proposal_block = Some(Arc::new(block)),
                Err(e) => return (added, Err(Refusal::Block(e))),
            }
            host.event(&self.rs, Event::CompleteProposal);
        }
        (added, Ok(()))
    }

    fn handle_complete_proposal(&mut self, height: i64, host: &mut impl Host) -> Step {
        let rs = &mut self.rs;
        let majority = majority(rs.votes.prevotes(rs.round));
        if let Some(id) = &majority
            && !id.is_zero()
            && rs.valid_round < rs.round
            && is(rs.proposal_block.as_ref(), &id.hash)
        {
            set_valid(rs, rs.round);
        }
        if rs.step <= RoundStep::Propose && rs.is_proposal_complete() {
            self.enter_prevote(height, self.rs.round, host)?;
            if majority.is_some() {
                self.enter_precommit(height, self.rs.round, host)?;
            }
        } else if rs.step == RoundStep::Commit {
            self.try_finalize_commit(height, host)?;
        }
        Ok(())
    }

    fn try_add_vote(
        &mut self,
        vote: &Vote,
        peer: &str,
        host: &mut impl Host,
    ) -> Result<(bool, Result<(), Refusal>), Halt> {
        let (added, error) = match self.add_vote(vote, peer, host)? {
            Ok(added) => return Ok((added, Ok(()))),
            Err(refused) => refused,
        };
        Ok(match error {
            VoteError::Conflicting { vote_a, vote_b } => {
                let Some(address) = self.address() else {
                    return Ok((false, Err(Refusal::NoKey)));
                };
                let validator = vote_a.validator_address.clone();
                if vote.validator_address != address {
                    host.report_conflict(*vote_a, *vote_b);
                }
                (added, Err(Refusal::ConflictingVotes(validator)))
            }
            VoteError::NonDeterministicSignature(_) => (added, Ok(())),
            error => (added, Err(Refusal::Vote(error.to_string()))),
        })
    }

    fn add_vote(
        &mut self,
        vote: &Vote,
        peer: &str,
        host: &mut impl Host,
    ) -> Result<Result<bool, (bool, VoteError)>, Halt> {
        let rs = &mut self.rs;
        // Precommits for the last block are used until round 0 begins.
        if vote.height.checked_add(1) == Some(rs.height) && vote.vote_type == PRECOMMIT_TYPE {
            if rs.step != RoundStep::NewHeight {
                return Ok(Ok(false));
            }
            let Some(last_commit) = &mut rs.last_commit else {
                // Go panics if a peer sends this before the first block of a
                // chain with a later initial height.
                let error = VoteError::Other("there is no last block".into());
                return Ok(Err((false, error)));
            };
            let error = match last_commit.add_vote(vote) {
                Ok(true) => None,
                Err((true, error)) => Some(error),
                not_added => return Ok(not_added),
            };
            let has_all = last_commit.has_all();
            host.event(rs, Event::Vote(vote.clone()));
            if self.timeouts.skip_commit && has_all {
                self.enter_new_round(self.rs.height, 0, host)?;
            }
            return Ok(added(error));
        }
        if vote.height != rs.height {
            return Ok(Ok(false));
        }
        if !vote.extension.is_empty() || !vote.extension_signature.is_empty() {
            let error = format!(
                "received vote with vote extension for height {} (extensions disabled) from peer ID {peer}",
                vote.height
            );
            return Ok(Err((false, VoteError::Other(error))));
        }
        let (height, round) = (rs.height, vote.round);
        let error = match rs.votes.add_vote(vote, peer) {
            Ok(true) => None,
            Err((true, error)) => Some(error),
            not_added => return Ok(not_added),
        };
        host.event(rs, Event::Vote(vote.clone()));
        if vote.vote_type == PREVOTE_TYPE {
            self.added_prevote(height, round, host)?;
        } else {
            self.added_precommit(height, round, host)?;
        }
        Ok(added(error))
    }

    fn added_prevote(&mut self, height: i64, round: i32, host: &mut impl Host) -> Step {
        let rs = &mut self.rs;
        let has_any = has_any(rs.votes.prevotes(round));
        let majority = majority(rs.votes.prevotes(round));
        if let Some(id) = &majority {
            if rs.locked_block.is_some()
                && rs.locked_round < round
                && round <= rs.round
                && !is(rs.locked_block.as_ref(), &id.hash)
            {
                rs.unlock();
                host.event(rs, Event::Unlock);
            }
            if !id.hash.is_empty() && rs.valid_round < round && round == rs.round {
                if is(rs.proposal_block.as_ref(), &id.hash) {
                    set_valid(rs, round);
                } else {
                    // Get the block that most voted for.
                    rs.proposal_block = None;
                }
                if !has_header(rs.proposal_block_parts.as_ref(), &id.part_set_header) {
                    rs.proposal_block_parts = empty_parts(&id.part_set_header);
                }
                host.event(rs, Event::ValidBlock);
            }
        }
        if rs.round < round && has_any {
            return self.enter_new_round(height, round, host);
        }
        if rs.round == round && RoundStep::Prevote <= rs.step {
            return match majority {
                Some(id) if rs.is_proposal_complete() || id.hash.is_empty() => {
                    self.enter_precommit(height, round, host)
                }
                _ if has_any => self.enter_prevote_wait(height, round, host),
                _ => Ok(()),
            };
        }
        let is_proof_of_lock = |proposal: &Proposal| proposal.pol_round == round;
        if rs.proposal.as_ref().is_some_and(is_proof_of_lock) && rs.is_proposal_complete() {
            return self.enter_prevote(height, self.rs.round, host);
        }
        Ok(())
    }

    fn added_precommit(&mut self, height: i64, round: i32, host: &mut impl Host) -> Step {
        let precommits = self.rs.votes.precommits(round);
        let has_any = has_any(precommits);
        let has_all = precommits.is_some_and(VoteSet::has_all);
        match majority(precommits) {
            Some(id) => {
                self.enter_new_round(height, round, host)?;
                self.enter_precommit(height, round, host)?;
                if id.hash.is_empty() {
                    return self.enter_precommit_wait(height, round, host);
                }
                self.enter_commit(height, round, host)?;
                if self.timeouts.skip_commit && has_all {
                    self.enter_new_round(self.rs.height, 0, host)?;
                }
                Ok(())
            }
            None if self.rs.round <= round && has_any => {
                self.enter_new_round(height, round, host)?;
                self.enter_precommit_wait(height, round, host)
            }
            None => Ok(()),
        }
    }

    /// Later than the block that is voted on, so that the time of the next block
    /// is later too.
    fn vote_time(&self, host: &mut impl Host) -> Time {
        let now = host.now();
        let rs = &self.rs;
        match rs.locked_block.as_ref().or(rs.proposal_block.as_ref()) {
            Some(block) => now.max(add(block.block().header.time, MILLISECOND)),
            None => now,
        }
    }

    /// Votes, if this node is a validator.
    fn sign_add_vote(&self, vote_type: i32, block_id: BlockId, host: &mut impl Host) -> Step {
        let Some(address) = self.address() else {
            return Ok(());
        };
        let Some((index, _)) = self.rs.validators.get_by_address(&address) else {
            return Ok(());
        };
        if host.sync_log().is_err() {
            return Ok(());
        }
        let mut vote = Vote {
            vote_type,
            height: self.rs.height,
            round: self.rs.round,
            block_id,
            timestamp: self.vote_time(host),
            validator_address: address,
            validator_index: index,
            ..Vote::default()
        };
        if host.sign_vote(&self.chain.chain_id, &mut vote).is_ok() {
            host.send(Input::Vote(vote));
        }
        Ok(())
    }
}

/// `SafeAddInt32(round, 1)`.
fn next(round: i32) -> Result<i32, Halt> {
    round
        .checked_add(1)
        .ok_or_else(|| Halt("int32 overflow".into()))
}

/// A vote was added. One that conflicts with another can be, if a peer claims that
/// most voted like that.
fn added(error: Option<VoteError>) -> Result<bool, (bool, VoteError)> {
    match error {
        None => Ok(true),
        Some(error) => Err((true, error)),
    }
}

/// The proposed block is one that most prevoted for in this round.
fn set_valid(rs: &mut RoundState, round: i32) {
    rs.valid_round = round;
    rs.valid_block = rs.proposal_block.clone();
    rs.valid_block_parts = rs.proposal_block_parts.clone();
}

/// `votesFromSeenCommit`.
fn last_votes(chain: &Chain, commit: &Commit) -> Result<VoteSet, Halt> {
    let failed = |why| Halt(format!("failed to reconstruct last commit; {why}"));
    let height = chain.last_block_height;
    if commit.height != height {
        return Err(failed(format!(
            "heights don't match in votesFromSeenCommit {}!={height}",
            commit.height
        )));
    }
    let votes = VoteSet::from_commit(&chain.chain_id, commit, chain.last_validators.clone())
        .map_err(failed)?;
    if votes.has_two_thirds_majority() {
        Ok(votes)
    } else {
        Err(failed("commit does not have +2/3 majority".into()))
    }
}

/// The state before round 0 of the height after `chain`. `commit_time` is Go's
/// zero time after a start.
fn first_round(
    timeouts: &Timeouts,
    chain: &Chain,
    commit_time: Time,
    last_commit: Option<VoteSet>,
    host: &mut impl Host,
) -> Result<RoundState, Halt> {
    let height = match chain.last_block_height {
        0 => chain.initial_height,
        height => height + 1,
    };
    // The Hub does not have them, and its application would refuse them.
    if chain.params.abci.vote_extensions_enabled(height) != Ok(false) {
        return halt(format!(
            "gaia-rs has no vote extensions, which height {height} needs"
        ));
    }
    let from = if commit_time.is_zero() {
        host.now()
    } else {
        commit_time
    };
    Ok(RoundState {
        height,
        round: 0,
        step: RoundStep::NewHeight,
        start_time: add(from, timeouts.commit),
        commit_time,
        validators: chain.validators.clone(),
        proposal: None,
        proposal_block: None,
        proposal_block_parts: None,
        locked_round: -1,
        locked_block: None,
        locked_block_parts: None,
        valid_round: -1,
        valid_block: None,
        valid_block_parts: None,
        votes: HeightVoteSet::new(&chain.chain_id, height, chain.validators.clone(), false),
        commit_round: -1,
        last_commit,
        last_validators: chain.last_validators.clone(),
        triggered_timeout_precommit: false,
    })
}
