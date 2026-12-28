//! Verifies Cosmos Hub blocks and state proofs served by an untrusted RPC
//! server, starting from one trusted header hash.
//!
//! - [`chain`]: per-block verification ([`chain::Follower`]).
//! - [`state`]: ICS-23 store proofs and the app hash ([`state`]).
//! - [`source`]: where the JSON comes from (RPC, or a recording in tests).

pub mod chain;
pub use cosmos_sdk_comet::source;
pub mod state;

/// The Cosmos Hub's chain ID.
pub const CHAIN_ID: &str = "cosmoshub-4";
