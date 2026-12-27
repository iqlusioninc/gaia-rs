//! Unpacks contracts' code as Go does. If governance stores code that Go cannot
//! unpack, the text of the error is stored with the proposal, and it has the
//! place in the code. So this reads the code in the same steps.

/// What storing code costs if it is packed.
pub(super) const REASON: &str = "Uncompress gzip bytecode";

const MAGIC: &[u8] = &[0x1f, 0x8b, 0x08];
const INVALID_HEADER: &str = "gzip: invalid header";
/// How far back a copy can go. Go hands over what it unpacked in such pieces.
const WINDOW: usize = 32 * 1024;
const MAX_LITERALS: usize = 286;
const MAX_DISTANCES: usize = 30;
const END_OF_BLOCK: usize = 256;

/// Why Go does not unpack something.
#[derive(Debug, PartialEq)]
pub(super) enum Failure {
    TooLarge,
    Reader(String),
}

type Result<T> = std::result::Result<T, Failure>;

fn failure(log: &str) -> Failure {
    Failure::Reader(log.to_owned())
}

pub(super) fn is_packed(code: &[u8]) -> bool {
    code.starts_with(MAGIC)
}

/// `UncompressCosts`.
pub(super) fn cost(code: &[u8]) -> u64 {
    code.len() as u64 * 15 / 100
}

/// `Uncompress`.
pub(super) fn unpack(code: &[u8], limit: usize) -> Result<Vec<u8>> {
    if code.len() > limit {
        return Err(Failure::TooLarge);
    }
    let start = skip_header(code)?;
    let mut reader = Reader {
        input: &code[start..],
        position: 0,
        bits: 0,
        bit_count: 0,
        out: vec![],
        limit,
    };
    let result = reader.read_blocks();
    // Go gets the rest together with the end, or with the error.
    if reader.out.len() > limit {
        return Err(Failure::TooLarge);
    }
    result?;
    let trailer = reader.take(8)?;
    let size = u32::try_from(reader.out.len() % (1 << 32)).unwrap_or_default();
    let mut checksum = flate2::Crc::new();
    checksum.update(&reader.out);
    if trailer != [checksum.sum().to_le_bytes(), size.to_le_bytes()].concat() {
        return Err(failure("gzip: invalid checksum"));
    }
    Ok(reader.out)
}

/// `readHeader`. Returns where the data starts.
fn skip_header(code: &[u8]) -> Result<usize> {
    /// Go's reader has this much space for a name or comment and its end.
    const MAX_TEXT: usize = 512;
    let bytes = |start: usize, len: usize| {
        let found = code.get(start..).and_then(|rest| rest.get(..len));
        found.ok_or_else(|| failure("unexpected EOF"))
    };
    let number = |start| bytes(start, 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let header = bytes(0, 10)?;
    if !is_packed(header) {
        return Err(failure(INVALID_HEADER));
    }
    let has = |flag| header[3] & flag != 0;
    let mut at = 10;
    if has(4) {
        let len = usize::from(number(at)?);
        bytes(at + 2, len)?;
        at += 2 + len;
    }
    for flag in [8, 16] {
        if has(flag) {
            let text = &code[at..];
            let len = text.iter().take(MAX_TEXT).position(|b| *b == 0);
            let Some(len) = len else {
                return Err(failure(if text.len() < MAX_TEXT {
                    "unexpected EOF"
                } else {
                    INVALID_HEADER
                }));
            };
            at += len + 1;
        }
    }
    if has(2) {
        let mut checksum = flate2::Crc::new();
        checksum.update(&code[..at]);
        if u32::from(number(at)?) != checksum.sum() & 0xffff {
            return Err(failure(INVALID_HEADER));
        }
        at += 2;
    }
    Ok(at)
}

/// `flate.decompressor`.
struct Reader<'a> {
    input: &'a [u8],
    position: usize,
    bits: u32,
    bit_count: u32,
    out: Vec<u8>,
    limit: usize,
}

impl<'a> Reader<'a> {
    fn corrupt(&self) -> Failure {
        let position = self.position;
        failure(&format!("flate: corrupt input before offset {position}"))
    }

