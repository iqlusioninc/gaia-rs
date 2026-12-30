//! The encodings that a transfer over IBC v2 can have its data in, as
//! `UnmarshalPacketData` reads them.

use cosmwasm_std::{Uint256, Uint512};

use super::*;

/// `EncodingJSON`.
pub(crate) const JSON: &str = "application/json";
const PROTOBUF: &str = "application/x-protobuf";
const ABI: &str = "application/x-solidity-abi";

/// Fully qualified Go type for protobuf diagnostics.
const TYPE: &str = "types.FungibleTokenPacketData";

type Fields = [String; 5];

/// ibc-go's `ErrInvalidType`.
pub(super) fn invalid_type(log: impl AsRef<str>) -> SdkError {
    SdkError::new("ibc", 12, format!("{}: invalid type", log.as_ref()))
}

/// Reads and validates a packet's data. Also returns the amount.
pub(super) fn decode(value: &[u8], version: &str, encoding: &str) -> Result<(PacketData, Int)> {
    if version != VERSION {
        return Err(transfer_errors::invalid_version(version));
    }
    let fields = match encoding {
        JSON | "" => from_json(value),
        PROTOBUF => from_protobuf(value),
        ABI => {
            from_abi(value).map_err(|e| format!("failed to unpack data: {e}: decoding abi failed"))
        }
        _ => {
            return Err(invalid_type(format!(
                "invalid encoding provided, must be either empty or one of \
                 [\"{JSON}\", \"{PROTOBUF}\", \"{ABI}\"], got {encoding}"
            )));
        }
    };
    let fields = fields.map_err(|e| {
        invalid_type(format!(
            "cannot unmarshal ICS20-V1 transfer packet data: {e}"
        ))
    })?;
    let Some([denom, amount, sender, receiver, memo]) = fields else {
        return Err(invalid_type(
            "cannot convert proto message into FungibleTokenPacketData",
        ));
    };
    let data = PacketData {
        denom,
        amount,
        sender,
        receiver,
        memo,
    };
    let amount = validate(&data).map_err(|e| e.wrap("invalid packet data"))?;
    Ok((data, amount))
}

fn from_json(value: &[u8]) -> core::result::Result<Option<Fields>, String> {
    PacketData::decode_for(crate::ibc::HOST, value).map(|packet| {
        packet.map(|data| {
            [
                data.denom,
                data.amount,
                data.sender,
                data.receiver,
                data.memo,
            ]
        })
    })
}

/// Use the streaming decoder so ten continuation bytes count as
/// overflow immediately, as in Go's protowire.ConsumeVarint.
fn varint(bytes: &mut &[u8]) -> core::result::Result<u64, &'static str> {
    use go_compat_binary::ReadError;

    go_compat_binary::read_uvarint(|| {
        Ok::<_, core::convert::Infallible>(bytes.split_off_first().copied())
    })
    .map(|(value, _)| value)
    .map_err(|failure| match failure.error {
        ReadError::Eof | ReadError::UnexpectedEof => "unexpected EOF",
        ReadError::Overflow => "proto: variable length integer overflow",
        ReadError::Reader(never) => match never {},
    })
}

/// Protobuf without other fields: `RejectUnknownFieldsStrict` and `Unmarshal`.
fn from_protobuf(mut value: &[u8]) -> core::result::Result<Option<Fields>, String> {
    const BYTES: u64 = 2;
    let wire_type = |wire_type: u64| match wire_type {
        0 => "varint".to_owned(),
        1 => "fixed64".to_owned(),
        BYTES => "bytes".to_owned(),
        3 => "start_group".to_owned(),
        4 => "end_group".to_owned(),
        5 => "fixed32".to_owned(),
        other => format!("unknown type: {other}"),
    };
    let mut fields = Fields::default();
    while !value.is_empty() {
        let tag = varint(&mut value).map_err(|_| "invalid length")?;
        let (number, kind) = (tag >> 3, tag & 7);
        if number == 0 || number > i32::MAX.unsigned_abs().into() {
            return Err("invalid length".into());
        }
        let field = usize::try_from(number - 1).ok();
        let Some(field) = field.and_then(|index| fields.get_mut(index)) else {
            return Err(format!(
                "errUnknownField \"*{TYPE}\": {{TagNum: {number}, WireType:\"{}\"}}",
                wire_type(kind)
            ));
        };
        if kind != BYTES {
            return Err(format!(
                "Mismatched \"*{TYPE}\": {{TagNum: {number}, GotWireType: \"{}\" != \
                 WantWireType: \"bytes\"}}",
                wire_type(kind)
            ));
        }
        let text = varint(&mut value).and_then(|length| {
            let length = usize::try_from(length).ok();
            let (text, rest) = length
                .and_then(|length| value.split_at_checked(length))
                .ok_or("unexpected EOF")?;
            value = rest;
            Ok(text)
        });
        let text = text.map_err(|e| {
            format!("could not consume field value for tagNum: {number}, wireType: \"bytes\"; {e}")
        })?;
        *field = gostr::from_go_bytes(text).into_owned();
    }
    Ok(Some(fields))
}

