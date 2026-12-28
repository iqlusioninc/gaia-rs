//! The messages about the rounds in which validators agree on a block
//! (`consensus/reactor.go`).
//!
//! The state machine runs in the thread that calls [`Consensus::step`]. The tasks
//! that tell the peers what they lack see a copy of its state, as in CometBFT.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

use consensus::ConsensusMessage;
use consensus::peer_state::{NewRoundStep, PeerRoundState, PeerState, VoteSetReader};
use consensus::reactor::validate_height;
use consensus::ticker::system_now;
use consensus::vote_set::BitArray;
use ctypes::vote::{PRECOMMIT_TYPE, PREVOTE_TYPE};
use ctypes::{BlockId, Vote};
use gaia_consensus::{Blocks, Event, Halt, Input, OnEvent, Refusal, RoundState, RoundStep};
use gaia_consensus::{Runner, VoteSet};
use gaia_execution::Stores;
use p2p::{ChannelDescriptor, Envelope, NodeId, Peer, Switch, WeakSwitch};
use tokio::runtime::Handle;

use crate::Mempool;
use crate::blocksync::lock;

/// Is called with what happens in consensus. This must not take long.
pub type Listener = Box<dyn Fn(&RoundState, &Event) + Send + Sync>;

pub(crate) const STATE_CHANNEL: u8 = 0x20;
pub(crate) const DATA_CHANNEL: u8 = 0x21;
pub(crate) const VOTE_CHANNEL: u8 = 0x22;
pub(crate) const VOTE_SET_BITS_CHANNEL: u8 = 0x23;

/// `maxMsgSize`. Celestia's is half of it.
const MAX_MESSAGE: usize = 1 << 20;
/// `msgQueueSize`.
const QUEUE: usize = 1000;
/// `PeerGossipSleepDuration`.
const GOSSIP_INTERVAL: Duration = Duration::from_millis(100);
/// `PeerQueryMaj23SleepDuration`.
const MAJORITY_INTERVAL: Duration = Duration::from_secs(2);
/// How old the copy of the state may get while there are messages to handle. Each
/// copy costs time, also because the machine then has to copy a block that is not
/// complete when it adds a part.
const COPY_INTERVAL: Duration = Duration::from_millis(2);

/// What a peer sent for the state machine.
#[derive(Debug)]
enum Received {
    Input(Input),
    /// It has more than 2/3 of the votes for a block.
    Majority {
        height: i64,
        round: i32,
        vote_type: i32,
        block_id: BlockId,
    },
}

/// `votesToContributeToBecomeGoodPeer` and `blocksToContributeToBecomeGoodPeer`.
const GOOD_AFTER: usize = if cfg!(test) { 10 } else { 10_000 };

/// What to do next for a peer.
#[derive(Debug, PartialEq)]
pub(crate) enum Next {
    /// Send these. If that worked, the peer has what the first one is about.
    Send(Vec<ConsensusMessage>),
    /// Look again.
    Again,
    /// There is nothing to send now.
    Wait,
}

/// Exchanges proposals, parts of blocks, and votes with other nodes.
pub struct Consensus {
    stores: Stores,
    initial_height: i64,
    state: RwLock<Option<Arc<RoundState>>>,
    /// Until then, blocks come from block sync, and this ignores most messages.
    started: AtomicBool,
    stopped: AtomicBool,
    inbox: SyncSender<(NodeId, Received)>,
    received: Mutex<Receiver<(NodeId, Received)>>,
    peers: Mutex<HashMap<NodeId, Arc<PeerState>>>,
    /// If the validators only make blocks when there are transactions.
    txs: OnceLock<Mempool>,
    listener: OnceLock<Listener>,
    switch: Mutex<WeakSwitch>,
    runtime: OnceLock<Handle>,
    me: Weak<Self>,
}

impl fmt::Debug for Consensus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.state() {
            Some(rs) => write!(f, "consensus at {}/{}", rs.height, rs.round),
            None => write!(f, "consensus that did not start"),
        }
    }
}

