//! Making snapshots of the own state, which other nodes and Gaia can restore.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, ensure};
use flate2::Compression;
use flate2::write::{GzEncoder, ZlibEncoder};
use multistore::{Store, VersionPin};
use prost::Message as _;
use sha2::{Digest as _, Sha256};
use snapshots::proto::snapshot_item::Item;
use snapshots::proto::{SnapshotExtensionMeta, SnapshotExtensionPayload, SnapshotItem};
use snapshots::{CHUNK_SIZE, COMPRESSION_LEVEL, CURRENT_FORMAT, Snapshot};

use crate::sync::{SNAPSHOTS, remove, snapshots};
use crate::{DESCRIPTOR_FILE, Description};
use cosmos_sdk_snapshots::CODE_EXTENSIONS;

const CODE_FORMAT: u32 = 1;

fn code_hashes(store: &Store, name: &str) -> Result<BTreeSet<[u8; 32]>> {
    /// wasmd's `CodeInfo`, without the fields that are not needed.
    #[derive(Clone, PartialEq, prost::Message)]
    struct CodeInfo {
        #[prost(bytes = "vec", tag = "1")]
        code_hash: Vec<u8>,
    }
    // wasmd: 0x01 | code ID -> CodeInfo. 08-wasm: 0x00 | hash -> nothing.
    let (lower, upper) = cosmos_sdk_snapshots::code_range(name)?;
    let tree = store.get_store(name)?.tree();
    tree.iter(Some(&lower), Some(&upper))
        .map(|entry| {
            let entry = entry?;
            let hash = if name == "wasm" {
                <CodeInfo as prost::Message>::decode(entry.value.as_slice())?.code_hash
            } else {
                entry.key.get(1..).unwrap_or_default().to_vec()
            };
            <[u8; 32]>::try_from(hash).map_err(|_| anyhow::anyhow!("{name}: malformed code hash"))
        })
        .collect()
}

/// Where a snapshot is written before it is complete.
const MAKING: &str = "making";

/// The state of one height, for a snapshot. Blocks can be committed while it is
/// read, and it is not pruned.
#[derive(Debug)]
pub struct Source {
    view: Store,
    height: u64,
    _pin: VersionPin,
}

impl Source {
    /// The last committed height of `store`.
    pub fn new(store: &Store) -> Result<Self> {
        let version = store.version();
        let pin = store.pin_version(version);
        Ok(Self {
            view: store.view_at(version)?,
            height: u64::try_from(version)?,
            _pin: pin,
        })
    }

    /// Adds a snapshot to those in the state directory `state`, which has the
    /// code. Fails soon after `cancel` is set.
    pub fn make(&self, state: &Path, cancel: &AtomicBool) -> Result<Description> {
        let latest = snapshots(state)?.first().map(|found| found.height);
        ensure!(
            latest.is_none_or(|latest| latest < self.height),
            "there is a snapshot of {} already",
            latest.unwrap_or_default()
        );
        let dir = state.join(MAKING);
        // What a node that was stopped has left.
        remove(&dir)?;
        fs::create_dir(&dir)?;
        let made = self.write(state, &dir, cancel);
        if made.is_err() {
            remove(&dir)?;
        }
        let snapshot = made?;
        let all = state.join(SNAPSHOTS);
        fs::create_dir_all(&all)?;
        let to = all.join(self.height.to_string());
        remove(&to)?;
        fs::rename(&dir, to)?;
        Ok(snapshot.into())
    }

    fn write(&self, state: &Path, dir: &Path, cancel: &AtomicBool) -> Result<Snapshot> {
        let chunks = Chunks::new(dir, CHUNK_SIZE, cancel);
        let zlib = ZlibEncoder::new(chunks, Compression::new(COMPRESSION_LEVEL));
        // The nodes are small.
        let mut out = BufWriter::with_capacity(1 << 16, zlib);
        snapshots::write_items(&self.view, self.height, &mut out)?;
        for name in CODE_EXTENSIONS {
            if self.view.has_store(name) {
                self.write_code(name, state, &mut out)?;
            }
        }
        let zlib = out.into_inner().map_err(io::IntoInnerError::into_error)?;
        let snapshot = zlib.finish()?.finish(self.height)?;
        fs::write(
            dir.join(DESCRIPTOR_FILE),
            snapshot.to_proto().encode_to_vec(),
        )?;
        Ok(snapshot)
    }

