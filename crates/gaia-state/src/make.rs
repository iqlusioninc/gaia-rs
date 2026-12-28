//! Snapshot creation for the Hub's state-sync service.

use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use anyhow::{Result, ensure};
use cosmos_sdk_restore::export;
use multistore::Store;

use crate::sync::{SNAPSHOTS, remove, snapshots};
use crate::{Description, SDK_VERSION};

/// A committed Hub height pinned against pruning while new blocks run.
#[derive(Debug)]
pub struct Source(export::Source);

impl Source {
    /// Pin the latest committed state with Gaia's SDK version.
    pub fn new(store: &Store) -> Result<Self> {
        Ok(Self(export::Source::new(SDK_VERSION, store)?))
    }

    /// Publish a complete snapshot under its decimal height. Competing
    /// writers cannot displace the first snapshot published at a height.
    pub fn make(&self, state: &Path, cancel: &AtomicBool) -> Result<Description> {
        let height = self.0.height();
        if let Some(latest) = snapshots(state)?.first() {
            ensure!(
                latest.height < height,
                "there is a snapshot of {} already",
                latest.height
            );
        }
        let all = state.join(SNAPSHOTS);
        fs::create_dir_all(&all)?;
        let output = all.join(height.to_string());
        Ok(self.0.write(state, &output, cancel)?.into())
    }
}

/// Deletes all but the latest `keep` snapshots in the state directory `state`.
/// Nothing may read them meanwhile.
pub fn prune_snapshots(state: &Path, keep: usize) -> Result<()> {
    for old in snapshots(state)?.into_iter().skip(keep) {
        remove(&state.join(SNAPSHOTS).join(old.height.to_string()))?;
    }
    Ok(())
}