fn step_message(rs: &RoundState) -> ConsensusMessage {
    let now = system_now();
    let seconds = i128::from(now.seconds) - i128::from(rs.start_time.seconds);
    let nanos = seconds * 1_000_000_000 + i128::from(now.nanos - rs.start_time.nanos);
    ConsensusMessage::NewRoundStep {
        height: rs.height,
        round: rs.round,
        step: rs.step,
        seconds_since_start_time: i64::try_from(nanos / 1_000_000_000).unwrap_or(i64::MAX),
        last_commit_round: rs.last_commit.as_ref().map_or(-1, VoteSet::round),
    }
}

/// The votes for this block that this node has. `None` if it knows of no vote for it.
fn votes_for(rs: &RoundState, round: i32, vote_type: i32, block: &BlockId) -> Option<BitArray> {
    votes(rs, round, vote_type).and_then(|votes| votes.bit_array_by_block_id(block))
}

fn votes(rs: &RoundState, round: i32, vote_type: i32) -> Option<&VoteSet> {
    match vote_type {
        PREVOTE_TYPE => rs.votes.prevotes(round),
        PRECOMMIT_TYPE => rs.votes.precommits(round),
        _ => None,
    }
}

impl Consensus {
    /// Waits for [`Self::start`]. `stores` has the blocks that peers may lack.
    #[must_use]
    pub fn new(stores: Stores, initial_height: i64) -> Arc<Self> {
        let (inbox, received) = sync_channel(QUEUE);
        Arc::new_cyclic(|me| Self {
            stores,
            initial_height,
            state: RwLock::default(),
            started: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            inbox,
            received: Mutex::new(received),
            peers: Mutex::default(),
            txs: OnceLock::new(),
            listener: OnceLock::new(),
            switch: Mutex::default(),
            runtime: OnceLock::new(),
            me: me.clone(),
        })
    }

    /// Tells the state machine when there are transactions in this.
    pub(crate) fn wait_for(&self, txs: Mempool) {
        let _ = self.txs.set(txs);
    }

    /// Also tells this what happens, from now on.
    pub(crate) fn listen(&self, listener: Listener) {
        let _ = self.listener.set(listener);
    }

    /// What the peer said about itself.
    pub(crate) fn peer(&self, peer: &NodeId) -> Option<Arc<PeerState>> {
        lock(&self.peers).get(peer).cloned()
    }

    /// The height that the peer said it is at.
    pub(crate) fn peer_height(&self, peer: &NodeId) -> Option<i64> {
        lock(&self.peers).get(peer).map(|peer| peer.height())
    }

    /// Tells the peers what happens. This belongs into the
    /// [`Parts`](gaia_consensus::Parts) of the [`Runner`].
    pub fn events(self: &Arc<Self>) -> OnEvent {
        let this = Arc::clone(self);
        Box::new(move |rs, event| this.on_event(rs, event))
    }

    fn on_event(&self, rs: &RoundState, event: &Event) {
        // While the machine starts and recovers, this would ignore what peers send as
        // an answer, and they would not send it again. `start` tells them.
        if !self.started() {
            return;
        }
        if let Some(listener) = self.listener.get() {
            listener(rs, event);
        }
        match event {
            Event::NewRoundStep => {
                // Before others hear of it, as they may answer at once.
                self.publish(rs);
                self.broadcast(&step_message(rs));
            }
            Event::ValidBlock => {
                if let Some(parts) = &rs.proposal_block_parts {
                    self.broadcast(&ConsensusMessage::NewValidBlock {
                        height: rs.height,
                        round: rs.round,
                        block_part_set_header: parts.header(),
                        block_parts: BitArray(parts.bit_array()),
                        is_commit: rs.step == RoundStep::Commit,
                    });
                }
            }
            Event::Vote(vote) => self.broadcast(&ConsensusMessage::HasVote {
                height: vote.height,
                round: vote.round,
                vote_type: vote.vote_type,
                index: vote.validator_index,
            }),
            _ => {}
        }
    }

    /// Block sync is over (`SwitchToConsensus`). From now on, call [`Self::step`] with
    /// this runner.
    pub fn start<B: Blocks>(&self, runner: &Runner<B>) {
        let rs = runner.machine().round_state();
        self.publish(rs);
        self.started.store(true, Ordering::SeqCst);
        // Peers that connected in the meantime were not told.
        self.broadcast(&step_message(rs));
    }

