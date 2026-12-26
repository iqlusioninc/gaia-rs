//! Unpacks contracts' code as Go does.

use std::io::{ErrorKind, Read};

use flate2::read::GzDecoder;

use crate::unsupported;

const MAGIC: &[u8] = &[0x1f, 0x8b, 0x08];
/// What storing code costs if it is packed.
pub(super) const REASON: &str = "Uncompress gzip bytecode";

/// Why Go does not unpack something.
#[derive(Debug, PartialEq)]
pub(super) enum Failure {
    TooLarge,
    Reader(&'static str),
}

pub(super) fn is_packed(code: &[u8]) -> bool {
    code.starts_with(MAGIC)
}

/// `UncompressCosts`.
pub(super) fn cost(code: &[u8]) -> u64 {
    code.len() as u64 * 15 / 100
}

/// `Uncompress`. The outer error is for what Go may handle otherwise.
pub(super) fn unpack(code: &[u8], limit: usize) -> sdk::Result<Result<Vec<u8>, Failure>> {
    /// Go's reader has this much space for a name or comment.
    const MAX_TEXT: usize = 511;
    if code.len() > limit {
        return Ok(Err(Failure::TooLarge));
    }
    let mut unpacked = vec![];
    let mut decoder = GzDecoder::new(code).take(limit as u64 + 1);
    let result = decoder.read_to_end(&mut unpacked);
    if unpacked.len() > limit {
        return Ok(Err(Failure::TooLarge));
    }
    if unpacked.len() == limit {
        // It depends on when Go's reader notices the end.
        return Err(unsupported("code of exactly the maximum size"));
    }
    let header = decoder.get_ref().header();
    let texts = header.map(|header| [header.filename(), header.comment()]);
    let mut texts = texts.into_iter().flatten().flatten();
    if texts.any(|text| text.len() >= MAX_TEXT) {
        return Err(unsupported("packed code with a long name"));
    }
    match result {
        Ok(_) => Ok(Ok(unpacked)),
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
            Ok(Err(Failure::Reader("unexpected EOF")))
        }
        Err(e) if e.to_string().contains("matching checksum") => {
            Ok(Err(Failure::Reader("gzip: invalid checksum")))
        }
        // Go's error has where it is.
        Err(e) => Err(unsupported(&format!("packed code that is corrupt ({e})"))),
    }
}
