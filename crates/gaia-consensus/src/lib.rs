//! The round state machine of CometBFT v0.38.27, in which the validators of the
//! Cosmos Hub agree on blocks: `consensus/state.go`, without its goroutines,
//! timers and files.
//!
//! [`Machine`] takes one input after the other (messages, and timeouts that
//! ended). It has no clock and does no I/O. What it needs from outside, a
//! [`Host`] does, in the order in which Go does it. The same inputs and answers
//! therefore always lead to the same state, and the tests compare each state
//! with what CometBFT got from the same inputs.
//!
//! Vote sets, blocks and validator sets are those of celestia-rs. Celestia's
//! CometBFT fork has not changed them, except for the data of blocks: see
//! [`Proposed::decode`].
//!
//! [`Runner`] runs the machine with a write-ahead log and a signer, and restores
//! it from them after a crash. `gaia-execution` has the blocks, and `gaia-network`
//! exchanges the messages with other nodes.

mod block;
mod host;
mod machine;
mod runner;
mod time;

pub use block::{Proposed, data_hash};
pub use consensus::height_vote_set::HeightVoteSet;
pub use consensus::{RoundStep, TimeoutInfo, VoteSet};
pub use host::{Blocks, Chain, Event, Host, Input};
pub use machine::{Halt, Handled, Machine, Refusal, RoundState, Timeouts};
pub use runner::{Config, OnEvent, Parts, Runner, StartError};

#[cfg(test)]
mod tests;

#[cfg(test)]
mod crash_tests;
