//! Snapshots that nodes give each other: state sync.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use prost::Message as _;
use sha2::{Digest as _, Sha256};
use snapshots::CURRENT_FORMAT;
use snapshots::proto::{Metadata, Snapshot};

use crate::{CODE_EXTENSIONS, DESCRIPTOR_FILE, Restored, restore};

/// Where a state directory keeps its snapshots, each in a directory named by
/// its height, like an unpacked archive of `gaiad snapshots dump`.
pub(crate) const SNAPSHOTS: &str = "snapshots";
/// A snapshot that is being received.
const INCOMING: &str = "incoming";
/// Where a snapshot is restored, and the state that comes of it.
const RESTORING: &str = "restoring";
const RESTORED: &str = "state";
const DATABASE_DIR: &str = "application.rocksdb";

/// What a node tells others about a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Description {
    /// Height of the state.
    pub height: u64,
    /// Format of the chunks.
    pub format: u32,
    /// Number of chunks.
    pub chunks: u32,
    /// SHA-256 of all chunks.
    pub hash: Vec<u8>,
    /// Encoded hashes of the chunks.
    pub metadata: Vec<u8>,
}

impl From<Snapshot> for Description {
    fn from(snapshot: Snapshot) -> Self {
        Self {
            height: snapshot.height,
            format: snapshot.format,
            chunks: snapshot.chunks,
            hash: snapshot.hash,
            metadata: snapshot.metadata.unwrap_or_default().encode_to_vec(),
        }
    }
}

/// The snapshots in the state directory `state` that are complete.
pub fn snapshots(state: &Path) -> Result<Vec<Description>> {
    let dir = state.join(SNAPSHOTS);
    if !dir.exists() {
        return Ok(vec![]);
    }
    let mut found = vec![];
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let descriptor = entry.path().join(DESCRIPTOR_FILE);
        if entry.file_name() != INCOMING && descriptor.exists() {
            found.push(Snapshot::decode(&*fs::read(descriptor)?)?.into());
        }
    }
    // The latest first, as Go lists them.
    found.sort_by_key(|found: &Description| core::cmp::Reverse(found.height));
    Ok(found)
}

/// A chunk of a snapshot in the state directory `state`, if it is there.
pub fn snapshot_chunk(
    state: &Path,
    height: u64,
    format: u32,
    index: u32,
) -> Result<Option<Vec<u8>>> {
    let dir = state.join(SNAPSHOTS).join(height.to_string());
    let chunk = dir.join(index.to_string());
    if format != CURRENT_FORMAT || !dir.join(DESCRIPTOR_FILE).exists() || !chunk.exists() {
        return Ok(None);
    }
    Ok(Some(fs::read(chunk)?))
}

/// Why a snapshot is not received.
#[derive(Debug)]
pub enum Refusal {
    /// Another format than this can read.
    Format(u32),
    /// What it says of itself cannot be right.
    Invalid(String),
}

/// What [`Incoming::add`] did with a chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Added {
    /// It has another hash, and was dropped.
    Wrong,
    /// It was kept, and more follow.
    More,
    /// It was the last one.
    Last,
}

/// A snapshot that is being received into a state directory.
#[derive(Debug)]
pub struct Incoming {
    state: PathBuf,
    snapshot: Snapshot,
    next: usize,
}

impl Incoming {
    /// Prepares to receive a snapshot. What was received of another is dropped.
    pub fn new(state: &Path, offered: Description) -> Result<Result<Self, Refusal>> {
        let invalid = |what: &str| Ok(Err(Refusal::Invalid(what.to_owned())));
        let Ok(metadata) = Metadata::decode(&*offered.metadata) else {
            return invalid("malformed metadata");
        };
        if offered.chunks == 0 {
            return invalid("no chunks");
        }
        if usize::try_from(offered.chunks) != Ok(metadata.chunk_hashes.len()) {
            return invalid("not a hash for each chunk");
        }
        let is_hash = |hash: &Vec<u8>| hash.len() == 32;
        if !is_hash(&offered.hash) || !metadata.chunk_hashes.iter().all(is_hash) {
            return invalid("not a SHA-256 hash");
        }
        if offered.format != CURRENT_FORMAT {
            return Ok(Err(Refusal::Format(offered.format)));
        }
        if offered.height == 0 || i64::try_from(offered.height).is_err() {
            return invalid("impossible height");
        }
        let incoming = Self {
            state: state.to_owned(),
            snapshot: Snapshot {
                height: offered.height,
                format: offered.format,
                chunks: offered.chunks,
                hash: offered.hash,
                metadata: Some(metadata),
            },
            next: 0,
        };
        remove(&incoming.dir())?;
        fs::create_dir_all(incoming.dir())?;
        Ok(Ok(incoming))
    }

    fn dir(&self) -> PathBuf {
        self.state.join(SNAPSHOTS).join(INCOMING)
    }

    /// Adds the next chunk.
    pub fn add(&mut self, chunk: &[u8]) -> Result<Added> {
        let hashes = &self.snapshot.metadata.get_or_insert_default().chunk_hashes;
        let hash = hashes.get(self.next).context("a chunk after the last")?;
        if Sha256::digest(chunk).as_slice() != hash {
            return Ok(Added::Wrong);
        }
        let is_last = self.next + 1 == hashes.len();
        fs::write(self.dir().join(self.next.to_string()), chunk)?;
        self.next += 1;
        Ok(if is_last { Added::Last } else { Added::More })
    }

    /// Restores the snapshot, of which `app_hash` must be the app hash, as
    /// [`restore`] does. The state is not used before [`Self::install`].
    pub fn restore(&self, app_hash: &[u8], stores: &[&str]) -> Result<Restored> {
        let chunks = self.snapshot.chunks;
        ensure!(
            u32::try_from(self.next) == Ok(chunks),
            "not all {chunks} chunks are there"
        );
        fs::write(
            self.dir().join(DESCRIPTOR_FILE),
            self.snapshot.encode_to_vec(),
        )?;
        let restoring = self.state.join(RESTORING);
        // What a restore that was stopped has left.
        remove(&restoring)?;
        fs::create_dir(&restoring)?;
        let height = i64::try_from(self.snapshot.height)?;
        let restored = restoring.join(RESTORED);
        restore(&self.dir(), height, app_hash, stores, &restored)
    }

    /// Makes the restored state that of the directory, and keeps the snapshot
    /// for other nodes. The directory's own state must be empty and closed.
    pub fn install(self) -> Result<()> {
        let restoring = self.state.join(RESTORING);
        let restored = restoring.join(RESTORED);
        // The database is last: without it, the state is still empty.
        for name in CODE_EXTENSIONS.into_iter().chain([DATABASE_DIR]) {
            let to = self.state.join(name);
            remove(&to)?;
            if restored.join(name).exists() {
                fs::rename(restored.join(name), to)?;
            }
        }
        remove(&restoring)?;
        let kept = self.state.join(SNAPSHOTS);
        let kept = kept.join(self.snapshot.height.to_string());
        remove(&kept)?;
        Ok(fs::rename(self.dir(), kept)?)
    }

    /// Drops what was received.
    pub fn discard(self) -> Result<()> {
        remove(&self.dir())
    }
}

pub(crate) fn remove(dir: &Path) -> Result<()> {
    if dir.exists() {
        fs::remove_dir_all(dir).with_context(|| format!("remove {}", dir.display()))?;
    }
    Ok(())
}