    /// `io.ReadFull`.
    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let rest = &self.input[self.position..];
        let found = rest.get(..len).ok_or_else(|| failure("unexpected EOF"))?;
        self.position += len;
        Ok(found)
    }

    fn need(&mut self, count: u32) -> Result<()> {
        while self.bit_count < count {
            let byte = self.take(1)?[0];
            self.bits |= u32::from(byte) << self.bit_count;
            self.bit_count += 8;
        }
        Ok(())
    }

    fn skip(&mut self, count: u32) {
        self.bits >>= count;
        self.bit_count -= count;
    }

    fn number(&mut self, count: u32) -> Result<usize> {
        self.need(count)?;
        let number = self.bits & ((1 << count) - 1);
        self.skip(count);
        Ok(number as usize)
    }

    /// `huffSym`. It reads another byte only if the code that starts with the
    /// bits so far, and zeros after them, is longer.
    fn symbol(&mut self, codes: &Codes) -> Result<usize> {
        let mut count = codes.min;
        loop {
            self.need(count)?;
            let Some((symbol, len)) = codes.find(self.bits) else {
                return Err(self.corrupt());
            };
            if len <= self.bit_count {
                self.skip(len);
                return Ok(symbol);
            }
            count = len;
        }
    }

    /// Go hands over what it has, without knowing whether more follows.
    fn hand_over(&self) -> Result<()> {
        if self.out.len() >= self.limit {
            return Err(Failure::TooLarge);
        }
        Ok(())
    }

    fn write(&mut self, byte: u8) -> Result<()> {
        self.out.push(byte);
        if self.out.len().is_multiple_of(WINDOW) {
            self.hand_over()?;
        }
        Ok(())
    }

    fn read_blocks(&mut self) -> Result<()> {
        loop {
            self.need(3)?;
            let is_last = self.number(1)? == 1;
            match self.number(2)? {
                0 => self.copy_stored(is_last)?,
                1 => self.read_block(&Codes::fixed(), None)?,
                2 => {
                    let (literals, distances) = self.read_codes()?;
                    self.read_block(&literals, Some(&distances))?;
                }
                _ => return Err(self.corrupt()),
            }
            if is_last {
                return Ok(());
            }
        }
    }

    /// `dataBlock` and `copyData`.
    fn copy_stored(&mut self, is_last: bool) -> Result<()> {
        self.bits = 0;
        self.bit_count = 0;
        let header = self.take(4)?;
        let len = u16::from_le_bytes([header[0], header[1]]);
        if u16::from_le_bytes([header[2], header[3]]) != !len {
            return Err(self.corrupt());
        }
        if len == 0 && !is_last {
            return self.hand_over();
        }
        for _ in 0..len {
            let byte = self.take(1)?[0];
            self.write(byte)?;
        }
        Ok(())
    }

    /// `readHuffman`: the codes of literals and of distances.
    fn read_codes(&mut self) -> Result<(Codes, Codes)> {
        const ORDER: [usize; 19] = [
            16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
        ];
        self.need(14)?;
        let literals = self.number(5)? + 257;
        if literals > MAX_LITERALS {
            return Err(self.corrupt());
        }
        let distances = self.number(5)? + 1;
        if distances > MAX_DISTANCES {
            return Err(self.corrupt());
        }
        let count = self.number(4)? + 4;
        let mut lengths = [0; ORDER.len()];
        for symbol in &ORDER[..count] {
            lengths[*symbol] = self.number(3)?;
        }
        let codes = Codes::new(&lengths).ok_or_else(|| self.corrupt())?;

        let all = literals + distances;
        let mut lengths = Vec::with_capacity(all);
        while lengths.len() < all {
            let (shortest, extra, repeated) = match self.symbol(&codes)? {
                16 => {
                    let last = lengths.last().copied();
                    (3, 2, last.ok_or_else(|| self.corrupt())?)
                }
                17 => (3, 3, 0),
                18 => (11, 7, 0),
                len => {
                    lengths.push(len);
                    continue;
                }
            };
            let len = lengths.len() + shortest + self.number(extra)?;
            if len > all {
                return Err(self.corrupt());
            }
            lengths.resize(len, repeated);
        }
        let (literals, distances) = lengths.split_at(literals);
        let end = literals[END_OF_BLOCK];
        let mut literals = Codes::new(literals).ok_or_else(|| self.corrupt())?;
        let distances = Codes::new(distances).ok_or_else(|| self.corrupt())?;
        // Each block has an end, so at least as many bits follow.
        literals.min = literals.min.max(u32::try_from(end).unwrap_or_default());
        Ok((literals, distances))
    }

    /// `huffmanBlock`.
    fn read_block(&mut self, literals: &Codes, distances: Option<&Codes>) -> Result<()> {
        loop {
            let symbol = self.symbol(literals)?;
            let (base, extra) = match symbol {
                0..END_OF_BLOCK => {
                    self.write(symbol.to_le_bytes()[0])?;
                    continue;
                }
                END_OF_BLOCK => return Ok(()),
                257..265 => (symbol - 254, 0),
                265..269 => (symbol * 2 - 519, 1),
                269..273 => (symbol * 4 - 1057, 2),
                273..277 => (symbol * 8 - 2149, 3),
                277..281 => (symbol * 16 - 4365, 4),
                281..285 => (symbol * 32 - 8861, 5),
                285 => (258, 0),
                _ => return Err(self.corrupt()),
            };
            let len = base + self.number(extra)?;
            let distance = match distances {
                Some(codes) => self.symbol(codes)?,
                None => self.number(5)?.reverse_bits() >> (usize::BITS - 5),
            };
            let distance = match distance {
                0..4 => distance + 1,
                4..MAX_DISTANCES => {
                    let extra = (distance - 2) >> 1;
                    let more = self.number(u32::try_from(extra).unwrap_or_default())?;
                    (1 << (extra + 1)) + 1 + ((distance & 1) << extra | more)
                }
                _ => return Err(self.corrupt()),
            };
            if distance > self.out.len().min(WINDOW) {
                return Err(self.corrupt());
            }
            for _ in 0..len {
                self.write(self.out[self.out.len() - distance])?;
            }
        }
    }
}