/// The word of 32 bytes at an index, as go-ethereum's `toGoType` checks it.
fn word(bytes: &[u8], index: usize) -> core::result::Result<Uint256, String> {
    let word = bytes.get(index..).and_then(|rest| rest.first_chunk());
    let word = word.ok_or_else(|| {
        format!(
            "abi: cannot marshal in to go type: length insufficient {} require {}",
            bytes.len(),
            index + 32
        )
    })?;
    Ok(Uint256::from_be_bytes(*word))
}

/// The text that the word at an index points to: `lengthPrefixPointsTo`.
fn text(bytes: &[u8], index: usize) -> core::result::Result<String, String> {
    let size = Uint512::from(u128::try_from(bytes.len()).unwrap_or(u128::MAX));
    let start = Uint512::from(word(bytes, index)?) + Uint512::from(32_u128);
    let beyond = || {
        format!(
            "abi: cannot marshal in to go slice: offset {start} would go over slice boundary \
             (len={size})"
        )
    };
    if start > size {
        return Err(beyond());
    }
    let start_index: usize = start.to_string().parse().map_err(|_| beyond())?;
    let length = Uint512::from(word(bytes, start_index - 32)?);
    let end = start + length;
    if end > Uint512::from(i64::MAX.unsigned_abs()) {
        return Err(format!("abi: length larger than int64: {end}"));
    }
    let insufficient =
        || format!("abi: cannot marshal in to go type: length insufficient {size} require {end}");
    let end_index: usize = end.to_string().parse().map_err(|_| insufficient())?;
    let text = bytes.get(start_index..end_index);
    Ok(gostr::from_go_bytes(text.ok_or_else(insufficient)?).into_owned())
}

/// Solidity's encoding of a struct, in which the amount is the fourth field.
fn from_abi(value: &[u8]) -> core::result::Result<Option<Fields>, String> {
    let offset = word(value, 0)?;
    let offset: Option<usize> = offset.to_string().parse().ok();
    let tuple = offset
        .and_then(|offset| value.get(offset..))
        .ok_or_else(|| {
            format!(
                "abi: cannot marshal in to go slice: offset {} would go over slice boundary \
                 (len={})",
                word(value, 0).unwrap_or_default(),
                value.len()
            )
        })?;
    let denom = text(tuple, 0)?;
    let sender = text(tuple, 32)?;
    let receiver = text(tuple, 64)?;
    let amount = word(tuple, 96)?.to_string();
    let memo = text(tuple, 128)?;
    Ok(Some([denom, amount, sender, receiver, memo]))
}

/// `MarshalPacketData`.
pub(super) fn encode(data: &PacketData, encoding: &str) -> Result<Vec<u8>> {
    match encoding {
        JSON => Ok(send::data_json(data)),
        PROTOBUF => Ok(to_protobuf(data)),
        ABI => to_abi(data),
        _ => Err(invalid_type(format!(
            "invalid encoding provided, must be either empty or one of \
             [\"{JSON}\", \"{PROTOBUF}\"], got {encoding}"
        ))),
    }
}

fn to_protobuf(data: &PacketData) -> Vec<u8> {
    let mut bytes = vec![];
    let fields = [
        &data.denom,
        &data.amount,
        &data.sender,
        &data.receiver,
        &data.memo,
    ];
    for (field, number) in fields.into_iter().zip(1..) {
        if !field.is_empty() {
            let field = gostr::to_go_bytes(field).into_owned();
            prost::encoding::bytes::encode(number, &field, &mut bytes);
        }
    }
    bytes
}

