//! Restores small snapshots, whole and damaged.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests fail by panicking"
)]

use std::fs;
use std::io::Write as _;
use std::path::Path;
#[cfg(feature = "sync")]
use std::sync::atomic::AtomicBool;

use cosmos_sdk_snapshots::wire::proto::snapshot_item::Item;
use cosmos_sdk_snapshots::wire::proto::{
    Metadata, Snapshot, SnapshotExtensionMeta, SnapshotExtensionPayload, SnapshotItem,
};
use flate2::Compression;
use flate2::write::{GzEncoder, ZlibEncoder};
#[cfg(feature = "sync")]
use gaia_state::{
    Added, Incoming, Refusal, Source, open_database, prune_snapshots, snapshot_chunk,
    snapshots as list,
};
use gaia_state::{DESCRIPTOR_FILE, open, restore};
use multistore::{Store, StoreKind};
use prost::Message as _;
use sha2::{Digest as _, Sha256};

const STORES: [&str; 4] = ["08-wasm", "bank", "params", "wasm"];
const CONTRACT: &[u8] = b"contract";
const CLIENT: &[u8] = b"light client";

fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Three versions of state; `params` stays empty.
fn source() -> Store {
    let mut store = Store::new();
    for name in STORES {
        store.mount_store(name, StoreKind::Iavl).unwrap();
    }
    for version in 0..3u32 {
        let bank = store.get_store_mut("bank").unwrap().tree_mut();
        for i in 0..200u32 {
            let key = (i * (version + 1)).to_be_bytes().to_vec();
            bank.set(key, version.to_string().into_bytes()).unwrap();
        }
        store.commit().unwrap();
    }
    let hash = sha256(CLIENT);
    let clients = store.get_store_mut("08-wasm").unwrap().tree_mut();
    clients.set([&[0], &hash[..]].concat(), vec![]).unwrap();
    // CodeInfo { code_hash }: field 1, 32 bytes.
    let info = [&[0x0a, 32], &sha256(CONTRACT)[..]].concat();
    let contracts = store.get_store_mut("wasm").unwrap().tree_mut();
    for id in [1u64, 2] {
        let key = [&[1], &id.to_be_bytes()[..]].concat();
        contracts.set(key, info.clone()).unwrap();
    }
    store.commit().unwrap();
    store
}

fn code_items(name: &str, code: &[u8]) -> [Item; 2] {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    gzip.write_all(code).unwrap();
    [
        Item::Extension(SnapshotExtensionMeta {
            name: name.into(),
            format: 1,
        }),
        Item::ExtensionPayload(SnapshotExtensionPayload {
            payload: gzip.finish().unwrap(),
        }),
    ]
}

/// Writes a snapshot of `store` the way Go does.
fn dump(store: &Store, extensions: &[Item], dir: &Path) {
    let height = u64::try_from(store.version()).unwrap();
    let mut items = Vec::new();
    cosmos_sdk_restore::export::write_items(store, height, &mut items).unwrap();
    for item in extensions {
        let item = SnapshotItem {
            item: Some(item.clone()),
        };
        items.extend(item.encode_length_delimited_to_vec());
    }
    let mut zlib = ZlibEncoder::new(Vec::new(), Compression::new(7));
    zlib.write_all(&items).unwrap();
    let mut stream = zlib.finish().unwrap();
    // Go closes its writer twice, which repeats the checksum.
    stream.extend_from_within(stream.len() - 4..);

    fs::create_dir(dir).unwrap();
    let mut chunk_hashes = Vec::new();
    for (i, chunk) in stream.chunks(1000).enumerate() {
        fs::write(dir.join(i.to_string()), chunk).unwrap();
        chunk_hashes.push(sha256(chunk).to_vec());
    }
    assert!(chunk_hashes.len() > 1);
    let descriptor = Snapshot {
        height,
        format: 3,
        chunks: u32::try_from(chunk_hashes.len()).unwrap(),
        hash: sha256(&stream).to_vec(),
        metadata: Some(Metadata { chunk_hashes }),
    };
    fs::write(dir.join(DESCRIPTOR_FILE), descriptor.encode_to_vec()).unwrap();
}

