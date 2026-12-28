//! Runs the state machine with a write-ahead log, a signer and a timer: the
//! receive routine of `consensus/state.go`, and the recovery of
//! `consensus/replay.go`.
//!
//! What a crash must not do is make a validator sign two different votes for the
//! same step. Two things prevent it. The log has each input before the machine
//! gets it, and is synced before anything is signed, so that a restarted node
//! gets to the same step for the same reasons. And the signer remembers what it
//! signed last, and refuses anything else for that step or an earlier one.
//!
//! The recovery differs from CometBFT's in these points:
//!
//! - It always finds and repairs an entry that a crash cut off. CometBFT can miss
//!   up to 3 bytes of one, and then lose what it logs after them.
//! - If the end of the last height is missing in the log, it is added. CometBFT
//!   goes on without it, and cannot replay the next height after another crash.
//! - A corrupt log is replayed once, after its repair, and not also before it.
//! - A proposal that is signed again gets the time of the first signature. In
//!   CometBFT it keeps the new time, so that its signature is not valid.

use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;

use consensus::ticker::TimeoutTicker;
use consensus::wal::{TimedWalMessage, WalError, WalMessage};
use consensus::{ConsensusMessage, TimeoutInfo, Wal};
use ctypes::{BLOCK_ID_FLAG_COMMIT, Commit, PartSet, Proposal, PubKey, Time, Vote};
use privval::PrivValidator;

use crate::{
    Blocks, Chain, Event, Halt, Handled, Host, Input, Machine, Proposed, RoundState, Timeouts,
};

/// How a node takes part.
#[derive(Debug, Clone, Copy, Default)]
pub struct Config {
    /// How long it waits.
    pub timeouts: Timeouts,
    /// Do not start if the key of this node signed one of this many last blocks,
    /// as another node may still use it (`double_sign_check_height`). 0 turns
    /// this off, which is CometBFT's default.
    pub double_sign_check_height: i64,
}

/// Gets an event with the state in which it happened.
pub type OnEvent = Box<dyn FnMut(&RoundState, &Event) + Send>;

/// What a node consists of.
pub struct Parts<B> {
    /// The write-ahead log.
    pub log: Box<dyn Wal>,
    /// Signs for a validator, or `None` if this node only follows.
    pub signer: Option<Box<dyn PrivValidator>>,
    /// Tells the time.
    pub clock: Box<dyn FnMut() -> Time + Send>,
    /// Gets all events.
    pub events: OnEvent,
    /// Has the blocks.
    pub blocks: B,
}

/// Why a node does not start.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StartError {
    /// The state machine stopped.
    #[error(transparent)]
    Halt(#[from] Halt),
    /// The log is still corrupt after its repair, or cannot be repaired.
    #[error("the write-ahead log is corrupt: {0}")]
    Log(WalError),
    /// Another node may use the same key.
    #[error("found signature from the same key in block {0}")]
    SignedRecently(i64),
}

/// All that is outside of the machine.
struct Outside<B> {
    parts: Parts<B>,
    timer: TimeoutTicker,
    /// Messages of this node that the machine did not get yet.
    queue: VecDeque<Input>,
    /// Whether steps are logged. The first one is not, as in Go.
    logs_steps: bool,
}

/// Runs the state machine. It is not used after it halted: all calls then return
/// the same error.
pub struct Runner<B> {
    machine: Machine,
    outside: Outside<B>,
    halted: Option<Halt>,
}

impl<B> fmt::Debug for Runner<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let rs = self.machine.round_state();
        let (height, round, step) = (rs.height, rs.round, rs.step.as_str());
        write!(f, "Runner at {height}/{round}/{step}")
    }
}

fn to_log(message: &Input) -> ConsensusMessage {
    match message.clone() {
        Input::Proposal(proposal) => ConsensusMessage::Proposal(proposal),
        Input::Part {
            height,
            round,
            part,
        } => ConsensusMessage::BlockPart {
            height,
            round,
            part,
        },
        Input::Vote(vote) => ConsensusMessage::Vote(vote),
    }
}

fn from_log(message: ConsensusMessage) -> Option<Input> {
    Some(match message {
        ConsensusMessage::Proposal(proposal) => Input::Proposal(proposal),
        ConsensusMessage::BlockPart {
            height,
            round,
            part,
        } => Input::Part {
            height,
            round,
            part,
        },
        ConsensusMessage::Vote(vote) => Input::Vote(vote),
        _ => return None,
    })
}

/// The step in the entry that marks a restart. A replay skips such entries, also
/// that of CometBFT.
pub(crate) const RESTART: &str = "Restart";

