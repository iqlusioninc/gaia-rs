//! The item stream in a snapshot's chunks.

use std::fs;
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use flate2::read::ZlibDecoder;
use prost::Message as _;
use sha2::{Digest as _, Sha256};
use snapshots::proto::snapshot_item::Item;
use snapshots::proto::{Snapshot, SnapshotItem};
use snapshots::{CURRENT_FORMAT, MAX_ITEM_SIZE};

/// The descriptor's file name in an archive of `gaiad snapshots dump`.
pub const DESCRIPTOR_FILE: &str = "_snapshot";
/// Bytes buffered after decompression.
const BUFFER: usize = 1 << 20;

/// The chunks in order, each checked against its hash before use.
struct Chunks {
    dir: PathBuf,
    hashes: std::iter::Enumerate<std::vec::IntoIter<Vec<u8>>>,
    current: io::Cursor<Vec<u8>>,
}

impl Read for Chunks {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = self.current.read(buf)?;
            if n > 0 || buf.is_empty() {
                return Ok(n);
            }
            let Some((index, hash)) = self.hashes.next() else {
                return Ok(0);
            };
            let chunk = fs::read(self.dir.join(index.to_string()))?;
            if Sha256::digest(&chunk).as_slice() != hash {
                return Err(io::Error::other(format!("chunk {index} has another hash")));
            }
            self.current = io::Cursor::new(chunk);
        }
    }
}

/// Reads a snapshot's items.
///
/// Does not detect a stream that was cut at the end of an item, nor what
/// follows the compressed stream (Go writes its checksum twice). The caller
/// must check that the stores and code are complete.
pub(crate) struct Items(BufReader<ZlibDecoder<Chunks>>);

impl Items {
    /// Opens the snapshot of `height` in `dir`.
    pub(crate) fn open(dir: &Path, height: i64) -> Result<Self> {
        let path = dir.join(DESCRIPTOR_FILE);
        let descriptor = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        let snapshot = Snapshot::decode(descriptor.as_slice())?;
        ensure!(
            i64::try_from(snapshot.height) == Ok(height),
            "the snapshot is of height {}, not {height}",
            snapshot.height
        );
        ensure!(
            snapshot.format == CURRENT_FORMAT,
            "unknown snapshot format {}",
            snapshot.format
        );
        let hashes = snapshot.metadata.unwrap_or_default().chunk_hashes;
        ensure!(
            usize::try_from(snapshot.chunks) == Ok(hashes.len()),
            "{} chunks but {} chunk hashes",
            snapshot.chunks,
            hashes.len()
        );
        let chunks = Chunks {
            dir: dir.to_owned(),
            hashes: hashes.into_iter().enumerate(),
            current: io::Cursor::default(),
        };
        Ok(Self(BufReader::with_capacity(
            BUFFER,
            ZlibDecoder::new(chunks),
        )))
    }

    /// The next item, or `None` at the end.
    pub(crate) fn next(&mut self) -> Result<Option<Item>> {
        let Some(len) = self.length()? else {
            return Ok(None);
        };
        ensure!(len <= MAX_ITEM_SIZE, "item of {len} bytes");
        let mut item = vec![0; len];
        self.0.read_exact(&mut item)?;
        let item = SnapshotItem::decode(item.as_slice())?;
        Ok(Some(item.item.context("unknown snapshot item")?))
    }

    /// An item's varint length, or `None` at the end.
    fn length(&mut self) -> Result<Option<usize>> {
        let mut len = 0;
        for shift in (0..usize::BITS).step_by(7) {
            let mut byte = [0];
            if self.0.read(&mut byte)? == 0 {
                ensure!(shift == 0, "the snapshot ends in an item's length");
                return Ok(None);
            }
            len |= usize::from(byte[0] & 0x7f) << shift;
            if byte[0] < 0x80 {
                return Ok(Some(len));
            }
        }
        bail!("malformed item length")
    }
}
