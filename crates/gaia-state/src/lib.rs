//! Cosmos Hub application state.
//!
//! [`restore`] imports a cosmos-sdk state-sync snapshot and [`open`] opens
//! the result. A state directory holds:
//!
//! - IAVL stores in `application.rocksdb/` or, for offline use, `application.redb`
//! - `wasm/<sha256>`: the CosmWasm contracts' code;
//! - `08-wasm/<sha256>`: the IBC light clients' code;
//! - `snapshots/<height>/`: the snapshots that other nodes can get;
//! - `making/`: one that is not complete.

#[cfg(feature = "sync")]
mod make;
#[cfg(feature = "sync")]
mod sync;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail};
use cosmos_sdk_snapshots::{CODE_EXTENSIONS, DECODED_BYTES_MAX, Stage, code_range};
pub use cosmos_sdk_snapshots::{read_code, read_code_with_limit};
use cosmos_sdk_version::SdkVersion;
use kvdb::{DbOptions, KvBackend};
use multistore::{CommitId, PruningOptions, Store, StoreKind, StoreOptions};
use snapshots::proto::snapshot_item::Item;

#[cfg(feature = "sync")]
pub use make::{Source, prune_snapshots};
pub use snapshots::DUMP_DESCRIPTOR_FILE as DESCRIPTOR_FILE;
#[cfg(feature = "sync")]
pub use sync::{Added, Description, Incoming, Refusal, snapshot_chunk, snapshots};

/// Go module release shared by Hub state import and transaction execution.
pub const SDK_VERSION: SdkVersion = SdkVersion::UpstreamV0_53_9;

/// Name of the state database.
const DATABASE: &str = "application";

/// What [`restore`] imported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restored {
    /// Height and app hash of the state.
    pub commit: CommitId,
    /// IAVL nodes imported into each store.
    pub nodes: BTreeMap<String, u64>,
    /// Code hashes imported for each extension.
    pub codes: BTreeMap<String, BTreeSet<[u8; 32]>>,
}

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

/// Adapt the format-3 SDK dump reader and IAVL database to a chain's
/// SDK release. The caller supplies its own trusted root and store list.
pub fn restore_for_sdk(
    sdk: SdkVersion,
    snapshot: &Path,
    height: i64,
    app_hash: &[u8],
    stores: &[&str],
    state: &Path,
    options: StoreOptions,
) -> Result<Restored> {
    let mut stage = Stage::new(
        sdk,
        snapshots::CURRENT_FORMAT,
        height,
        app_hash,
        stores,
        state,
    )?;
    let commit = {
        let mut items = snapshots::SnapshotItems::open_dump(
            snapshot,
            u64::try_from(height)?,
            DECODED_BYTES_MAX,
        )?;
        let mut store = mount(stage.path(), stores, options)?;
        let mut restorer = store.restore(height)?;
        while let Some(item) = items.next_item()? {
            match item {
                Item::Store(s) => {
                    stage.start_store(&s.name)?;
                    restorer.start_store(&s.name)?;
                }
                Item::Iavl(node) => {
                    stage.count_node()?;
                    restorer.add_node(iavl::ExportNode {
                        key: node.key,
                        value: node.value,
                        version: node.version,
                        height: i8::try_from(node.height).context("node height")?,
                    })?;
                }
                Item::Extension(e) => stage.start_extension(&e.name, e.format)?,
                Item::ExtensionPayload(p) => stage.add_payload(&p.payload)?,
            }
        }
        restorer.finish()?
    };
    let mut verified = stage.finish(commit.version, &commit.hash)?;
    // Compare the code references and both roots on an independent reopen.
    // Close all database handles before the SDK publishes the directory.
    let (persisted, working) = {
        let reopened = open_with_options(verified.path(), stores, options)?;
        for name in CODE_EXTENSIONS {
            if reopened.has_store(name) {
                let (lower, upper) = code_range(name)?;
                let tree = reopened.get_store(name)?.tree();
                let entries = tree.iter(Some(&lower), Some(&upper)).map(|entry| {
                    let entry = entry?;
                    Ok((entry.key, entry.value))
                });
                verified.check_code(name, entries)?;
            }
        }
        (reopened.last_commit_id()?, reopened.working_hash()?)
    };
    let inventory = verified.publish(persisted.version, &persisted.hash, &working)?;
    Ok(Restored {
        commit,
        nodes: inventory.nodes,
        codes: inventory.codes,
    })
}

/// Opens the database of the state in `dir`, or creates it.
pub fn open_database(dir: &Path) -> Result<Arc<dyn KvBackend>> {
    kvdb::open_backend(dir, DATABASE, &DbOptions::default())
        .map_err(|e| anyhow!("open database in {}: {e}", dir.display()))
}

/// How the state is stored and pruned.
#[must_use]
pub fn store_options() -> StoreOptions {
    StoreOptions {
        pruning: PruningOptions::sdk_default(),
        ..StoreOptions::default()
    }
}

fn mount(dir: &Path, stores: &[&str], options: StoreOptions) -> Result<Store> {
    let mut store = Store::open(open_database(dir)?, options);
    for name in stores {
        store.mount_store(*name, StoreKind::Iavl)?;
    }
    Ok(store)
}

/// Opens the state that [`restore`] wrote, at its latest version.
pub fn open(state: &Path, stores: &[&str]) -> Result<Store> {
    open_with_options(state, stores, store_options())
}

fn open_with_options(state: &Path, stores: &[&str], options: StoreOptions) -> Result<Store> {
    if !state.is_dir() {
        bail!("no state in {}", state.display());
    }
    let mut store = mount(state, stores, options)?;
    store.load_latest_version()?;
    Ok(store)
}