/// Why the log could not be replayed.
enum Replay {
    Halt(Halt),
    Corrupt(WalError),
    /// It does not have the end of this height, the last one.
    NoEnd(i64),
    /// The node starts without the log, as Go's does. The signer still knows what
    /// was signed.
    Useless(String),
}

impl From<Halt> for Replay {
    fn from(halt: Halt) -> Self {
        Self::Halt(halt)
    }
}

impl<B: Blocks> Runner<B> {
    /// Starts after `chain`, the state after the last saved block, and gets back
    /// to where the node was from the log.
    ///
    /// If the node crashed after it saved a block, that has to be applied before
    /// this.
    pub fn start(config: Config, chain: Chain, parts: Parts<B>) -> Result<Self, StartError> {
        let mut outside = Outside {
            parts,
            timer: TimeoutTicker::default(),
            queue: VecDeque::new(),
            logs_steps: false,
        };
        let seen_commit = match chain.last_block_height {
            0 => None,
            height => outside.parts.blocks.seen_commit(height),
        };
        let machine = Machine::new(config.timeouts, chain, seen_commit.as_ref(), &mut outside)?;
        outside.logs_steps = true;
        let mut runner = Self {
            machine,
            outside,
            halted: None,
        };
        runner.recover()?;
        runner.check_double_signing(config.double_sign_check_height)?;
        runner.machine.schedule_first_round(&mut runner.outside);
        Ok(runner)
    }

    fn recover(&mut self) -> Result<(), StartError> {
        for repaired in [false, true] {
            match self.replay() {
                Ok(()) => break,
                Err(Replay::Halt(halt)) => return Err(halt.into()),
                Err(Replay::Useless(error)) => {
                    tracing::error!(error, "starting without the write-ahead log");
                    break;
                }
                Err(Replay::NoEnd(height)) => {
                    // The node crashed after it saved the block and before it logged
                    // that, or it did not make this height itself. Go goes on without
                    // the end, so that it cannot replay the next height either, and
                    // does not notice if the log is corrupt.
                    tracing::warn!(
                        height,
                        "the write-ahead log lacks the end of the last height"
                    );
                    self.outside.parts.log.repair().map_err(StartError::Log)?;
                    let end = self.outside.log_end_of_height(height);
                    end.map_err(|e| StartError::Log(WalError::Io(e)))?;
                    break;
                }
                Err(Replay::Corrupt(error)) if repaired => return Err(StartError::Log(error)),
                Err(Replay::Corrupt(error)) => {
                    tracing::error!(%error, "repairing the write-ahead log");
                    // It keeps a copy, and what comes before the damage.
                    let log = &mut self.outside.parts.log;
                    log.repair().map_err(StartError::Log)?;
                }
            }
        }
        Ok(())
    }

    /// `catchupReplay`: gives the machine what it got since the last block.
    fn replay(&mut self) -> Result<(), Replay> {
        let RoundState { height, round, .. } = *self.machine.round_state();
        // If a crash left up to 3 bytes of an entry, they look like the end of the
        // log. What is logged after them would be lost at the next crash, even if it
        // was synced. After this entry they are corruption, which is repaired. Go only
        // notices them if it logs something while it replays.
        self.outside.log(WalMessage::RoundState {
            height,
            round,
            step: RESTART.to_owned(),
        });
        let log = &mut self.outside.parts.log;
        let useless = |error: WalError| Replay::Useless(error.to_string());
        match log.search_for_end_height(height) {
            Ok(None) => {}
            // What is after the end is corrupt, but it is there.
            Ok(Some(_)) | Err(WalError::Corruption(_)) => {
                let error = format!("wal should not contain #ENDHEIGHT {height}");
                return Err(Replay::Useless(error));
            }
            Err(error) => return Err(useless(error)),
        }
        let initial = self.machine.chain().initial_height;
        let last = if height == initial { 0 } else { height - 1 };
        // Go also gives the machine what comes before a corrupt entry, and then
        // all of it again after the repair.
        let messages = match log.search_for_end_height(last) {
            Ok(Some(messages)) => messages,
            Ok(None) => return Err(Replay::NoEnd(last)),
            Err(error @ WalError::Corruption(_)) => return Err(Replay::Corrupt(error)),
            Err(error) => return Err(useless(error)),
        };
        for TimedWalMessage { msg, .. } in messages {
            match msg {
                WalMessage::EndHeight(_) | WalMessage::RoundState { .. } => {}
                WalMessage::MsgInfo { msg, peer_id } => {
                    if let Some(message) = from_log(msg) {
                        self.machine.handle(message, &peer_id, &mut self.outside)?;
                    }
                }
                WalMessage::Timeout(timeout) => {
                    self.machine.handle_timeout(&timeout, &mut self.outside)?;
                }
                WalMessage::LockInfo(_) => {
                    return Err(Replay::Useless("an entry of Celestia's CometBFT".into()));
                }
            }
        }
        Ok(())
    }

