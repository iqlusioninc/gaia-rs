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
use std::fs;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use kvdb::{DbOptions, KvBackend};
use multistore::{CommitId, PruningOptions, Store, StoreKind, StoreOptions};
use sha2::{Digest as _, Sha256};
use snapshots::proto::snapshot_item::Item;

#[cfg(feature = "sync")]
pub use make::{Source, prune_snapshots};
pub use snapshots::DUMP_DESCRIPTOR_FILE as DESCRIPTOR_FILE;
#[cfg(feature = "sync")]
pub use sync::{Added, Description, Incoming, Refusal, snapshot_chunk, snapshots};

/// Maximum bytes emitted by the SDK dump's zlib stream.
const DECODED_BYTES_MAX: u64 = 256 << 30;

/// Snapshot extensions that carry code, by the name of their module's store.
const CODE_EXTENSIONS: [&str; 2] = ["08-wasm", "wasm"];
/// The only format of both (gzipped code, one contract per payload).
const CODE_FORMAT: u32 = 1;
/// Largest accepted code, uncompressed.
const CODE_BYTES_MAX: usize = 64 << 20;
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
    ensure!(!state.try_exists()?, "{} already exists", state.display());
    ensure!(height > 0, "invalid snapshot height");
    ensure!(app_hash.len() == 32, "invalid app hash");
    let parent = state.parent().context("state directory needs a parent")?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let mut temp = tempfile::Builder::new();
    temp.prefix(".gaia-restore-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        temp.permissions(fs::Permissions::from_mode(0o700));
    }
    let staging = temp.tempdir_in(parent)?;
    let result = restore_into(snapshot, height, app_hash, stores, staging.path(), options)?;
    // State sync uses the same restore path as the CLI. Check the
    // persisted roots before either can install the database.
    {
        let reopened = open_with_options(staging.path(), stores, options)?;
        ensure!(
            reopened.last_commit_id()? == result.commit,
            "restored commit changed on reopen"
        );
        ensure!(
            reopened.working_hash()? == result.commit.hash,
            "restored store roots disagree with commit"
        );
    }
    publish(staging.path(), state)?;
    drop(staging.keep());
    Ok(result)
}

// Preserve an output directory created while the import was running, even
// if it is still empty when we go to publish the verified state.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn publish(from: &Path, to: &Path) -> Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)
        .with_context(|| format!("publish state in {}", to.display()))?;
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn publish(from: &Path, to: &Path) -> Result<()> {
    ensure!(
        !to.try_exists()?,
        "{} appeared during restore",
        to.display()
    );
    fs::rename(from, to)?;
    Ok(())
}

fn restore_into(
    snapshot: &Path,
    height: i64,
    app_hash: &[u8],
    stores: &[&str],
    dir: &Path,
    options: StoreOptions,
) -> Result<Restored> {
    let mut items =
        snapshots::SnapshotItems::open_dump(snapshot, u64::try_from(height)?, DECODED_BYTES_MAX)?;
    let mut store = mount(dir, stores, options)?;
    let mut restorer = store.restore(height)?;
    let mut nodes: BTreeMap<String, u64> = BTreeMap::new();
    let mut codes: BTreeMap<String, BTreeSet<[u8; 32]>> = BTreeMap::new();
    // The store or extension that the next items belong to.
    let mut current: Option<String> = None;

    while let Some(item) = items.next_item()? {
        match item {
            Item::Store(s) => {
                ensure!(codes.is_empty(), "store {} after an extension", s.name);
                restorer.start_store(&s.name)?;
                nodes.insert(s.name.clone(), 0);
                current = Some(s.name);
            }
            Item::Iavl(node) => {
                ensure!(codes.is_empty(), "store node in an extension");
                restorer.add_node(iavl::ExportNode {
                    key: node.key,
                    value: node.value,
                    version: node.version,
                    height: i8::try_from(node.height).context("node height")?,
                })?;
                let count = current.as_ref().and_then(|name| nodes.get_mut(name));
                *count.context("node before a store")? += 1;
            }
            Item::Extension(e) => {
                ensure!(
                    CODE_EXTENSIONS.contains(&e.name.as_str()) && e.format == CODE_FORMAT,
                    "unknown extension {} format {}",
                    e.name,
                    e.format
                );
                ensure!(
                    stores.contains(&e.name.as_str()),
                    "extension without store {}",
                    e.name
                );
                ensure!(!codes.contains_key(&e.name), "extension {} twice", e.name);
                fs::create_dir(dir.join(&e.name))?;
                codes.insert(e.name.clone(), BTreeSet::new());
                current = Some(e.name);
            }
            Item::ExtensionPayload(p) => {
                let name = current.as_ref().context("payload before an extension")?;
                let codes = codes.get_mut(name).context("payload in a store")?;
                let code = snapshots::decode_gzip_extension(&p.payload, CODE_BYTES_MAX)?;
                let hash: [u8; 32] = Sha256::digest(&code).into();
                ensure!(codes.insert(hash), "duplicate {name} code");
                fs::write(dir.join(name).join(hex::encode(hash)), &code)?;
            }
        }
    }
    let commit = restorer.finish()?;
    ensure!(
        commit.hash == app_hash,
        "the snapshot's app hash is {}, not {}",
        hex::encode_upper(commit.hash),
        hex::encode_upper(app_hash)
    );
    for name in CODE_EXTENSIONS {
        if store.has_store(name) {
            let found = codes.entry(name.to_owned()).or_default();
            ensure!(
                *found == code_hashes(&store, name)?,
                "the snapshot's {name} code is not the code its state refers to"
            );
        }
    }
    // The caller renames the directory: close the database first.
    drop(store);
    Ok(Restored {
        commit,
        nodes,
        codes,
    })
}