/// `huffmanDecoder`: symbols by their codes.
struct Codes {
    /// How many bits to read at least.
    min: u32,
    /// The first code of each length, and how many there are.
    lengths: [(usize, usize); 16],
    /// Sorted by their codes.
    symbols: Vec<usize>,
}

impl Codes {
    /// `init`, from the length of each symbol's code. `None` if not all codes
    /// have a symbol or some have several. No symbols at all are fine until one
    /// is read, and so is a single one with one bit.
    fn new(of_symbols: &[usize]) -> Option<Self> {
        let mut lengths = [(0, 0); 16];
        for len in of_symbols.iter().filter(|len| **len > 0) {
            lengths[*len].1 += 1;
        }
        let used = || (1..16).filter(|len| lengths[*len].1 > 0);
        let (min, max) = (used().next().unwrap_or(0), used().next_back().unwrap_or(0));
        let mut code = 0;
        for (first, count) in &mut lengths[..=max] {
            code <<= 1;
            *first = code;
            code += *count;
        }
        if max > 0 && code != 1 << max && !(code == 1 && max == 1) {
            return None;
        }
        let mut symbols: Vec<_> = (0..of_symbols.len())
            .filter(|s| of_symbols[*s] > 0)
            .collect();
        symbols.sort_by_key(|symbol| of_symbols[*symbol]);
        Some(Self {
            min: u32::try_from(min).ok()?,
            lengths,
            symbols,
        })
    }

    fn fixed() -> Self {
        let mut lengths = [8; 288];
        lengths[144..256].fill(9);
        lengths[256..280].fill(7);
        // These codes are complete.
        Self::new(&lengths).unwrap_or(Self {
            min: 0,
            lengths: [(0, 0); 16],
            symbols: vec![],
        })
    }

    /// The symbol whose code the bits start with, and the length of the code.
    fn find(&self, mut bits: u32) -> Option<(usize, u32)> {
        let mut code = 0;
        let mut before = 0;
        for (len, (first, count)) in (1..).zip(&self.lengths[1..]) {
            code = code << 1 | (bits & 1) as usize;
            bits >>= 1;
            if (*first..first + count).contains(&code) {
                return Some((self.symbols[before + code - first], len));
            }
            before += count;
        }
        None
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use base64::Engine as _;

    use super::*;

    #[derive(serde::Deserialize)]
    struct Case {
        packed: String,
        limit: usize,
        error: Option<String>,
        size: usize,
        checksum: u32,
    }

    #[test]
    fn stores_packed_code_as_gaia_does() {
        let fixtures = include_str!("../../testdata/stored_code.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }

    #[test]
    fn unpacks_as_go_does() {
        let cases = include_str!("../../testdata/packed.json");
        let cases: Vec<Case> = serde_json::from_str(cases).unwrap();
        assert!(cases.len() > 4000);
        for case in cases {
            let packed = base64::engine::general_purpose::STANDARD
                .decode(&case.packed)
                .unwrap();
            let error = match unpack(&packed, case.limit) {
                Ok(code) => {
                    let mut checksum = flate2::Crc::new();
                    checksum.update(&code);
                    assert_eq!((code.len(), checksum.sum()), (case.size, case.checksum));
                    None
                }
                Err(Failure::TooLarge) => Some(format!("max {} bytes: exceeds limit", case.limit)),
                Err(Failure::Reader(log)) => Some(log),
            };
            assert_eq!(error, case.error, "{}", case.packed);
        }
    }
}
