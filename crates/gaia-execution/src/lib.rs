//! What a node does with blocks, as CometBFT v0.38.27 does it (`state/`, `store/`
//! and the handshake of `consensus/replay.go`).
//!
//! An [`Executor`] makes blocks to propose, checks those of others, stores them
//! and has the [`Application`] execute them. It implements
//! [`Blocks`](gaia_consensus::Blocks), so that a
//! [`Runner`](gaia_consensus::Runner) can agree on them with other validators.
//! The default `gaia` feature provides the Cosmos Hub application. Other
//! CometBFT v0.38 chains can supply their own `Application` without linking
//! the Hub keepers or its version of the Wasm runtime.
//!
//! The stores and the evidence pool are those of celestia-rs. The rules here
//! are not: Celestia's CometBFT fork takes another median of the votes' times,
//! leaves less room for commits, and allows larger blocks.
//!
//! The mempool is one's own [`Transactions`], and there are no events for subscribers.

mod executor;
#[cfg(feature = "gaia")]
mod gaia;
mod rules;
mod stores;

pub use executor::{
    Application, BlockContext, CheckTx, Config, Executor, OpenError, Queries, Transactions,
};
#[cfg(feature = "gaia")]
pub use gaia::Gaia;
pub use nodestore::State;
pub use rules::{Invalid, after_snapshot, at_genesis, tx_limits, validate};
pub use stores::Stores;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod network_tests;