fn all_code() -> Vec<Item> {
    [code_items("08-wasm", CLIENT), code_items("wasm", CONTRACT)].concat()
}

#[test]
fn restores_and_continues_the_chain() {
    let tmp = tempfile::tempdir().unwrap();
    let (dir, state) = (tmp.path().join("snapshot"), tmp.path().join("state"));
    let mut source = source();
    dump(&source, &all_code(), &dir);
    let app_hash = source.last_commit_id().unwrap().hash;

    let restored = restore(&dir, 4, &app_hash, &STORES, &state).unwrap();
    assert_eq!(restored.commit, source.last_commit_id().unwrap());
    assert_eq!(restored.nodes["params"], 0);
    assert!(restored.nodes["bank"] > 400);
    let code = gaia_state::read_code(&state, "wasm", &sha256(CONTRACT));
    assert_eq!(code.unwrap(), CONTRACT);
    let code = gaia_state::read_code(&state, "08-wasm", &sha256(CLIENT));
    assert_eq!(code.unwrap(), CLIENT);

    // The next commit has the same hash as on the node that never restored.
    let mut copy = open(&state, &STORES).unwrap();
    assert_eq!(copy.last_commit_id().unwrap(), restored.commit);
    for store in [&mut source, &mut copy] {
        let bank = store.get_store_mut("bank").unwrap().tree_mut();
        bank.set(b"new".to_vec(), b"1".to_vec()).unwrap();
        bank.remove(&3u32.to_be_bytes()).unwrap().unwrap();
        store.commit().unwrap();
    }
    assert_eq!(
        source.last_commit_id().unwrap(),
        copy.last_commit_id().unwrap()
    );
}

#[test]
fn offline_import_preserves_roots_with_a_different_cache_and_code_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let (dir, state) = (tmp.path().join("snapshot"), tmp.path().join("state"));
    let source = source();
    dump(&source, &all_code(), &dir);
    let commit = source.last_commit_id().unwrap();
    let options = multistore::StoreOptions {
        node_cache_size: 16,
        value_cache_size: 0,
        ..gaia_state::store_options()
    };
    let imported =
        gaia_state::restore_with_options(&dir, 4, &commit.hash, &STORES, &state, options).unwrap();
    assert_eq!(imported.commit, commit);
    let reopened = open(&state, &STORES).unwrap();
    assert_eq!(reopened.working_hash().unwrap(), commit.hash);
    let read = |limit| gaia_state::read_code_with_limit(&state, "wasm", &sha256(CONTRACT), limit);
    assert!(read(CONTRACT.len() - 1).is_err());
    assert_eq!(read(CONTRACT.len()).unwrap(), CONTRACT);
}

