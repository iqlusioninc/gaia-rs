//! Gaia's state-sync directories and database installation.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_restore::sync;
pub use cosmos_sdk_restore::sync::{Added, Description, Refusal};
use tempfile::TempDir;

use crate::{CODE_EXTENSIONS, Restored, SDK_VERSION, store_options};

/// A published snapshot is a numbered SDK dump, just like gaiad snapshots dump.
pub(crate) const SNAPSHOTS: &str = "snapshots";
const RESTORED: &str = "state";
const DATABASE_DIR: &str = "application.rocksdb";

/// Published snapshots, newest first.
pub fn snapshots(state: &Path) -> Result<Vec<Description>> {
    sync::list(&state.join(SNAPSHOTS))
}

/// Load a size- and digest-checked chunk if it is available.
pub fn snapshot_chunk(
    state: &Path,
    height: u64,
    format: u32,
    index: u32,
) -> Result<Option<Vec<u8>>> {
    sync::chunk(&state.join(SNAPSHOTS), height, format, index)
}

/// One peer snapshot and the private state it restores into.
#[derive(Debug)]
pub struct Incoming {
    state: PathBuf,
    height: i64,
    receiver: sync::Incoming,
    restored: Option<TempDir>,
}

impl Incoming {
    /// Check an ABCI offer before reserving a private staging directory.
    pub fn new(state: &Path, offered: Description) -> Result<Result<Self, Refusal>> {
        Self::begin(state, offered, false)
    }

    /// After checking the node is empty, accept a fresh offer or resume
    /// an identical dump left by an interrupted database installation.
    /// Installation must run under the node's exclusive state lock.
    pub fn for_empty_node(state: &Path, offered: Description) -> Result<Result<Self, Refusal>> {
        Self::begin(state, offered, true)
    }

    fn begin(state: &Path, offered: Description, recover: bool) -> Result<Result<Self, Refusal>> {
        let height = offered.height;
        let offer = match offered.validate(SDK_VERSION) {
            Ok(offer) => offer,
            Err(reason) => return Ok(Err(reason)),
        };
        let directory = state.join(SNAPSHOTS);
        let receiver = if directory.join(height.to_string()).try_exists()? {
            if !recover {
                return Ok(Err(Refusal::Invalid(format!(
                    "snapshot at height {height} already exists"
                ))));
            }
            match offer.resume(&directory) {
                Ok(receiver) => receiver,
                Err(e) => return Ok(Err(Refusal::Invalid(e.to_string()))),
            }
        } else {
            offer.receive(&directory)?
        };
        Ok(Ok(Self {
            height: i64::try_from(height)?,
            state: state.to_owned(),
            receiver,
            restored: None,
        }))
    }

    /// Accept the next chunk in sequence.
    pub fn add(&mut self, chunk: &[u8]) -> Result<Added> {
        self.add_at(self.receiver.next_index(), chunk)
    }

    /// Validate the supplied ABCI index before advancing.
    pub fn add_at(&mut self, index: u32, chunk: &[u8]) -> Result<Added> {
        self.receiver.add_at(index, chunk)
    }

    /// Check the restored Hub state before it can be installed or served.
    pub fn restore(&mut self, app_hash: &[u8], stores: &[&str]) -> Result<Restored> {
        self.restored = None;
        let dir = tempfile::Builder::new()
            .prefix(".gaia-restore-")
            .tempdir_in(&self.state)?;
        let result = self.receiver.restore(
            self.height,
            app_hash,
            stores,
            &dir.path().join(RESTORED),
            store_options(),
        )?;
        self.restored = Some(dir);
        Ok(result)
    }

    /// Install a verified state and keep the dump available to peers. The
    /// caller must hold the state lock with the old database empty and closed.
    pub fn install(self) -> Result<()> {
        let dir = self
            .restored
            .context("snapshot has not passed restore verification")?;
        let restored = dir.path().join(RESTORED);
        ensure!(
            restored.join(DATABASE_DIR).is_dir(),
            "missing restored database"
        );
        // Two resumptions can verify the same published dump. Recheck
        // the closed target before replacing any code or database files.
        if self.state.join(DATABASE_DIR).try_exists()? {
            let db = crate::open_database(&self.state)?;
            let store = multistore::Store::open(db, store_options());
            ensure!(
                store.stored_latest_commit_info()?.is_none(),
                "database already has committed state"
            );
        }
        // A competing publisher must leave the node's existing files alone.
        self.receiver.publish()?;
        // Older versions used these fixed staging locations.
        remove(&self.state.join("restoring"))?;
        remove(&self.state.join(SNAPSHOTS).join("incoming"))?;
        // The database is last. Without it, the state is still empty.
        for name in CODE_EXTENSIONS.into_iter().chain([DATABASE_DIR]) {
            let to = self.state.join(name);
            remove(&to)?;
            if restored.join(name).try_exists()? {
                fs::rename(restored.join(name), to)?;
            }
        }
        Ok(())
    }

    /// Discard this receiver's files without affecting another offer.
    pub fn discard(self) -> Result<()> {
        self.receiver.discard()
    }
}

pub(crate) fn remove(dir: &Path) -> Result<()> {
    if dir.try_exists()? {
        fs::remove_dir_all(dir).with_context(|| format!("remove {}", dir.display()))?;
    }
    Ok(())
}