    /// `checkDoubleSigningRisk`.
    fn check_double_signing(&mut self, blocks: i64) -> Result<(), StartError> {
        let height = self.machine.round_state().height;
        let Ok(Some(key)) = self.outside.key() else {
            return Ok(());
        };
        let address = key.address();
        for height in (height.saturating_sub(blocks).max(1)..height).rev() {
            let Some(commit) = self.outside.parts.blocks.seen_commit(height) else {
                continue;
            };
            if commit.signatures.iter().any(|sig| {
                sig.block_id_flag == BLOCK_ID_FLAG_COMMIT && sig.validator_address == address
            }) {
                return Err(StartError::SignedRecently(height));
            }
        }
        Ok(())
    }

    /// The state machine.
    #[must_use]
    pub fn machine(&self) -> &Machine {
        &self.machine
    }

    /// What has the blocks.
    pub fn blocks(&mut self) -> &mut B {
        &mut self.outside.parts.blocks
    }

    /// Records that a peer has more than 2/3 of the votes for a block.
    pub fn set_peer_majority(
        &mut self,
        round: i32,
        vote_type: i32,
        peer: &str,
        block: ctypes::BlockId,
    ) -> Result<(), String> {
        self.machine
            .set_peer_majority(round, vote_type, peer, block)
    }

    /// Runs something unless the node halted, or remembers that it did.
    fn run<T>(
        &mut self,
        f: impl FnOnce(&mut Machine, &mut Outside<B>) -> Result<T, Halt>,
    ) -> Result<T, Halt> {
        if let Some(halt) = &self.halted {
            return Err(halt.clone());
        }
        let result = f(&mut self.machine, &mut self.outside);
        if let Err(halt) = &result {
            tracing::error!(%halt, "CONSENSUS FAILURE!!!");
            self.halted = Some(halt.clone());
        }
        result
    }

    /// Handles a message of a peer. Its syntax was checked (`ValidateBasic`).
    pub fn receive(&mut self, message: Input, peer: &str) -> Result<Handled, Halt> {
        self.run(|machine, outside| {
            // It can come again from a peer, so that Go goes on if this fails.
            // What this node signs because of it is synced.
            outside.log(WalMessage::MsgInfo {
                msg: to_log(&message),
                peer_id: peer.to_owned(),
            });
            machine.handle(message, peer, outside)
        })
    }

    /// The mempool has the first transactions of this height.
    pub fn txs_available(&mut self) -> Result<(), Halt> {
        self.run(|machine, outside| machine.handle_txs_available(outside))
    }

    /// Handles the next message of this node, or else a timeout that ended.
    /// Returns whether there was one: call this again until there is none, but
    /// between messages of peers.
    pub fn advance(&mut self) -> Result<bool, Halt> {
        self.run(|machine, outside| {
            if let Some(message) = outside.queue.pop_front() {
                // Peers get it from the machine, so not before it is on disk.
                let entry = outside.entry(WalMessage::MsgInfo {
                    msg: to_log(&message),
                    peer_id: String::new(),
                });
                outside.parts.log.write_sync(&entry).map_err(|e| {
                    Halt(format!(
                        "failed to write a message of this node to consensus WAL due to {e}; check your file system and restart the node"
                    ))
                })?;
                machine.handle(message, "", outside)?;
                return Ok(true);
            }
            let now = outside.now();
            let Some(timeout) = outside.timer.poll(now) else {
                return Ok(false);
            };
            outside.log(WalMessage::Timeout(timeout));
            machine.handle_timeout(&timeout, outside)?;
            Ok(true)
        })
    }

    /// Messages of this node that are not handled yet.
    #[cfg(test)]
    pub(crate) fn queue(&self) -> Vec<Input> {
        self.outside.queue.iter().cloned().collect()
    }

    /// When a timeout ends, if there is one. Then call [`Self::advance`].
    #[must_use]
    pub fn deadline(&self) -> Option<Time> {
        self.outside.timer.deadline()
    }
}

impl<B> Outside<B> {
    fn entry(&mut self, msg: WalMessage) -> TimedWalMessage {
        TimedWalMessage {
            time: (self.parts.clock)(),
            msg,
        }
    }