#[test]
fn rejects_bad_snapshots_and_leaves_nothing() {
    let source = source();
    let app_hash = source.last_commit_id().unwrap().hash;
    let contract = code_items("wasm", CONTRACT);
    let other_code = [code_items("08-wasm", CLIENT), code_items("wasm", b"x")].concat();
    let unknown = [all_code(), code_items("other", b"x").to_vec()].concat();

    type Damage = fn(&Path);
    /// Error, extensions, damage, height, app hash, stores.
    type Case<'a> = (&'a str, &'a [Item], Damage, i64, &'a [u8], &'a [&'a str]);
    let none: Damage = |_| {};
    let flip: Damage = |dir| {
        let mut chunk = fs::read(dir.join("1")).unwrap();
        chunk[0] ^= 1;
        fs::write(dir.join("1"), chunk).unwrap();
    };
    let remove: Damage = |dir| fs::remove_file(dir.join("1")).unwrap();
    let wrong_hash: Damage = |dir| {
        let path = dir.join(DESCRIPTOR_FILE);
        let mut descriptor = Snapshot::decode(fs::read(&path).unwrap().as_slice()).unwrap();
        descriptor.hash[0] ^= 1;
        fs::write(path, descriptor.encode_to_vec()).unwrap();
    };
    let mut trailing = all_code();
    if let Some(Item::ExtensionPayload(item)) = trailing.last_mut() {
        item.payload.push(1);
    }
    let mut duplicate = all_code();
    duplicate.push(duplicate.last().unwrap().clone());
    let cases: [Case<'_>; 12] = [
        (
            "snapshot hash mismatch",
            &all_code(),
            wrong_hash,
            4,
            &app_hash,
            &STORES,
        ),
        (
            "extra bytes after gzip extension",
            &trailing,
            none,
            4,
            &app_hash,
            &STORES,
        ),
        ("duplicate", &duplicate, none, 4, &app_hash, &STORES),
        ("app hash is", &all_code(), none, 4, &[0; 32], &STORES),
        (
            "expected height 5",
            &all_code(),
            none,
            5,
            &app_hash,
            &STORES,
        ),
        (
            "chunk 1 hash mismatch",
            &all_code(),
            flip,
            4,
            &app_hash,
            &STORES,
        ),
        ("No such file", &all_code(), remove, 4, &app_hash, &STORES),
        ("08-wasm code", &contract, none, 4, &app_hash, &STORES),
        ("wasm code", &other_code, none, 4, &app_hash, &STORES),
        (
            "unknown extension other",
            &unknown,
            none,
            4,
            &app_hash,
            &STORES,
        ),
        // A store the chain has but we do not mount, and the reverse.
        ("wasm", &all_code(), none, 4, &app_hash, &STORES[..3]),
        (
            "gov",
            &all_code(),
            none,
            4,
            &app_hash,
            &["08-wasm", "bank", "gov", "params", "wasm"],
        ),
    ];
    for (expected, extensions, damage, height, app_hash, stores) in cases {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("snapshot");
        dump(&source, extensions, &dir);
        damage(&dir);
        let error = restore(&dir, height, app_hash, stores, &tmp.path().join("state"));
        let error = format!("{:#}", error.unwrap_err());
        assert!(error.contains(expected), "expected {expected:?}: {error}");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1, "{expected}");
    }
}

#[test]
fn does_not_overwrite_a_state() {
    let tmp = tempfile::tempdir().unwrap();
    let error = restore(tmp.path(), 4, &[], &STORES, tmp.path()).unwrap_err();
    assert!(error.to_string().contains("already exists"));
}

#[cfg(feature = "sync")]
/// A state directory with a snapshot for others, and its app hash.
fn node_with_snapshot(state: &Path) -> [u8; 32] {
    let source = source();
    fs::create_dir_all(state.join("snapshots")).unwrap();
    dump(&source, &all_code(), &state.join("snapshots/4"));
    source.last_commit_id().unwrap().hash
}

#[cfg(feature = "sync")]
/// Gives the snapshot of `from` to `to`, as nodes do.
fn send(from: &Path, to: &Path) -> Incoming {
    let [offered] = list(from).unwrap().try_into().unwrap();
    let (height, format, chunks) = (offered.height, offered.format, offered.chunks);
    let mut incoming = Incoming::new(to, offered).unwrap().unwrap();
    assert_eq!(incoming.add(b"other").unwrap(), Added::Wrong);
    let first = snapshot_chunk(from, height, format, 0).unwrap().unwrap();
    assert_eq!(incoming.add_at(1, &first).unwrap(), Added::Wrong);
    assert!(!to.join("snapshots/incoming/0").exists());
    assert!(incoming.restore(&[], &STORES).is_err());
    for index in 0..chunks {
        let chunk = snapshot_chunk(from, height, format, index).unwrap();
        let is_last = index + 1 == chunks;
        let expected = if is_last { Added::Last } else { Added::More };
        assert_eq!(incoming.add(&chunk.unwrap()).unwrap(), expected);
    }
    assert!(incoming.add(b"more").is_err());
    assert_eq!(snapshot_chunk(from, height, format, chunks).unwrap(), None);
    assert_eq!(snapshot_chunk(from, height + 1, format, 0).unwrap(), None);
    incoming
}