    /// Runs the state machine for this long, or until it begins with another height.
    /// Then this returns whether it did. The node must stop on an error.
    pub fn step<B: Blocks>(&self, runner: &mut Runner<B>, wait: Duration) -> Result<bool, Halt> {
        let received = lock(&self.received);
        let height = runner.machine().round_state().height;
        let until = Instant::now() + wait;
        let mut copied = Instant::now();
        // What the caller did with the runner.
        self.publish(runner.machine().round_state());
        let mut changed = false;
        loop {
            if self.txs.get().is_some_and(Mempool::take_news) {
                runner.txs_available()?;
                changed = true;
            }
            let ready = runner.advance()?;
            let message = received.try_recv().ok();
            let idle = !ready && message.is_none();
            changed |= !idle;
            if let Some((peer, message)) = message {
                self.give(runner, &peer, message)?;
            }
            let next = runner.machine().round_state().height != height;
            let left = until.saturating_duration_since(Instant::now());
            let done = next || left.is_zero();
            if changed && (idle || done || copied.elapsed() >= COPY_INTERVAL) {
                self.publish(runner.machine().round_state());
                (changed, copied) = (false, Instant::now());
            }
            if done {
                return Ok(next);
            }
            if idle {
                // The clock may be set, so this does not rely on it for long.
                let mut wait = left.min(Duration::from_millis(50));
                if let Some(deadline) = runner.deadline() {
                    let now = system_now();
                    let seconds = deadline.seconds.saturating_sub(now.seconds);
                    let nanos = seconds
                        .saturating_mul(1_000_000_000)
                        .saturating_add(i64::from(deadline.nanos - now.nanos));
                    wait = wait.min(Duration::from_nanos(nanos.try_into().unwrap_or(0)));
                }
                if let Ok((peer, message)) = received.recv_timeout(wait) {
                    changed = true;
                    self.give(runner, &peer, message)?;
                }
            }
        }
    }

    fn give<B: Blocks>(
        &self,
        runner: &mut Runner<B>,
        peer: &NodeId,
        message: Received,
    ) -> Result<(), Halt> {
        match message {
            Received::Input(input) => {
                let vote = matches!(input, Input::Vote(_));
                let handled = runner.receive(input, &peer.to_string())?;
                if handled.added {
                    self.count(peer, vote);
                }
                if let Some(refusal) = handled.refusal {
                    tracing::debug!(%peer, %refusal, "a message was refused");
                    if refusal == Refusal::TooManyParts {
                        self.disconnect(peer, &refusal.to_string());
                    }
                }
            }
            Received::Majority {
                height,
                round,
                vote_type,
                block_id,
            } => {
                if runner.machine().round_state().height != height {
                    return Ok(());
                }
                let id = peer.to_string();
                let result = runner.set_peer_majority(round, vote_type, &id, block_id.clone());
                if let Err(error) = result {
                    self.disconnect(peer, &error);
                    return Ok(());
                }
                // The peer can then send the votes that this node lacks.
                let rs = runner.machine().round_state();
                let votes = votes_for(rs, round, vote_type, &block_id).unwrap_or_default();
                if let Some(peer) = self.switch().and_then(|switch| switch.get_peer(peer)) {
                    let message = ConsensusMessage::VoteSetBits {
                        height,
                        round,
                        vote_type,
                        block_id,
                        votes,
                    };
                    let _ = peer.try_send(VOTE_SET_BITS_CHANNEL, message.encode());
                }
            }
        }
        Ok(())
    }

    /// The peer sent a vote or a part of a block that this node lacked. The address
    /// book prefers peers that often do (`peerStatsRoutine`).
    fn count(&self, id: &NodeId, vote: bool) {
        let Some(state) = self.peer(id) else {
            return;
        };
        let count = if vote {
            state.record_vote()
        } else {
            state.record_block_part()
        };
        if count.is_multiple_of(GOOD_AFTER)
            && let Some(switch) = self.switch()
            && let Some(peer) = switch.get_peer(id)
        {
            switch.mark_peer_as_good(&peer);
        }
    }