    /// Logs something that is not lost for good if this fails.
    fn log(&mut self, msg: WalMessage) {
        let entry = self.entry(msg);
        if let Err(error) = self.parts.log.write(&entry) {
            tracing::error!(%error, "failed writing to WAL");
        }
    }
}

impl<B: Blocks> Blocks for Outside<B> {
    fn create_block(
        &mut self,
        chain: &Chain,
        height: i64,
        last_commit: Commit,
        proposer: &[u8],
    ) -> Result<(Proposed, PartSet), Halt> {
        let blocks = &mut self.parts.blocks;
        blocks.create_block(chain, height, last_commit, proposer)
    }

    fn validate_block(&mut self, chain: &Chain, block: &Proposed) -> Result<(), String> {
        self.parts.blocks.validate_block(chain, block)
    }

    fn accepts(&mut self, chain: &Chain, block: &Proposed) -> Result<bool, Halt> {
        self.parts.blocks.accepts(chain, block)
    }

    fn needs_proof_block(&mut self, height: i64) -> bool {
        self.parts.blocks.needs_proof_block(height)
    }

    fn save_block(
        &mut self,
        block: &Proposed,
        parts: &PartSet,
        seen_commit: Commit,
    ) -> Result<(), Halt> {
        self.parts.blocks.save_block(block, parts, seen_commit)
    }

    fn seen_commit(&mut self, height: i64) -> Option<Commit> {
        self.parts.blocks.seen_commit(height)
    }

    fn apply_block(
        &mut self,
        chain: &Chain,
        block: &Arc<Proposed>,
        parts: &PartSet,
    ) -> Result<Chain, Halt> {
        self.parts.blocks.apply_block(chain, block, parts)
    }

    fn report_conflict(&mut self, first: Vote, second: Vote) {
        self.parts.blocks.report_conflict(first, second);
    }
}

impl<B: Blocks> Host for Outside<B> {
    fn now(&mut self) -> Time {
        (self.parts.clock)()
    }

    fn event(&mut self, state: &RoundState, event: Event) {
        if event == Event::NewRoundStep && self.logs_steps {
            self.log(WalMessage::RoundState {
                height: state.height,
                round: state.round,
                step: state.step.as_str().to_owned(),
            });
        }
        (self.parts.events)(state, &event);
    }

    fn schedule(&mut self, timeout: TimeoutInfo) {
        let now = self.now();
        self.timer.schedule(timeout, now);
    }

    fn send(&mut self, message: Input) {
        self.queue.push_back(message);
    }

    fn sync_log(&mut self) -> Result<(), String> {
        self.parts.log.flush_and_sync().map_err(|error| {
            tracing::error!(%error, "failed flushing WAL to disk");
            error.to_string()
        })
    }

    fn log_end_of_height(&mut self, height: i64) -> Result<(), String> {
        let entry = self.entry(WalMessage::EndHeight(height));
        let result = self.parts.log.write_sync(&entry);
        result.map_err(|error| error.to_string())
    }

    fn key(&mut self) -> Result<Option<PubKey>, String> {
        let Some(signer) = &self.parts.signer else {
            return Ok(None);
        };
        signer.pub_key().map(Some).map_err(|e| e.to_string())
    }

    /// `types.SignAndCheckVote`.
    fn sign_vote(&mut self, chain_id: &str, vote: &mut Vote) -> Result<(), String> {
        let signer = self.parts.signer.as_mut().ok_or("no signer")?;
        let mut signed = vote.to_proto();
        // The signer also signs an extension, which is not used.
        signer.sign_vote(chain_id, &mut signed).map_err(|error| {
            tracing::error!(%error, %vote, "failed signing vote");
            error.to_string()
        })?;
        vote.timestamp = Time::from_proto(signed.timestamp.as_ref()).map_err(|e| e.to_string())?;
        vote.signature = signed.signature;
        Ok(())
    }

    /// Go does not take over the time. If it signs a proposal again, which then
    /// has the time of the first signature, that is not valid.
    fn sign_proposal(&mut self, chain_id: &str, proposal: &mut Proposal) -> Result<(), String> {
        let signer = self.parts.signer.as_mut().ok_or("no signer")?;
        let mut signed = proposal.to_proto();
        signer
            .sign_proposal(chain_id, &mut signed)
            .map_err(|error| {
                tracing::error!(%error, %proposal, "failed signing proposal");
                error.to_string()
            })?;
        proposal.timestamp =
            Time::from_proto(signed.timestamp.as_ref()).map_err(|e| e.to_string())?;
        proposal.signature = signed.signature;
        Ok(())
    }
}
