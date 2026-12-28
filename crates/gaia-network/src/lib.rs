//! Connects a node to CometBFT v0.38 nodes over their P2P network.
//!
//! The encrypted connections and the pool that decides whom to ask for which
//! block are those of celestia-rs. Their protocol is that of the Hub's nodes. What
//! differs is not used: Celestia's own channels, and how it decodes blocks.
//!
//! [`BlockSync`] gets blocks from other nodes and gives them those that it has.
//! There is no discovery of other nodes yet, so all have to be configured.

mod blocksync;
mod network;

pub use blocksync::{BlockSync, Status};
pub use network::{Config, Network, StartError};
pub use p2p::{NodeKey, Reactor};

#[cfg(test)]
mod tests;