/// Read one contract or light client from the local state. Authenticate
/// the file again when it is opened, even after a successful restore.
pub fn read_code(state: &Path, name: &str, hash: &[u8; 32]) -> Result<Vec<u8>> {
    read_code_with_limit(state, name, hash, CODE_BYTES_MAX)
}

/// Read and authenticate one code file, applying the smaller of the caller's
/// VM limit and the snapshot code limit before allocating its contents.
pub fn read_code_with_limit(
    state: &Path,
    name: &str,
    hash: &[u8; 32],
    limit: usize,
) -> Result<Vec<u8>> {
    ensure!(CODE_EXTENSIONS.contains(&name), "unknown code extension");
    let path = state.join(name).join(hex::encode(hash));
    let code = snapshots::read_snapshot_file(&path, limit.min(CODE_BYTES_MAX))?;
    ensure!(
        <[u8; 32]>::from(Sha256::digest(&code)) == *hash,
        "{name} code checksum mismatch"
    );
    Ok(code)
}

/// The hashes of the code that the state of `name` refers to.
fn code_hashes(store: &Store, name: &str) -> Result<BTreeSet<[u8; 32]>> {
    /// wasmd's `CodeInfo`, without the fields that are not needed.
    #[derive(Clone, PartialEq, prost::Message)]
    struct CodeInfo {
        #[prost(bytes = "vec", tag = "1")]
        code_hash: Vec<u8>,
    }
    // wasmd: 0x01 | code ID -> CodeInfo. 08-wasm: 0x00 | hash -> nothing.
    let prefix = if name == "wasm" { 1u8 } else { 0 };
    let tree = store.get_store(name)?.tree();
    tree.iter(Some(&[prefix]), Some(&[prefix + 1]))
        .map(|entry| {
            let entry = entry?;
            let hash = if name == "wasm" {
                <CodeInfo as prost::Message>::decode(entry.value.as_slice())?.code_hash
            } else {
                entry.key[1..].to_vec()
            };
            <[u8; 32]>::try_from(hash).map_err(|_| anyhow!("{name}: malformed code hash"))
        })
        .collect()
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

#[cfg(all(
    test,
    any(target_os = "linux", target_os = "android", target_vendor = "apple")
))]
mod publish_tests {
    use super::*;

    #[test]
    fn preserves_a_new_empty_destination() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let source = tmp.path().join("staging");
        let destination = tmp.path().join("state");
        fs::create_dir(&source)?;
        fs::write(source.join("marker"), [])?;
        fs::create_dir(&destination)?;
        assert!(publish(&source, &destination).is_err());
        assert!(source.join("marker").is_file());
        assert!(fs::read_dir(destination)?.next().is_none());
        Ok(())
    }
}
