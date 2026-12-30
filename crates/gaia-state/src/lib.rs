//! Cosmos Hub application state.
//!
//! [`restore`] imports a cosmos-sdk state-sync snapshot and [`open`] opens
//! the result. A state directory holds:
//!
//! - IAVL stores in `application.rocksdb/` or, for offline use, `application.redb`
//! - `wasm/<sha256>`: the CosmWasm contracts' code;
//! - `08-wasm/<sha256>`: the IBC light clients' code;
//! - `snapshots/<height>/`: the snapshots that other nodes can get;
//! - `snapshots/.sdk-dump-*/`: private staging directories ignored by readers.

#[cfg(feature = "sync")]
mod make;
#[cfg(feature = "sync")]
mod sync;

use std::path::Path;

use anyhow::Result;
pub use cosmos_sdk_restore::{
    DESCRIPTOR_FILE, Restored, open_database, read_code, read_code_with_limit, restore_for_sdk,
};
#[cfg(feature = "sync")]
use cosmos_sdk_snapshots::CODE_EXTENSIONS;
use cosmos_sdk_version::{
    EvidenceVersion, IbcVersion, ModuleVersions, PacketForwardVersion, SdkVersion,
    TokenFactoryVersion, WasmdVersion,
};
use multistore::{PruningOptions, Store, StoreOptions};

#[cfg(feature = "sync")]
pub use make::{Source, prune_snapshots};
#[cfg(feature = "sync")]
pub use sync::{Added, Description, Incoming, Refusal, snapshot_chunk, snapshots};

/// Effective Go modules selected by Gaia v29.
pub const MODULES: ModuleVersions = ModuleVersions {
    sdk: SdkVersion::UpstreamV0_53_9,
    ibc: IbcVersion::UpstreamV10_7_0,
    packet_forward: Some(PacketForwardVersion::UpstreamV10_6_0),
    evidence: EvidenceVersion::UpstreamV0_2_0,
    wasmd: Some(WasmdVersion::V0_60_11),
    token_factory: Some(TokenFactoryVersion::CosmosV0_53_5),
};

/// Independent token factory dependency selected by Gaia v29.
pub const TOKEN_FACTORY_VERSION: TokenFactoryVersion = MODULES
    .token_factory
    .expect("Gaia v29 requires a token factory");

/// SDK release shared by Hub state import and transaction execution.
pub const SDK_VERSION: SdkVersion = MODULES.sdk;

/// Restores the snapshot in `snapshot` into the new directory `state`.
///
/// Supply the original gzip-compressed tar file produced by gaiad or
/// its unpacked directory. Both are untrusted. Publication requires
/// the exact store list, the app hash from the verified next header
/// and all code referenced by those stores.
pub fn restore(
    snapshot: &Path,
    height: i64,
    app_hash: &[u8],
    stores: &[&str],
    state: &Path,
) -> Result<Restored> {
    restore_with_options(snapshot, height, app_hash, stores, state, store_options())
}

/// Restore a verified SDK dump with the caller's cache and pruning settings.
/// The same store options apply during import and the check after reopening.
/// Both the store list and expected root come from the importing chain.
pub fn restore_with_options(
    snapshot: &Path,
    height: i64,
    app_hash: &[u8],
    stores: &[&str],
    state: &Path,
    options: StoreOptions,
) -> Result<Restored> {
    restore_for_sdk(
        SDK_VERSION,
        snapshot,
        height,
        app_hash,
        stores,
        state,
        options,
    )
}

/// How the state is stored and pruned.
#[must_use]
pub fn store_options() -> StoreOptions {
    StoreOptions {
        pruning: PruningOptions::sdk_default(),
        ..StoreOptions::default()
    }
}

/// Opens the state that [`restore`] wrote, at its latest version.
pub fn open(state: &Path, stores: &[&str]) -> Result<Store> {
    cosmos_sdk_restore::open_with_options(state, stores, store_options())
}
