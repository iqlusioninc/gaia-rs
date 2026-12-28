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
use cosmos_sdk_version::SdkVersion;
use multistore::{PruningOptions, Store, StoreOptions};

#[cfg(feature = "sync")]
pub use make::{Source, prune_snapshots};
#[cfg(feature = "sync")]
pub use sync::{Added, Description, Incoming, Refusal, snapshot_chunk, snapshots};

/// Go module release shared by Hub state import and transaction execution.
pub const SDK_VERSION: SdkVersion = SdkVersion::UpstreamV0_53_9;

/// Restores the snapshot in `snapshot` into the new directory `state`.
///
/// `snapshot` holds the unpacked archive of `gaiad snapshots dump`: the
/// chunks `0`, `1`, ... and their descriptor. It is not trusted: `state` is
/// created only if the snapshot has exactly `stores`, its app hash is
/// `app_hash` (from a verified header `height + 1`), and it has all the code
/// the state refers to.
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
