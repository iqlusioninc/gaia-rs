//! What a node does with blocks, as CometBFT v0.38.27 does it (`state/`, `store/`
//! and the handshake of `consensus/replay.go`).
//!
//! An [`Executor`] makes blocks to propose, checks those of others, stores them
//! and has the [`Application`] execute them. It implements
//! [`Blocks`](gaia_consensus::Blocks), so that a
//! [`Runner`](gaia_consensus::Runner) can agree on them with other validators.
//! [`Gaia`] is the Cosmos Hub's application.
//!
//! The stores and the evidence pool are those of celestia-rs. The rules here
//! are not: Celestia's CometBFT fork takes another median of the votes' times,
//! leaves less room for commits, and allows larger blocks.
//!
//! The mempool is one's own [`Transactions`], and there are no events for subscribers.

mod executor;
mod gaia;
mod rules;
mod stores;

pub use executor::{Application, CheckTx, Config, Executor, OpenError, Queries, Transactions};
pub use gaia::Gaia;
pub use nodestore::State;
pub use rules::{Invalid, after_snapshot, at_genesis, tx_limits, validate};
pub use stores::Stores;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod network_tests;