fn to_abi(data: &PacketData) -> Result<Vec<u8>> {
    let amount: Uint256 = data.amount.parse().map_err(|_| {
        let log = format!(
            "failed to parse amount: {}: encoding abi failed",
            data.amount
        );
        SdkError::new("transfer", 14, log)
    })?;
    let word = |n: usize| {
        let mut word = [0; 32];
        word[24..].copy_from_slice(&(n as u64).to_be_bytes());
        word
    };
    let mut offsets = vec![];
    let mut tail = vec![];
    for text in [&data.denom, &data.sender, &data.receiver, &data.memo] {
        let text = gostr::to_go_bytes(text);
        offsets.push(word(5 * 32 + tail.len()));
        tail.extend(word(text.len()));
        tail.extend_from_slice(&text);
        tail.resize(tail.len().next_multiple_of(32), 0);
    }
    offsets.insert(3, amount.to_be_bytes());
    Ok([word(32).to_vec(), offsets.concat(), tail].concat())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use super::*;

    #[test]
    fn all_encodings_have_the_same_data() {
        let expected = PacketData {
            denom: "uatom".into(),
            amount: "42".into(),
            sender: "alice".into(),
            receiver: "bob".into(),
            memo: String::new(),
        };
        let json = br#"{"denom":"uatom","AMOUNT":"42","\u017fender":"alice","receiver":"bob"}"#;
        let protobuf = b"\x0a\x05uatom\x12\x0242\x1a\x05alice\x22\x03bob";
        let abi = to_abi(&expected).unwrap();
        assert_eq!(encode(&expected, PROTOBUF).unwrap(), protobuf);
        encode(&expected, "").unwrap_err();
        for (value, encoding) in [(&json[..], JSON), (protobuf, PROTOBUF), (&abi, ABI)] {
            let (data, amount) = decode(value, VERSION, encoding).unwrap();
            assert_eq!(data, expected, "{encoding}");
            assert_eq!(amount.to_string(), "42");
        }
    }

    /// v10 preserves field order and emits a JSON escape per invalid Go byte.
    #[test]
    fn json_omits_empty_memo_and_preserves_go_byte_boundaries() {
        let data = PacketData {
            denom: "uatom".into(),
            amount: "1".into(),
            sender: "alice".into(),
            receiver: gostr::from_go_bytes(b"a\xff<").into_owned(),
            memo: String::new(),
        };
        let expected =
            br#"{"denom":"uatom","amount":"1","sender":"alice","receiver":"a\ufffd\u003c"}"#;
        assert_eq!(encode(&data, JSON).unwrap(), expected);
    }

    #[test]
    fn protobuf_lengths_follow_the_tenth_byte_boundary() {
        // ibc-go v10.7.0 accepts a non-minimal denom length, memo length
        // or denom tag, then validates the same transfer packet.
        for bytes in [
            b"\x0a\x85\x00uatom\x12\x011\x1a\x01s\x22\x01r\x2a\x01m",
            b"\x0a\x05uatom\x12\x011\x1a\x01s\x22\x01r\x2a\x81\x00m",
            b"\x8a\x00\x05uatom\x12\x011\x1a\x01s\x22\x01r\x2a\x01m",
        ] {
            let (data, amount) = decode(bytes, VERSION, PROTOBUF).unwrap();
            assert_eq!(data.denom, "uatom");
            assert_eq!(amount.to_string(), "1");
            assert_eq!(data.sender, "s");
            assert_eq!(data.receiver, "r");
            assert_eq!(data.memo, "m");
        }

        // A tag failure and a length failure have different SDK context.
        assert_eq!(from_protobuf(&[0x80; 10]).unwrap_err(), "invalid length");
        let context = r#"could not consume field value for tagNum: 1, wireType: "bytes"; "#;
        for (width, last, error) in [
            (0, 0, "unexpected EOF"),
            (9, 0x80, "unexpected EOF"),
            (10, 0x80, "proto: variable length integer overflow"),
            (10, 0x02, "proto: variable length integer overflow"),
        ] {
            let mut input = vec![0x0a];
            if width > 0 {
                input.resize(width, 0x80);
                input.push(last);
            }
            assert_eq!(
                from_protobuf(&input).unwrap_err(),
                format!("{context}{error}")
            );
        }
    }

    #[test]
    fn cut_data_is_an_error() {
        let abi = to_abi(&PacketData {
            denom: "uatom".into(),
            amount: "42".into(),
            sender: "alice".into(),
            receiver: "bob".into(),
            memo: "memo".into(),
        });
        let abi = abi.unwrap();
        for length in 0..abi.len() - 28 {
            assert!(from_abi(&abi[..length]).is_err(), "{length}");
        }
        from_abi(&abi[..abi.len() - 28]).unwrap();
        assert!(from_abi(&[0xff; 512]).is_err());
        assert!(from_protobuf(b"\x0a\x06uatom").is_err());
        assert!(from_protobuf(b"\x32\x00").is_err());
    }
}
