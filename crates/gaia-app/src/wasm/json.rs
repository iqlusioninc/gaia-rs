//! wasmd's check of the JSON that messages to contracts have.

use serde::de::IgnoredAny;

use super::wasm_error;

/// How deep Go's `json.Valid` lets containers nest.
const MAX_DEPTH: usize = 10_000;

/// `RawContractMessage.ValidateBasic`: JSON in UTF-8 that has no half of a
/// surrogate pair and no object with a key twice.
pub(super) fn check_json(json: &[u8]) -> sdk::Result<()> {
    // Reads neither the escapes nor the encoding of texts, as Go.
    if serde_json::from_slice::<IgnoredAny>(json).is_err() {
        return Err(wasm_error(14, ""));
    }
    let is_utf8 = std::str::from_utf8(json).is_ok();

    // Where the keys of each open object start; none for an array.
    let mut containers = Vec::new();
    let mut keys = Vec::new();
    let mut error = None;
    let mut rest = json;
    while let [byte, after @ ..] = rest {
        rest = after;
        match byte {
            b'{' => containers.push(Some(keys.len())),
            b'[' => containers.push(None),
            b'}' | b']' => {
                if let Some(start) = containers.pop().flatten() {
                    let mut of_object = keys.split_off(start);
                    of_object.sort_unstable();
                    if of_object.windows(2).any(|two| two[0] == two[1]) {
                        error = error.or(Some("duplicate object key"));
                    }
                }
            }
            b'"' => {
                let text;
                (text, rest) = split_text(rest);
                match decode(text) {
                    None => error = error.or(Some("unpaired utf-16 surrogate")),
                    Some(key) if rest.trim_ascii_start().starts_with(b":") => keys.push(key),
                    Some(_) => {}
                }
            }
            _ => {}
        }
        if containers.len() > MAX_DEPTH {
            return Err(wasm_error(14, ""));
        }
    }
    if !is_utf8 {
        return Err(wasm_error(14, "invalid utf-8"));
    }
    error.map_or(Ok(()), |error| Err(wasm_error(14, error)))
}

/// Splits after the text's closing quote, which is not returned.
fn split_text(json: &[u8]) -> (&[u8], &[u8]) {
    let mut is_escaped = false;
    let end = json.iter().position(|byte| {
        let is_end = *byte == b'"' && !is_escaped;
        is_escaped = *byte == b'\\' && !is_escaped;
        is_end
    });
    let (text, rest) = json.split_at(end.unwrap_or(json.len()));
    (text, rest.get(1..).unwrap_or_default())
}

/// The text without escapes, or none if half of a surrogate pair is missing.
fn decode(text: &[u8]) -> Option<Vec<u8>> {
    let mut decoded = Vec::with_capacity(text.len());
    let mut rest = text;
    loop {
        rest = match rest {
            [] => return Some(decoded),
            [b'\\', b'u', ..] => {
                let (first, after) = unit(rest)?;
                let second = unit(after).filter(|_| (0xd800..0xdc00).contains(&first));
                let units = [first, second.map_or(0, |(unit, _)| unit)];
                let units = &units[..=usize::from(second.is_some())];
                for c in char::decode_utf16(units.iter().copied()) {
                    decoded.extend(c.ok()?.encode_utf8(&mut [0; 4]).as_bytes());
                }
                second.map_or(after, |(_, after)| after)
            }
            [b'\\', escaped, after @ ..] => {
                decoded.push(match escaped {
                    b'b' => 8,
                    b'f' => 12,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    other => *other,
                });
                after
            }
            [byte, after @ ..] => {
                decoded.push(*byte);
                after
            }
        };
    }
}

/// Reads an escape with four hexadecimal digits.
fn unit(text: &[u8]) -> Option<(u16, &[u8])> {
    let (digits, rest) = text.strip_prefix(b"\\u")?.split_at_checked(4)?;
    let digits = std::str::from_utf8(digits).ok()?;
    Some((u16::from_str_radix(digits, 16).ok()?, rest))
}
