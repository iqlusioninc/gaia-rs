//! Connects a node to CometBFT v0.38 nodes over their P2P network.
//!
//! The encrypted connections and the pool that decides whom to ask for which
//! block are those of celestia-rs. Their protocol is that of the Hub's nodes. What
//! differs is not used: Celestia's own channels, and how it decodes blocks.
//!
//! [`BlockSync`] gets blocks from other nodes and gives them those that it has. Then
//! [`Consensus`] follows the validators as they agree on new ones, or is one of them.
//! Transactions for the blocks wait in the [`Mempool`], and evidence against validators in a pool. [`Node`]
//! does all this. It finds other nodes with [`Discovery`].

// The toy chain of the tests is also in an example.
#[cfg(test)]
extern crate self as gaia_network;

mod blocksync;
mod gossip;
mod mempool;
mod network;
mod node;
mod rounds;

pub use blocksync::{BlockSync, Status};
pub use mempool::{Mempool, MempoolLimits, NotTaken};
pub use network::{Config, Discovery, Network, StartError};
pub use node::{Node, Role, View};
pub use p2p::{NodeKey, Reactor};
pub use rounds::{Consensus, Listener};

#[cfg(test)]
mod mempool_tests;

#[cfg(test)]
mod rounds_tests;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod toy;
