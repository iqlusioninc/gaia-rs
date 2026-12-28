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
//! There is no networking, write-ahead log or block execution here yet, so this
//! is not a node.

mod block;
mod host;
mod machine;
mod time;

pub use block::Proposed;
pub use consensus::height_vote_set::HeightVoteSet;
pub use consensus::{RoundStep, TimeoutInfo, VoteSet};
pub use host::{Chain, Event, Host, Input};
pub use machine::{Halt, Handled, Machine, Refusal, RoundState, Timeouts};

#[cfg(test)]
mod tests;