    pub(crate) fn state(&self) -> Option<Arc<RoundState>> {
        let state = self.state.read();
        state
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn publish(&self, rs: &RoundState) {
        let new = Some(Arc::new(rs.clone()));
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let old = std::mem::replace(&mut *state, new);
        drop(state);
        // It may be the last one that has a block.
        drop(old);
    }

    pub(crate) fn started(&self) -> bool {
        self.started.load(Ordering::SeqCst)
    }

    fn switch(&self) -> Option<Switch> {
        lock(&self.switch).upgrade()
    }

    fn broadcast(&self, message: &ConsensusMessage) {
        if let (Some(switch), Some(runtime)) = (self.switch(), self.runtime.get()) {
            // It starts a task for each peer.
            let _context = runtime.enter();
            drop(switch.broadcast(STATE_CHANNEL, message.encode()));
        }
    }

    fn disconnect(&self, peer: &NodeId, reason: &str) {
        let (Some(switch), Some(runtime)) = (self.switch(), self.runtime.get()) else {
            return;
        };
        if let Some(peer) = switch.get_peer(peer) {
            let _context = runtime.enter();
            switch.stop_peer_for_error(&peer, reason);
        }
    }

    /// Queues a message for the state machine. Waits if there are too many, which holds
    /// back all peers.
    fn queue(&self, peer: NodeId, message: Received) {
        let mut item = (peer, message);
        loop {
            match self.inbox.try_send(item) {
                Err(TrySendError::Full(back)) if !self.stopped.load(Ordering::SeqCst) => {
                    item = back;
                    tokio::task::block_in_place(|| {
                        std::thread::sleep(Duration::from_millis(1));
                    });
                }
                _ => return,
            }
        }
    }

    /// Handles a message. On an error, the peer must be disconnected.
    pub(crate) fn handle(
        &self,
        id: NodeId,
        peer: &PeerState,
        channel: u8,
        message: &[u8],
    ) -> Result<(), String> {
        use ConsensusMessage as M;

        let message = M::decode(message)?;
        message.validate_basic()?;
        if channel != STATE_CHANNEL && !self.started() {
            return Ok(());
        }
        match (channel, message) {
            (
                STATE_CHANNEL,
                M::NewRoundStep {
                    height,
                    round,
                    step,
                    seconds_since_start_time,
                    last_commit_round,
                },
            ) => {
                validate_height(height, last_commit_round, self.initial_height)?;
                let step = NewRoundStep {
                    height,
                    round,
                    step,
                    seconds_since_start_time,
                    last_commit_round,
                };
                peer.apply_new_round_step(&step, system_now());
            }
            (
                STATE_CHANNEL,
                M::NewValidBlock {
                    height,
                    round,
                    block_part_set_header,
                    block_parts,
                    is_commit,
                },
            ) => {
                let header = &block_part_set_header;
                peer.apply_new_valid_block(height, round, header, &block_parts, is_commit);
            }
            (
                STATE_CHANNEL,
                M::HasVote {
                    height,
                    round,
                    vote_type,
                    index,
                },
            ) => peer.apply_has_vote(height, round, vote_type, index),
            (
                STATE_CHANNEL,
                M::VoteSetMaj23 {
                    height,
                    round,
                    vote_type,
                    block_id,
                },
            ) => {
                if self.started() && self.state().is_some_and(|rs| rs.height == height) {
                    let majority = Received::Majority {
                        height,
                        round,
                        vote_type,
                        block_id,
                    };
                    self.queue(id, majority);
                }
            }
            (DATA_CHANNEL, M::Proposal(proposal)) => {
                peer.set_has_proposal(&proposal);
                self.queue(id, Received::Input(Input::Proposal(proposal)));
            }
            (
                DATA_CHANNEL,
                M::ProposalPol {
                    height,
                    proposal_pol_round,
                    proposal_pol,
                },
            ) => peer.apply_proposal_pol(height, proposal_pol_round, &proposal_pol),
            (
                DATA_CHANNEL,
                M::BlockPart {
                    height,
                    round,
                    part,
                },
            ) => {
                peer.set_has_proposal_block_part(height, round, part.index as usize);
                let part = Input::Part {
                    height,
                    round,
                    part,
                };
                self.queue(id, Received::Input(part));
            }
            (VOTE_CHANNEL, M::Vote(vote)) => {
                if let Some(rs) = self.state() {
                    let last = rs.last_commit.as_ref().map_or(0, VoteSet::size);
                    peer.ensure_vote_bit_arrays(rs.height, rs.validators.size());
                    peer.ensure_vote_bit_arrays(rs.height - 1, last);
                }
                peer.set_has_vote(&vote);
                self.queue(id, Received::Input(Input::Vote(vote)));
            }
            (
                VOTE_SET_BITS_CHANNEL,
                M::VoteSetBits {
                    height,
                    round,
                    vote_type,
                    block_id,
                    votes,
                },
            ) => {
                let ours = self.state().filter(|rs| rs.height == height);
                let ours = ours.and_then(|rs| votes_for(&rs, round, vote_type, &block_id));
                peer.apply_vote_set_bits(height, round, vote_type, &votes, ours.as_ref());
            }
            // Later versions may have others, so this is no reason to disconnect.
            (channel, message) => tracing::error!(channel, ?message, "unknown message"),
        }
        Ok(())
    }

    /// `gossipDataRoutine`: the next part or proposal that the peer lacks.
    pub(crate) fn next_data(&self, prs: &PeerRoundState, peer: &PeerState) -> Next {
        let Some(rs) = self.state() else {
            return Next::Wait;
        };
        let random = |n| rand::random_range(0..n);
        if let Some(parts) = &rs.proposal_block_parts
            && parts.has_header(&prs.proposal_block_part_set_header)
        {
            let missing = BitArray(parts.bit_array()).sub(&prs.proposal_block_parts);
            let part = missing.pick_random(random).and_then(|i| parts.get_part(i));
            if let Some(part) = part {
                return Next::Send(vec![ConsensusMessage::BlockPart {
                    height: rs.height,
                    round: rs.round,
                    part,
                }]);
            }
        }
        let (first, _) = self.stores.heights();
        if first > 0 && prs.height >= first && prs.height < rs.height {
            return self.next_old_part(prs, peer).unwrap_or(Next::Wait);
        }
        if (rs.height, rs.round) != (prs.height, prs.round) || prs.proposal {
            return Next::Wait;
        }
        let Some(proposal) = rs.proposal.clone() else {
            return Next::Wait;
        };
        let pol_round = proposal.pol_round;
        let mut messages = vec![ConsensusMessage::Proposal(proposal)];
        if pol_round >= 0 {
            // The peer needs these prevotes to accept the proposal.
            let pol = rs.votes.prevotes(pol_round).map(VoteSet::bit_array);
            messages.push(ConsensusMessage::ProposalPol {
                height: rs.height,
                proposal_pol_round: pol_round,
                proposal_pol: pol.unwrap_or_default(),
            });
        }
        Next::Send(messages)
    }

    /// `gossipDataForCatchup`: a part of the block that the peer has to commit next.
    fn next_old_part(&self, prs: &PeerRoundState, peer: &PeerState) -> Option<Next> {
        let load = || -> Result<_, String> {
            let Some(id) = self.stores.block_id(prs.height)? else {
                return Ok(None);
            };
            if prs.proposal_block_parts.is_nil() {
                peer.init_proposal_block_parts(&id.part_set_header);
                return Ok(Some(Next::Again));
            }
            if id.part_set_header != prs.proposal_block_part_set_header {
                return Ok(None);
            }
            let missing = prs.proposal_block_parts.not();
            let Some(index) = missing.pick_random(|n| rand::random_range(0..n)) else {
                return Ok(None);
            };
            let part = self.stores.part(prs.height, index)?;
            Ok(part.map(|part| {
                Next::Send(vec![ConsensusMessage::BlockPart {
                    height: prs.height,
                    round: prs.round,
                    part,
                }])
            }))
        };
        load().unwrap_or_else(|error| {
            tracing::error!(height = prs.height, error, "failed to load a block");
            None
        })
    }

    /// `gossipVotesRoutine`: a vote that the peer lacks.
    pub(crate) fn next_vote(&self, prs: &PeerRoundState, peer: &PeerState) -> Option<Vote> {
        let rs = self.state()?;
        let last = rs.last_commit.as_ref();
        let pick = |votes: Option<&VoteSet>| peer.pick_vote_to_send(votes?);
        if rs.height == prs.height {
            // `gossipVotesForHeight`
            let round = (prs.round != -1 && prs.round <= rs.round).then_some(prs.round);
            let prevotes = |round| rs.votes.prevotes(round);
            let pol = Some(prs.proposal_pol_round).filter(|round| *round != -1);
            let up_to = |step| round.filter(|_| prs.step <= step);
            let vote = None
                .or_else(|| pick(last.filter(|_| prs.step == RoundStep::NewHeight)))
                .or_else(|| up_to(RoundStep::Propose).and_then(|_| pick(prevotes(pol?))))
                .or_else(|| pick(prevotes(up_to(RoundStep::PrevoteWait)?)))
                .or_else(|| pick(rs.votes.precommits(up_to(RoundStep::PrecommitWait)?)))
                .or_else(|| pick(prevotes(round?)))
                .or_else(|| pick(prevotes(pol?)));
            if vote.is_some() {
                return vote;
            }
        }
        if prs.height != 0 && prs.height.checked_add(1) == Some(rs.height) {
            return pick(last);
        }
        let (first, _) = self.stores.heights();
        if first > 0 && prs.height >= first && prs.height <= rs.height - 2 {
            let commit = self.stores.commit_in_next_block(prs.height);
            let commit = commit.unwrap_or_else(|error| {
                tracing::error!(height = prs.height, error, "failed to load a commit");
                None
            })?;
            return peer.pick_vote_to_send(&commit.wrapped_extended_commit() as &dyn VoteSetReader);
        }
        None
    }

    /// `queryMaj23Routine`: tells the peer of a block that has more than 2/3 of the
    /// votes. It answers with those that it has. `which` is one of 4 kinds.
    pub(crate) fn majority(&self, prs: &PeerRoundState, which: u8) -> Option<ConsensusMessage> {
        let rs = self.state()?;
        let (round, vote_type, block_id) = match which {
            0..3 => {
                let (round, vote_type) = match which {
                    0 => (prs.round, PREVOTE_TYPE),
                    1 => (prs.round, PRECOMMIT_TYPE),
                    _ => (prs.proposal_pol_round, PREVOTE_TYPE),
                };
                if rs.height != prs.height || round < 0 {
                    return None;
                }
                let votes = votes(&rs, round, vote_type)?;
                (round, vote_type, votes.two_thirds_majority()?)
            }
            _ => {
                let (first, last) = self.stores.heights();
                if prs.catchup_commit_round == -1 || !(first.max(1)..=last).contains(&prs.height) {
                    return None;
                }
                let commit = if prs.height == last {
                    self.stores.commit(prs.height)
                } else {
                    self.stores.commit_in_next_block(prs.height)
                };
                let commit = commit.ok()??;
                (commit.round, PRECOMMIT_TYPE, commit.block_id)
            }
        };
        Some(ConsensusMessage::VoteSetMaj23 {
            height: prs.height,
            round,
            vote_type,
            block_id,
        })
    }

    fn serves(&self, peer: &Peer) -> bool {
        peer.is_running() && !self.stopped.load(Ordering::SeqCst)
    }

    async fn send_data(self: Arc<Self>, peer: Arc<Peer>, state: Arc<PeerState>) {
        while self.serves(&peer) {
            let prs = state.round_state();
            match self.next_data(&prs, &state) {
                Next::Send(messages) => {
                    for message in messages {
                        if peer.send(DATA_CHANNEL, message.encode()).await {
                            sent(&prs, &state, &message);
                        }
                    }
                }
                Next::Again => {}
                Next::Wait => tokio::time::sleep(GOSSIP_INTERVAL).await,
            }
        }
    }

    async fn send_votes(self: Arc<Self>, peer: Arc<Peer>, state: Arc<PeerState>) {
        while self.serves(&peer) {
            let vote = self.next_vote(&state.round_state(), &state);
            let Some(vote) = vote else {
                tokio::time::sleep(GOSSIP_INTERVAL).await;
                continue;
            };
            let message = ConsensusMessage::Vote(vote.clone());
            if peer.send(VOTE_CHANNEL, message.encode()).await {
                state.set_has_vote(&vote);
            } else {
                tokio::time::sleep(GOSSIP_INTERVAL).await;
            }
        }
    }

    async fn send_majorities(self: Arc<Self>, peer: Arc<Peer>, state: Arc<PeerState>) {
        while self.serves(&peer) {
            for which in 0..4 {
                if let Some(message) = self.majority(&state.round_state(), which) {
                    let _ = peer.try_send(STATE_CHANNEL, message.encode());
                    tokio::time::sleep(MAJORITY_INTERVAL).await;
                }
            }
            tokio::time::sleep(MAJORITY_INTERVAL).await;
        }
    }
}

/// The peer has this now. `prs` is its state that the message was chosen for.
pub(crate) fn sent(prs: &PeerRoundState, peer: &PeerState, message: &ConsensusMessage) {
    match message {
        ConsensusMessage::Proposal(proposal) => peer.set_has_proposal(proposal),
        ConsensusMessage::BlockPart { part, .. } => {
            peer.set_has_proposal_block_part(prs.height, prs.round, part.index as usize);
        }
        _ => {}
    }
}

impl p2p::Reactor for Consensus {
    fn name(&self) -> String {
        "CONSENSUS".into()
    }