#[cfg(feature = "sync")]
#[test]
fn syncs_from_another_node() {
    let tmp = tempfile::tempdir().unwrap();
    let (from, to) = (tmp.path().join("from"), tmp.path().join("to"));
    let app_hash = node_with_snapshot(&from);
    // An empty state, and what a sync that was stopped has left.
    drop(open_database(&to).unwrap());
    fs::create_dir_all(to.join("wasm")).unwrap();
    fs::create_dir_all(to.join("restoring/.gaia-restore-old")).unwrap();
    fs::create_dir_all(to.join("snapshots/incoming")).unwrap();
    fs::write(to.join("snapshots/incoming/99"), b"old").unwrap();
    assert_eq!(list(&to).unwrap(), []);

    let mut incoming = send(&from, &to);
    let restored = incoming.restore(&app_hash, &STORES).unwrap();
    assert_eq!(list(&to).unwrap(), []);
    incoming.install().unwrap();
    let state = open(&to, &STORES).unwrap();
    assert_eq!(state.last_commit_id().unwrap(), restored.commit);
    let code = to.join("wasm").join(hex::encode(sha256(CONTRACT)));
    assert_eq!(fs::read(code).unwrap(), CONTRACT);
    assert!(!to.join("restoring").exists());
    // It can now give it to the next node.
    assert_eq!(list(&to).unwrap(), list(&from).unwrap());
    assert!(!to.join("snapshots/4/99").exists());
}

#[cfg(feature = "sync")]
#[test]
fn refuses_snapshots_of_other_nodes() {
    let tmp = tempfile::tempdir().unwrap();
    let (from, to) = (tmp.path().join("from"), tmp.path().join("to"));
    let _ = node_with_snapshot(&from);
    let mut incoming = send(&from, &to);
    assert!(incoming.restore(&[0; 32], &STORES).is_err());
    incoming.discard().unwrap();
    assert_eq!(fs::read_dir(to.join("snapshots")).unwrap().count(), 0);

    let [good] = list(&from).unwrap().try_into().unwrap();
    let mut others = [(); 6].map(|()| good.clone());
    others[0].format = 2;
    others[1].chunks += 1;
    others[2].height = 0;
    others[3].metadata = vec![1];
    (others[4].chunks, others[4].metadata) = (0, vec![]);
    others[5].hash = vec![1];
    let refusals = others.map(|other| Incoming::new(&to, other).unwrap().unwrap_err());
    assert!(matches!(refusals[0], Refusal::Format(2)));
    for refusal in &refusals[1..] {
        assert!(matches!(refusal, Refusal::Invalid(_)));
    }
}

#[cfg(feature = "sync")]
#[test]
fn checked_chunks_are_required_for_serving_and_installation() {
    let tmp = tempfile::tempdir().unwrap();
    let (from, to) = (tmp.path().join("from"), tmp.path().join("to"));
    let _ = node_with_snapshot(&from);
    let [mut offer] = list(&from).unwrap().try_into().unwrap();
    let incoming = Incoming::new(&to, offer.clone()).unwrap().unwrap();
    fs::create_dir_all(to.join("wasm")).unwrap();
    fs::write(to.join("wasm/marker"), b"keep").unwrap();
    assert!(incoming.install().is_err());
    assert_eq!(fs::read(to.join("wasm/marker")).unwrap(), b"keep");

    let dir = from.join("snapshots/4");
    fs::write(dir.join(offer.chunks.to_string()), b"extra").unwrap();
    assert_eq!(
        snapshot_chunk(&from, 4, offer.format, offer.chunks).unwrap(),
        None
    );
    fs::write(dir.join("0"), b"changed").unwrap();
    assert!(snapshot_chunk(&from, 4, offer.format, 0).is_err());

    offer.chunks = 16_385;
    offer.metadata = Metadata {
        chunk_hashes: vec![vec![0; 32]; 16_385],
    }
    .encode_to_vec();
    assert!(matches!(
        Incoming::new(&to, offer).unwrap(),
        Err(Refusal::Invalid(_))
    ));
}