    fn write_code(&self, name: &str, state: &Path, out: &mut impl Write) -> Result<()> {
        let mut write = |item| {
            let item = SnapshotItem { item: Some(item) };
            out.write_all(&item.encode_length_delimited_to_vec())
        };
        write(Item::Extension(SnapshotExtensionMeta {
            name: name.to_owned(),
            format: CODE_FORMAT,
        }))?;
        for hash in code_hashes(&self.view, name)? {
            let code = crate::read_code(state, name, &hash)?;
            let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
            gzip.write_all(&code)?;
            let payload = gzip.finish()?;
            write(Item::ExtensionPayload(SnapshotExtensionPayload { payload }))?;
        }
        Ok(())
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

/// Cuts what is written into files of the same size, named `0`, `1`, ...
struct Chunks<'a> {
    dir: &'a Path,
    size: usize,
    cancel: &'a AtomicBool,
    /// The current one, and how much fits into it.
    file: Option<(File, usize)>,
    hash: Sha256,
    all: Sha256,
    hashes: Vec<Vec<u8>>,
}

impl<'a> Chunks<'a> {
    fn new(dir: &'a Path, size: usize, cancel: &'a AtomicBool) -> Self {
        Self {
            dir,
            size,
            cancel,
            file: None,
            hash: Sha256::new(),
            all: Sha256::new(),
            hashes: vec![],
        }
    }

    fn close(&mut self) {
        if self.file.take().is_some() {
            let hash = core::mem::take(&mut self.hash).finalize();
            self.hashes.push(hash.to_vec());
        }
    }

    fn finish(mut self, height: u64) -> Result<Snapshot> {
        self.close();
        Ok(Snapshot {
            height,
            format: CURRENT_FORMAT,
            chunks: u32::try_from(self.hashes.len())?,
            hash: self.all.finalize().to_vec(),
            chunk_hashes: self.hashes,
        })
    }
}

impl Write for Chunks<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("cancelled"));
        }
        if bytes.is_empty() {
            return Ok(0);
        }
        let (file, room) = match &mut self.file {
            Some(file) => file,
            None => {
                let file = File::create(self.dir.join(self.hashes.len().to_string()))?;
                self.file.insert((file, self.size))
            }
        };
        let written = file.write(&bytes[..bytes.len().min(*room)])?;
        *room -= written;
        let is_full = *room == 0;
        self.hash.update(&bytes[..written]);
        self.all.update(&bytes[..written]);
        if is_full {
            self.close();
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use super::*;

    #[test]
    fn cuts_chunks_of_the_same_size() {
        for (length, chunks) in [(0u8, 0), (1, 1), (4, 1), (5, 2), (8, 2), (9, 3)] {
            let dir = tempfile::tempdir().unwrap();
            let bytes: Vec<u8> = (0..length).collect();
            let cancel = AtomicBool::new(false);
            let mut out = Chunks::new(dir.path(), 4, &cancel);
            for part in bytes.chunks(3) {
                out.write_all(part).unwrap();
            }
            let snapshot = out.finish(7).unwrap();
            assert_eq!((snapshot.height, snapshot.chunks), (7, chunks));
            assert_eq!(snapshot.hash, Sha256::digest(&bytes).to_vec());
            let hashes = snapshot.chunk_hashes;
            for (i, chunk) in bytes.chunks(4).enumerate() {
                assert_eq!(fs::read(dir.path().join(i.to_string())).unwrap(), chunk);
                assert_eq!(hashes[i], Sha256::digest(chunk).to_vec());
            }
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), hashes.len());
        }
    }
}
