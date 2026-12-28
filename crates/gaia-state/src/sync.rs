//! Snapshots that nodes give each other: state sync.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use prost::Message as _;
use snapshots::{CURRENT_FORMAT, Snapshot};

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
            metadata: snapshot.metadata_bytes(),
            height: snapshot.height,
            format: snapshot.format,
            chunks: snapshot.chunks,
            hash: snapshot.hash,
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
        let Some(height) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u64>().ok())
        else {
            continue;
        };
        if entry.file_type()?.is_dir()
            && entry.file_name() == height.to_string().as_str()
            && entry.path().join(DESCRIPTOR_FILE).try_exists()?
        {
            found.push(Snapshot::open_dump(&entry.path(), height)?.into());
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
    if format != CURRENT_FORMAT || !dir.join(DESCRIPTOR_FILE).try_exists()? {
        return Ok(None);
    }
    ensure!(
        dir.symlink_metadata()?.is_dir(),
        "expected a snapshot directory"
    );
    let snapshot = Snapshot::open_dump(&dir, height)?;
    Ok(snapshot.read_chunk(&dir, index)?)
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
    /// Its index, size or hash was wrong, so it was dropped.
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
    next: u32,
    verified: bool,
}

impl Incoming {
    /// Prepares to receive a snapshot. What was received of another is dropped.
    pub fn new(state: &Path, offered: Description) -> Result<Result<Self, Refusal>> {
        if offered.format != CURRENT_FORMAT {
            return Ok(Err(Refusal::Format(offered.format)));
        }
        let snapshot = Snapshot::from_abci(
            offered.height,
            offered.format,
            offered.chunks,
            offered.hash,
            &offered.metadata,
        )
        .and_then(|snapshot| {
            snapshot.validate_dump()?;
            Ok(snapshot)
        });
        let snapshot = match snapshot {
            Ok(snapshot) => snapshot,
            Err(error) => return Ok(Err(Refusal::Invalid(error.to_string()))),
        };
        let incoming = Self {
            state: state.to_owned(),
            snapshot,
            next: 0,
            verified: false,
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
        self.add_at(self.next, chunk)
    }

    /// Check the ABCI chunk index as well as its length and checksum.
    /// Leave the cursor in place on a retry, even for repeated content.
    pub fn add_at(&mut self, index: u32, chunk: &[u8]) -> Result<Added> {
        ensure!(self.next < self.snapshot.chunks, "a chunk after the last");
        if index != self.next || self.snapshot.verify_chunk(index, chunk).is_err() {
            return Ok(Added::Wrong);
        }
        fs::write(self.dir().join(index.to_string()), chunk)?;
        self.next += 1;
        Ok(if self.next == self.snapshot.chunks {
            Added::Last
        } else {
            Added::More
        })
    }

    /// Restores the snapshot, of which `app_hash` must be the app hash, as
    /// [`restore`] does. The state is not used before [`Self::install`].
    pub fn restore(&mut self, app_hash: &[u8], stores: &[&str]) -> Result<Restored> {
        self.verified = false;
        let chunks = self.snapshot.chunks;
        ensure!(self.next == chunks, "not all {chunks} chunks are there");
        fs::write(
            self.dir().join(DESCRIPTOR_FILE),
            self.snapshot.to_proto().encode_to_vec(),
        )?;
        let restoring = self.state.join(RESTORING);
        // What a restore that was stopped has left.
        remove(&restoring)?;
        fs::create_dir(&restoring)?;
        let height = i64::try_from(self.snapshot.height)?;
        let restored = restoring.join(RESTORED);
        let result = restore(&self.dir(), height, app_hash, stores, &restored)?;
        self.verified = true;
        Ok(result)
    }

    /// Makes the restored state that of the directory, and keeps the snapshot
    /// for other nodes. The directory's own state must be empty and closed.
    pub fn install(self) -> Result<()> {
        ensure!(
            self.verified,
            "snapshot has not passed restore verification"
        );
        let restoring = self.state.join(RESTORING);
        let restored = restoring.join(RESTORED);
        ensure!(
            restored.join(DATABASE_DIR).is_dir(),
            "missing restored database"
        );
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