    fn channels(&self) -> Vec<ChannelDescriptor> {
        let channel = |id, priority, send_queue_capacity| ChannelDescriptor {
            send_queue_capacity,
            recv_message_capacity: MAX_MESSAGE,
            ..ChannelDescriptor::new(id, priority)
        };
        vec![
            channel(STATE_CHANNEL, 6, 100),
            ChannelDescriptor {
                recv_buffer_capacity: 50 * 4096,
                ..channel(DATA_CHANNEL, 10, 100)
            },
            ChannelDescriptor {
                recv_buffer_capacity: 100 * 100,
                ..channel(VOTE_CHANNEL, 7, 100)
            },
            ChannelDescriptor {
                recv_buffer_capacity: 1024,
                ..channel(VOTE_SET_BITS_CHANNEL, 1, 2)
            },
        ]
    }

    fn set_switch(&self, switch: WeakSwitch) {
        *lock(&self.switch) = switch;
    }

    fn on_start(self: Arc<Self>) -> Result<(), String> {
        self.runtime.get_or_init(Handle::current);
        Ok(())
    }

    fn on_stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    fn init_peer(&self, peer: &Arc<Peer>) -> Result<(), String> {
        let state = Arc::default();
        // Evidence is only for peers that have the block before it.
        consensus::peer_state::attach(peer, &state);
        lock(&self.peers).insert(peer.id(), state);
        Ok(())
    }