#[test]
fn loading_code_checks_the_file_again_after_restore() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path();
    let digest = sha256(CONTRACT);
    let path = state.join("wasm").join(hex::encode(digest));
    fs::create_dir(state.join("wasm")).unwrap();
    fs::write(&path, CLIENT).unwrap();
    let error = gaia_state::read_code(state, "wasm", &digest).unwrap_err();
    assert!(error.to_string().contains("wasm code checksum mismatch"));
    fs::File::create(&path)
        .unwrap()
        .set_len((64 << 20) + 1)
        .unwrap();
    let error = gaia_state::read_code(state, "wasm", &digest).unwrap_err();
    assert!(error.to_string().contains("file size"));
    let raised = gaia_state::read_code_with_limit(state, "wasm", &digest, usize::MAX).unwrap_err();
    assert!(raised.to_string().contains("file size"));
    fs::write(&path, CONTRACT).unwrap();
    assert!(gaia_state::read_code(state, "wasm/.", &digest).is_err());
    assert_eq!(
        gaia_state::read_code(state, "wasm", &digest).unwrap(),
        CONTRACT
    );
    #[cfg(unix)]
    {
        let other = state.join("original");
        fs::rename(&path, &other).unwrap();
        std::os::unix::fs::symlink(other, &path).unwrap();
        assert!(gaia_state::read_code(state, "wasm", &digest).is_err());
    }
}

#[test]
fn sdk_adapter_rejects_incompatible_dump_formats_before_opening_the_input() {
    use cosmos_sdk_version::{CelestiaSdk, SdkVersion};

    let parent = tempfile::tempdir().unwrap();
    let state = parent.path().join("state");
    let err = gaia_state::restore_for_sdk(
        SdkVersion::Celestia(CelestiaSdk::V0_46),
        &parent.path().join("absent"),
        4,
        &[0; 32],
        &STORES,
        &state,
        gaia_state::store_options(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("unexpected snapshot format 3"));
    assert!(!state.exists());
    assert_eq!(gaia_state::SDK_VERSION, SdkVersion::UpstreamV0_53_9);
}

/// Puts the code that [`source`] refers to into a state directory.
#[cfg(feature = "sync")]
fn write_code(state: &Path) {
    for (name, code) in [("08-wasm", CLIENT), ("wasm", CONTRACT)] {
        fs::create_dir_all(state.join(name)).unwrap();
        fs::write(state.join(name).join(hex::encode(sha256(code))), code).unwrap();
    }
}

#[cfg(feature = "sync")]
#[test]
fn makes_snapshots_that_can_be_restored() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, copy) = (tmp.path().join("state"), tmp.path().join("copy"));
    write_code(&state);
    let mut store = source();
    let commit = store.last_commit_id().unwrap();
    let made = Source::new(&store).unwrap();
    // The state goes on meanwhile.
    let bank = store.get_store_mut("bank").unwrap().tree_mut();
    bank.set(b"new".to_vec(), b"1".to_vec()).unwrap();
    store.commit().unwrap();

    let go = AtomicBool::new(false);
    let made = made.make(&state, &go).unwrap();
    assert_eq!((made.height, made.format), (4, 3));
    assert_eq!(list(&state).unwrap(), [made]);
    assert!(fs::read_dir(state.join("snapshots")).unwrap().all(|e| {
        !e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".sdk-dump-")
    }));
    let restored = restore(&state.join("snapshots/4"), 4, &commit.hash, &STORES, &copy).unwrap();
    assert_eq!(restored.commit, commit);
    for name in ["08-wasm", "wasm"] {
        let files = |dir: &Path| fs::read_dir(dir.join(name)).unwrap().count();
        assert_eq!(files(&copy), files(&state));
    }

    // Not twice, and the latest ones are kept.
    let again = Source::new(&open(&copy, &STORES).unwrap()).unwrap();
    assert!(again.make(&state, &go).is_err());
    Source::new(&store).unwrap().make(&state, &go).unwrap();
    let heights = || -> Vec<u64> { list(&state).unwrap().iter().map(|s| s.height).collect() };
    assert_eq!(heights(), [5, 4]);
    prune_snapshots(&state, 1).unwrap();
    assert_eq!(heights(), [5]);
}

