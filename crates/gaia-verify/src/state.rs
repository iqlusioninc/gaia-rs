//! State proofs against an app hash.
//!
//! The app hash in header `h + 1` commits to the state after block `h`. It is
//! the Merkle root of the root hashes of every IAVL store.

pub use cosmos_sdk_query::{absence_proof, get, store_roots};

/// The IAVL stores of Gaia v29 (`app/keepers/keys.go`), sorted.
pub const STORES_V29: [&str; 25] = [
    "08-wasm",
    "acc",
    "authz",
    "bank",
    "consensus",
    "distribution",
    "evidence",
    "feegrant",
    "feemarket",
    "gov",
    "ibc",
    "icacontroller",
    "icahost",
    "liquid",
    "mint",
    "packetfowardmiddleware",
    "params",
    "provider",
    "ratelimit",
    "slashing",
    "staking",
    "tokenfactory",
    "transfer",
    "upgrade",
    "wasm",
];