    fn add_peer(&self, peer: &Arc<Peer>) {
        let state = lock(&self.peers).get(&peer.id()).cloned();
        let (Some(me), Some(state), Some(runtime)) = (self.me.upgrade(), state, self.runtime.get())
        else {
            return;
        };
        runtime.spawn(me.clone().send_data(peer.clone(), state.clone()));
        runtime.spawn(me.clone().send_votes(peer.clone(), state.clone()));
        runtime.spawn(me.send_majorities(peer.clone(), state));
        if let Some(rs) = self.state().filter(|_| self.started()) {
            let _ = peer.try_send(STATE_CHANNEL, step_message(&rs).encode());
        }
    }

    fn remove_peer(&self, peer: &Arc<Peer>, _: &str) {
        lock(&self.peers).remove(&peer.id());
    }

    fn receive(&self, envelope: Envelope) -> Result<(), String> {
        let id = envelope.src.id();
        let Some(peer) = lock(&self.peers).get(&id).cloned() else {
            return Ok(());
        };
        self.handle(id, &peer, envelope.channel_id, &envelope.message)
    }
}

/// What the state machine would get, for tests without a network.
#[cfg(test)]
impl Consensus {
    pub(crate) fn begin(&self) {
        self.started.store(true, Ordering::SeqCst);
    }

    pub(crate) fn take_inputs(&self) -> Vec<Input> {
        let received = lock(&self.received);
        let inputs = received
            .try_iter()
            .filter_map(|(_, message)| match message {
                Received::Input(input) => Some(input),
                Received::Majority { .. } => None,
            });
        inputs.collect()
    }
}