#[cfg(feature = "sync")]
#[test]
fn leaves_nothing_of_a_snapshot_that_failed() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path();
    write_code(state);
    let source = Source::new(&source()).unwrap();
    assert!(source.make(state, &AtomicBool::new(true)).is_err());
    let code = state.join("wasm").join(hex::encode(sha256(CONTRACT)));
    fs::write(&code, b"other").unwrap();
    assert!(source.make(state, &AtomicBool::new(false)).is_err());
    fs::remove_file(code).unwrap();
    assert!(source.make(state, &AtomicBool::new(false)).is_err());
    assert!(list(state).unwrap().is_empty());
    assert!(fs::read_dir(state.join("snapshots")).unwrap().all(|e| {
        !e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".sdk-dump-")
    }));
}

#[cfg(feature = "sync")]
#[test]
fn snapshot_never_replaces_an_occupied_height() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path();
    write_code(state);
    let store = source();
    let dest = state.join("snapshots").join(store.version().to_string());
    fs::create_dir_all(&dest).unwrap();
    fs::write(dest.join("marker"), b"keep").unwrap();
    let writer = Source::new(&store).unwrap();
    assert!(writer.make(state, &AtomicBool::new(false)).is_err());
    assert_eq!(fs::read(dest.join("marker")).unwrap(), b"keep");
    assert!(list(state).unwrap().is_empty());
}

#[cfg(feature = "sync")]
#[test]
fn simultaneous_offers_use_distinct_staging_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let (from, to) = (tmp.path().join("from"), tmp.path().join("to"));
    let root = node_with_snapshot(&from);
    let mut first = send(&from, &to);
    let mut other = send(&from, &to);
    first.restore(&root, &STORES).unwrap();
    other.restore(&root, &STORES).unwrap();
    first.install().unwrap();
    fs::write(to.join("wasm/marker"), b"first").unwrap();
    assert!(other.install().is_err());
    assert_eq!(fs::read(to.join("wasm/marker")).unwrap(), b"first");
    assert_eq!(list(&to).unwrap(), list(&from).unwrap());
    let [offer] = list(&from).unwrap().try_into().unwrap();
    assert!(matches!(
        Incoming::new(&to, offer).unwrap(),
        Err(Refusal::Invalid(_))
    ));
    assert_eq!(
        open(&to, &STORES).unwrap().last_commit_id().unwrap().hash,
        root
    );
}

#[cfg(feature = "sync")]
#[test]
fn restarts_after_publication_before_the_database_rename() {
    let tmp = tempfile::tempdir().unwrap();
    let to = tmp.path().join("interrupted");
    let root = node_with_snapshot(&to);
    // The node opens an empty database to answer Info on restart.
    drop(open_database(&to).unwrap());
    let marker = to.join("snapshots/4/first");
    fs::write(&marker, b"keep").unwrap();
    let [offer] = list(&to).unwrap().try_into().unwrap();
    let mut different = offer.clone();
    different.hash[0] ^= 1;
    assert!(matches!(
        Incoming::for_empty_node(&to, different).unwrap(),
        Err(Refusal::Invalid(_))
    ));
    let retry = || {
        let mut incoming = Incoming::for_empty_node(&to, offer.clone())
            .unwrap()
            .unwrap();
        assert_eq!(incoming.add(b"bad").unwrap(), Added::Wrong);
        for index in 0..offer.chunks {
            let chunk = snapshot_chunk(&to, offer.height, offer.format, index)
                .unwrap()
                .unwrap();
            let expected = if index + 1 == offer.chunks {
                Added::Last
            } else {
                Added::More
            };
            assert_eq!(incoming.add_at(index, &chunk).unwrap(), expected);
        }
        incoming
    };
    let mut untrusted = retry();
    assert!(untrusted.restore(&[0; 32], &STORES).is_err());
    untrusted.discard().unwrap();
    let mut first = retry();
    let mut other = retry();
    first.restore(&root, &STORES).unwrap();
    other.restore(&root, &STORES).unwrap();
    first.install().unwrap();
    let live = to.join("wasm/live");
    fs::write(&live, b"live").unwrap();
    assert!(other.install().is_err());
    assert_eq!(fs::read(live).unwrap(), b"live");
    assert_eq!(fs::read(marker).unwrap(), b"keep");
    assert_eq!(list(&to).unwrap(), [offer]);
    assert_eq!(
        open(&to, &STORES).unwrap().last_commit_id().unwrap().hash,
        root
    );
}
