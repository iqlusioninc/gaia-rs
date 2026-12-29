//! Messages in JSON, which the account's controller can choose for a channel.
//!
//! Go reads them with gogoproto's `jsonpb`, writes what it understood in JSON
//! again and refuses the messages if that is not the same. So only the way in
//! which Go writes them is good. But reading others can panic, which is another
//! result than an error, so this reads everything that Go does.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use celestia_proto::extension::RegisteredType;
use cosmos_sdk_json::compact;
use cosmos_sdk_types::time;
use gojson::{Kind, Value};
use math::{Int, LegacyDec};
use prost::encoding::{WireType, encode_key, encode_varint};
use protobuf_wkt::Timestamp;
use serde::Deserialize;

/// How messages can not be read.
#[derive(Debug, PartialEq)]
pub(crate) enum Fail {
    Error(String),
    Panic(String),
}

type Result<T> = std::result::Result<T, Fail>;

fn fail<T>(log: impl Into<String>) -> Result<T> {
    Err(Fail::Error(log.into()))
}

/// The message types that Gaia knows, from `json_types_test.go`.
#[derive(Deserialize)]
struct Types {
    /// By type URL, which is the message's name after a `/`.
    urls: BTreeMap<String, Registered>,
    messages: BTreeMap<String, Vec<Field>>,
    enums: BTreeMap<String, BTreeMap<String, i32>>,
}

#[derive(Deserialize)]
struct Registered {
    #[serde(default)]
    interfaces: Vec<String>,
    /// For those of the removed interchain security.
    #[serde(default)]
    ignores_bytes: bool,
    #[serde(default)]
    unpacks_interfaces: bool,
}

/// Gaia's interface registry.
pub(crate) fn registry() -> Vec<RegisteredType> {
    let types = TYPES.urls.iter();
    types
        .map(|(type_url, registered)| RegisteredType {
            type_url: type_url.clone(),
            interfaces: registered.interfaces.clone(),
            ignores_bytes: registered.ignores_bytes,
            unpacks_interfaces: registered.unpacks_interfaces,
        })
        .collect()
}

pub(super) fn is_registered(type_url: &str) -> bool {
    TYPES.urls.contains_key(type_url)
}

/// Whether it is registered as an `sdk.Msg`.
pub(super) fn is_message(type_url: &str) -> bool {
    let is_message = |interface: &String| interface == "cosmos.base.v1beta1.Msg";
    let registered = TYPES.urls.get(type_url);
    registered.is_some_and(|registered| registered.interfaces.iter().any(is_message))
}

#[derive(Deserialize)]
struct Field {
    name: String,
    /// The second name, if there is one.
    #[serde(default)]
    json_name: String,
    #[serde(default)]
    number: u32,
    #[serde(default, rename = "enum")]
    enumeration: String,
    shape: Shape,
    /// For a oneof.
    #[serde(default)]
    members: Vec<Field>,
}

/// A field's type in Go.
#[derive(Deserialize)]
#[serde(try_from = "String")]
enum Shape {
    Pointer(Box<Shape>),
    List(Box<Shape>),
    Message(String),
    Any,
    Time,
    Duration,
    Bytes,
    /// JSON in bytes, for a contract.
    Raw,
    /// Bytes in hexadecimal.
    Hex,
    /// wasmd's enumeration, with its own names.
    AccessType,
    Int,
    Dec,
    /// A key of the curve P-256.
    P256,
    Bool,
    Int32,
    Int64,
    Uint32,
    Uint64,
    String,
    OneOf,
}

impl TryFrom<String> for Shape {
    type Error = String;

    fn try_from(text: String) -> std::result::Result<Self, String> {
        let inner = |text: &str| Self::try_from(text.to_owned()).map(Box::new);
        if let Some(text) = text.strip_prefix("* ") {
            return inner(text).map(Self::Pointer);
        }
        if let Some(text) = text.strip_prefix("[ ") {
            return inner(text).map(Self::List);
        }
        if let Some(name) = text.strip_prefix("M:") {
            return Ok(Self::Message(name.to_owned()));
        }
        Ok(match text.as_str() {
            "Any" => Self::Any,
            "Time" => Self::Time,
            "Duration" => Self::Duration,
            "bytes" => Self::Bytes,
            "J:types.RawContractMessage" => Self::Raw,
            "J:bytes.HexBytes" => Self::Hex,
            "AccessType" => Self::AccessType,
            "C:math.Int" => Self::Int,
            "C:math.LegacyDec" => Self::Dec,
            "C:secp256r1.ecdsaPK" => Self::P256,
            "bool" => Self::Bool,
            "int32" => Self::Int32,
            "int64" => Self::Int64,
            "uint32" => Self::Uint32,
            "uint64" => Self::Uint64,
            "string" => Self::String,
            "I" => Self::OneOf,
            _ => return Err(format!("unknown type {text}")),
        })
    }
}

#[expect(clippy::expect_used, reason = "the tests read this file as well")]
static TYPES: LazyLock<Types> = LazyLock::new(|| {
    let types = include_str!("../../testdata/json_types.json");
    serde_json::from_str(types).expect("the file is a list of types")
});

/// A value as it is in the encoded message.
enum Wire {
    /// A nil pointer.
    Nil,
    Number(u64),
    Bytes(Vec<u8>),
    Numbers(Vec<u64>),
    List(Vec<Vec<u8>>),
}

/// A value, and how Go writes it after encoding and decoding it.
struct Read {
    wire: Wire,
    json: Vec<u8>,
}

impl Read {
    fn bytes(wire: Vec<u8>, json: impl Into<Vec<u8>>) -> Self {
        Self {
            wire: Wire::Bytes(wire),
            json: json.into(),
        }
    }

    fn number(number: u64, json: String) -> Self {
        Self {
            wire: Wire::Number(number),
            json: json.into_bytes(),
        }
    }

    fn nil() -> Self {
        Self {
            wire: Wire::Nil,
            json: b"null".to_vec(),
        }
    }
}

type Members<'v> = BTreeMap<&'v str, &'v Value>;

/// The type and the encoded value of each message, and how Go writes them all.
/// A message can be `null`.
type Messages = (Vec<Option<(String, Vec<u8>)>>, Vec<u8>);

/// `ProtoCodec.UnmarshalJSON` for `CosmosTx`, without `UnpackInterfaces`.
pub(crate) fn read_messages(data: &[u8]) -> Result<Messages> {
    gojson::on_large_stack(data.len(), || {
        let all = gojson::parse_first(data).map_err(Fail::Error)?;
        let mut members = members(&all)?;
        let mut messages = vec![];
        let mut json = b"{\"messages\":[".to_vec();
        let reader = Reader { source: data };
        match members.remove("messages").map(|value| &value.kind) {
            None | Some(Kind::Null) => {}
            Some(Kind::Array(items)) => {
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        json.push(b',');
                    }
                    if matches!(item.kind, Kind::Null) {
                        json.extend(b"null");
                        messages.push(None);
                        continue;
                    }
                    let (url, value, text) = reader.any(item)?;
                    json.extend(text);
                    messages.push(Some((url, value)));
                }
            }
            Some(other) => return fail(mismatch(other, "[]json.RawMessage")),
        }
        json.extend(b"]}");
        no_others(&members)?;
        Ok((messages, json))
    })
}

/// `equalJSON`, or what keeps Go from reading them.
pub(crate) fn is_equal(a: &[u8], b: &[u8]) -> std::result::Result<bool, String> {
    gojson::on_large_stack(a.len().max(b.len()), || {
        let (a, b) = (gojson::parse(a)?, gojson::parse(b)?);
        for value in [&a, &b] {
            let is_readable = value.all(|value| match &value.kind {
                Kind::Number(number) => number.parse::<f64>().is_ok_and(f64::is_finite),
                _ => true,
            });
            if !is_readable {
                return Err("json: cannot unmarshal number into Go value of type float64".into());
            }
        }
        Ok(same(&a, &b))
    })
}

fn same(a: &Value, b: &Value) -> bool {
    match (&a.kind, &b.kind) {
        (Kind::Null, Kind::Null) => true,
        (Kind::Bool(a), Kind::Bool(b)) => a == b,
        (Kind::Number(a), Kind::Number(b)) => a.parse::<f64>().ok() == b.parse::<f64>().ok(),
        (Kind::String(a), Kind::String(b)) => a == b,
        (Kind::Array(a), Kind::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Kind::Object(a), Kind::Object(b)) => {
            let last = |all: &'_ [(String, Value)]| -> BTreeMap<String, usize> {
                let names = all.iter().enumerate();
                names.map(|(i, (name, _))| (name.clone(), i)).collect()
            };
            let (left, right) = (last(a), last(b));
            left.len() == right.len()
                && left.iter().all(|(name, &i)| {
                    let other = right.get(name);
                    other.is_some_and(|&other| same(&a[i].1, &b[other].1))
                })
        }
        _ => false,
    }
}

fn mismatch(kind: &Kind, target: &str) -> String {
    let kind = kind.type_name();
    format!("json: cannot unmarshal {kind} into Go value of type {target}")
}

/// An object's members. The last one counts if a name is there twice.
fn members(value: &Value) -> Result<Members<'_>> {
    match &value.kind {
        Kind::Null => Ok(Members::new()),
        Kind::Object(all) => Ok(all.iter().map(|(k, v)| (k.as_str(), v)).collect()),
        other => fail(mismatch(other, "map[string]json.RawMessage")),
    }
}

fn no_others(members: &Members<'_>) -> Result<()> {
    match members.keys().next() {
        Some(name) => fail(format!("unknown field {name:?}")),
        None => Ok(()),
    }
}

/// A string's text, which is empty for `null`.
fn text(value: &Value) -> Result<&str> {
    match &value.kind {
        Kind::Null => Ok(""),
        Kind::String(text) => Ok(text),
        other => fail(mismatch(other, "string")),
    }
}

fn quoted(text: &str) -> Vec<u8> {
    serde_json::Value::from(text).to_string().into_bytes()
}

/// Encoded seconds and nanoseconds.
fn encoded_time(seconds: i64, nanos: i32) -> Vec<u8> {
    let timestamp = Timestamp { seconds, nanos };
    prost::Message::encode_to_vec(&timestamp)
}

fn time_read(seconds: i64, nanos: i32) -> Result<Read> {
    let text = time::format_json_timestamp(seconds, nanos)
        .ok_or_else(|| Fail::Error("bad Timestamp".to_owned()))?;
    Ok(Read::bytes(encoded_time(seconds, nanos), quoted(&text)))
}

fn duration_read(all: i64) -> Result<Read> {
    let seconds = all / 1_000_000_000;
    let nanos =
        i32::try_from(all % 1_000_000_000).map_err(|_| Fail::Error("bad Duration".to_owned()))?;
    let text = time::format_json_duration(seconds, nanos)
        .ok_or_else(|| Fail::Error("bad Duration".to_owned()))?;
    Ok(Read::bytes(encoded_time(seconds, nanos), quoted(&text)))
}

const ACCESS_TYPES: [(&str, u64); 3] = [("Nobody", 1), ("Everybody", 3), ("AnyOfAddresses", 4)];

const NIL: &str = "runtime error: invalid memory address or nil pointer dereference";

struct Reader<'s> {
    source: &'s [u8],
}

impl<'s> Reader<'s> {
    fn raw(&self, value: &Value) -> &'s [u8] {
        &self.source[value.span.clone()]
    }

    /// An `Any`: its type, its value and how Go writes it.
    fn any(&self, value: &Value) -> Result<(String, Vec<u8>, Vec<u8>)> {
        let mut members = members(value)?;
        let url = match members.remove("@type").map(|url| &url.kind) {
            None | Some(Kind::Null) => return fail("Any JSON doesn't have '@type'"),
            Some(Kind::String(url)) => url.clone(),
            Some(_) => return fail("can't unmarshal Any's '@type'"),
        };
        let Some(registered) = TYPES.urls.get(&url) else {
            return fail(format!("unable to resolve type URL {url}"));
        };
        let mut json = b"{\"@type\":".to_vec();
        json.extend(quoted(&url));
        if registered.ignores_bytes {
            json.push(b'}');
            return Ok((url, vec![], json));
        }
        let mut has_nil = false;
        let (bytes, fields) = self.message(url.trim_start_matches('/'), members, &mut has_nil)?;
        if has_nil {
            return Err(Fail::Panic(NIL.to_owned()));
        }
        if !fields.is_empty() {
            json.push(b',');
            json.extend(fields);
        }
        json.push(b'}');
        Ok((url, bytes, json))
    }

    /// A message's encoding, and its fields as Go writes them. `has_nil` tells
    /// that Go panics when it encodes this.
    fn message(
        &self,
        name: &str,
        mut members: Members<'_>,
        has_nil: &mut bool,
    ) -> Result<(Vec<u8>, Vec<u8>)> {
        let mut encoded: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
        let mut written = vec![];
        let mut oneofs = vec![];
        for field in &TYPES.messages[name] {
            if matches!(field.shape, Shape::OneOf) {
                // Go reads these after the others.
                oneofs.push((written.len(), field));
                written.push(None);
                // It would take the interface's own name, but only `null`.
                if let Some(value) = members.remove(field.name.as_str())
                    && !matches!(value.kind, Kind::Null)
                {
                    return fail(mismatch(&value.kind, "interface"));
                }
                continue;
            }
            let read = match take(&mut members, field) {
                Some(value) => self.value(&field.shape, field, value, has_nil)?,
                None => self.zero(&field.shape, has_nil)?,
            };
            let is_plain = matches!(
                field.shape,
                Shape::String | Shape::Bytes | Shape::Raw | Shape::Hex
            );
            let is_empty = match &read.wire {
                Wire::Number(number) => *number == 0,
                Wire::Bytes(bytes) => is_plain && bytes.is_empty(),
                _ => false,
            };
            let json = match field.shape {
                // Empty bytes are not in the encoding, and so nil afterwards.
                Shape::Bytes if is_empty => b"null".to_vec(),
                _ => read.json,
            };
            if !is_empty {
                encoded.insert(field.number, encode(field.number, read.wire));
            }
            written.push(Some((field.name.as_str(), json)));
        }
        for (at, oneof) in oneofs {
            for member in &oneof.members {
                let Some(value) = take(&mut members, member) else {
                    continue;
                };
                let mut is_nil = false;
                let read = self.value(&member.shape, member, value, &mut is_nil)?;
                *has_nil |= is_nil;
                for other in &oneof.members {
                    encoded.remove(&other.number);
                }
                written[at] = match read.wire {
                    Wire::Nil => None,
                    wire => {
                        encoded.insert(member.number, encode(member.number, wire));
                        Some((member.name.as_str(), read.json))
                    }
                };
            }
        }
        no_others(&members)?;
        let mut json = vec![];
        for (name, value) in written.into_iter().flatten() {
            if !json.is_empty() {
                json.push(b',');
            }
            json.extend(format!("\"{name}\":").bytes());
            json.extend(value);
        }
        Ok((encoded.into_values().flatten().collect(), json))
    }

    /// `unmarshalValue`.
    fn value(
        &self,
        shape: &Shape,
        field: &Field,
        value: &Value,
        has_nil: &mut bool,
    ) -> Result<Read> {
        let is_null = matches!(value.kind, Kind::Null);
        let raw = self.raw(value);
        Ok(match shape {
            Shape::Pointer(_) if is_null => Read::nil(),
            Shape::Pointer(inner) => self.value(inner, field, value, has_nil)?,
            Shape::Any => {
                let (url, bytes, json) = self.any(value)?;
                let any = celestia_proto::Any {
                    type_url: url,
                    value: bytes,
                };
                Read::bytes(prost::Message::encode_to_vec(&any), json)
            }
            Shape::Time => {
                let parsed = time::parse_rfc3339_nano(text(value)?.as_bytes());
                // The years 1 to 9999
                match parsed {
                    Some((seconds, nanos)) if time::validate_timestamp(seconds, nanos).is_ok() => {
                        time_read(seconds, nanos)?
                    }
                    _ => return fail("bad Timestamp"),
                }
            }
            Shape::Duration => {
                duration_read(time::parse_duration(text(value)?).map_err(Fail::Error)?)?
            }
            Shape::AccessType => {
                let Kind::String(name) = &value.kind else {
                    return fail(mismatch(&value.kind, "types.AccessType"));
                };
                let known = ACCESS_TYPES.iter().find(|(known, _)| known == name);
                let (name, number) = known.unwrap_or(&("Unspecified", 0));
                Read::number(*number, format!("\"{name}\""))
            }
            Shape::Int32 if !field.enumeration.is_empty() && raw.starts_with(b"\"") => {
                let name = &raw[1..raw.len() - 1];
                let names = &TYPES.enums[&field.enumeration];
                let found = names.iter().find(|(known, _)| known.as_bytes() == name);
                let Some((_, &number)) = found else {
                    return fail(format!("unknown value for enum {}", field.enumeration));
                };
                self.enumeration(field, number)
            }
            Shape::Int => {
                text(value)?;
                let int = Int::from_json(raw).map_err(|e| Fail::Error(e.to_string()))?;
                Read::bytes(int.marshal(), int.to_json())
            }
            Shape::Dec => {
                text(value)?;
                let dec = LegacyDec::from_json(raw).map_err(|e| Fail::Error(e.to_string()))?;
                Read::bytes(dec.marshal(), dec.to_json())
            }
            Shape::P256 => p256_key(raw)?,
            Shape::Message(name) => {
                let (bytes, fields) = self.message(name, members(value)?, has_nil)?;
                Read::bytes(bytes, [b"{", fields.as_slice(), b"}"].concat())
            }
            Shape::Raw => {
                let bytes = compact(raw);
                Read::bytes(bytes.clone(), bytes)
            }
            Shape::Hex => {
                let digits = raw
                    .strip_prefix(b"\"")
                    .and_then(|raw| raw.strip_suffix(b"\""));
                let Some(bytes) = digits.and_then(|digits| hex::decode(digits).ok()) else {
                    return fail("invalid hex string");
                };
                let json = format!("\"{}\"", hex::encode_upper(&bytes));
                Read::bytes(bytes, json)
            }
            Shape::Bytes => match gojson::bytes_value(value).map_err(Fail::Error)? {
                Some(bytes) => {
                    let json = format!("\"{}\"", BASE64.encode(&bytes));
                    Read::bytes(bytes, json)
                }
                None => self.zero(shape, has_nil)?,
            },
            Shape::List(inner) => {
                let items = match &value.kind {
                    Kind::Null => return self.zero(shape, has_nil),
                    Kind::Array(items) => items,
                    other => return fail(mismatch(other, "[]json.RawMessage")),
                };
                let mut all = Vec::with_capacity(items.len());
                for item in items {
                    let read = self.value(inner, field, item, has_nil)?;
                    if matches!(read.wire, Wire::Nil) {
                        *has_nil |= self.is_read_from_nil(inner);
                    }
                    all.push(read);
                }
                list(inner, all)
            }
            Shape::OneOf => return fail("a oneof is no value"),
            _ if is_null => self.zero(shape, has_nil)?,
            Shape::String => {
                let text = text(value)?;
                Read::bytes(text.as_bytes().to_vec(), quoted(text))
            }
            Shape::Bool => {
                let Kind::Bool(is_true) = value.kind else {
                    return fail(mismatch(&value.kind, "bool"));
                };
                Read::number(is_true.into(), is_true.to_string())
            }
            Shape::Int32 | Shape::Int64 | Shape::Uint32 | Shape::Uint64 => {
                self.integer(shape, field, value)?
            }
        })
    }

    /// An integer, which can also be in a string.
    fn integer(&self, shape: &Shape, field: &Field, value: &Value) -> Result<Read> {
        let raw = self.raw(value);
        let unquoted;
        let value = if raw.starts_with(b"\"") {
            unquoted = gojson::parse(&raw[1..raw.len() - 1]).map_err(Fail::Error)?;
            &unquoted
        } else {
            value
        };
        let number = match &value.kind {
            Kind::Null => return self.zero(shape, &mut false),
            Kind::Number(number) => number,
            other => return fail(mismatch(other, "integer")),
        };
        let wrong = || Fail::Error(format!("json: cannot unmarshal number {number}"));
        Ok(match shape {
            Shape::Int32 => self.enumeration(field, number.parse().map_err(|_| wrong())?),
            Shape::Int64 => {
                let number: i64 = number.parse().map_err(|_| wrong())?;
                Read::number(number.cast_unsigned(), format!("\"{number}\""))
            }
            Shape::Uint32 => {
                let number: u32 = number.parse().map_err(|_| wrong())?;
                Read::number(number.into(), number.to_string())
            }
            _ => {
                let number: u64 = number.parse().map_err(|_| wrong())?;
                Read::number(number, format!("\"{number}\""))
            }
        })
    }

    /// An `int32`, with its name if it is one of an enumeration.
    #[expect(clippy::unused_self, reason = "like the others")]
    fn enumeration(&self, field: &Field, number: i32) -> Read {
        let names = TYPES.enums.get(&field.enumeration);
        let name = names.and_then(|names| names.iter().find(|(_, known)| **known == number));
        let json = match name {
            Some((name, _)) => format!("\"{name}\""),
            None => number.to_string(),
        };
        Read::number(i64::from(number).cast_unsigned(), json)
    }

    /// What Go has for a field that is not there.
    fn zero(&self, shape: &Shape, has_nil: &mut bool) -> Result<Read> {
        Ok(match shape {
            Shape::Pointer(_) | Shape::OneOf => Read::nil(),
            Shape::List(inner) => list(inner, vec![]),
            Shape::Message(name) => {
                let (bytes, fields) = self.message(name, Members::new(), has_nil)?;
                Read::bytes(bytes, [b"{", fields.as_slice(), b"}"].concat())
            }
            Shape::Any => Read::bytes(vec![], ""),
            Shape::Time => time_read(time::GO_ZERO_UNIX_SECONDS, 0)?,
            Shape::Duration => duration_read(0)?,
            Shape::Bytes | Shape::Raw => Read::bytes(vec![], "null"),
            Shape::Hex | Shape::String => Read::bytes(vec![], "\"\""),
            Shape::AccessType => Read::number(0, "\"Unspecified\"".into()),
            Shape::Int => Read::bytes(b"0".to_vec(), "\"0\""),
            Shape::Dec => Read::bytes(b"0".to_vec(), "\"0.000000000000000000\""),
            Shape::P256 => Read::bytes(vec![], "\"\""),
            Shape::Bool => Read::number(0, "false".into()),
            Shape::Int32 | Shape::Uint32 => Read::number(0, "0".into()),
            Shape::Int64 | Shape::Uint64 => Read::number(0, "\"0\"".into()),
        })
    }

    /// Whether encoding a nil pointer in a list panics. It does not for a
    /// message without fields.
    #[expect(clippy::unused_self, reason = "like the others")]
    fn is_read_from_nil(&self, shape: &Shape) -> bool {
        match shape {
            Shape::Pointer(inner) => match &**inner {
                Shape::Message(name) => !TYPES.messages[name].is_empty(),
                _ => true,
            },
            _ => false,
        }
    }
}

/// `consumeField`: a field has two names, of which the second one counts.
fn take<'v>(members: &mut Members<'v>, field: &Field) -> Option<&'v Value> {
    let first = members.remove(field.name.as_str());
    if field.json_name.is_empty() {
        return first;
    }
    members.remove(field.json_name.as_str()).or(first)
}

fn p256_key(raw: &[u8]) -> Result<Read> {
    // Go takes the quotes for granted.
    let Some(text) = raw.get(1..raw.len().saturating_sub(1)) else {
        let log = "runtime error: slice bounds out of range [1:0]";
        return Err(Fail::Panic(log.to_owned()));
    };
    let Some(bytes) = gojson::decode_base64_std(text) else {
        return fail("illegal base64 data");
    };
    let mut key = vec![];
    encode_field(1, &bytes, &mut key);
    txdecode::gogo_unmarshal("cosmos.crypto.secp256r1.PubKey", &key).map_err(Fail::Error)?;
    let json = format!("\"{}\"", BASE64.encode(&bytes));
    Ok(Read::bytes(bytes, json))
}

fn list(shape: &Shape, all: Vec<Read>) -> Read {
    let mut json = b"[".to_vec();
    let mut numbers = vec![];
    let mut items = vec![];
    for (i, read) in all.into_iter().enumerate() {
        if i > 0 {
            json.push(b',');
        }
        match read.wire {
            Wire::Bytes(bytes) if bytes.is_empty() && matches!(shape, Shape::Bytes) => {
                json.extend(b"\"\"");
                items.push(bytes);
                continue;
            }
            Wire::Bytes(bytes) => items.push(bytes),
            Wire::Number(number) => numbers.push(number),
            Wire::Nil | Wire::Numbers(_) | Wire::List(_) => items.push(vec![]),
        }
        json.extend(read.json);
    }
    json.push(b']');
    let wire = if numbers.is_empty() {
        Wire::List(items)
    } else {
        Wire::Numbers(numbers)
    };
    Read { wire, json }
}

fn encode_field(number: u32, bytes: &[u8], out: &mut Vec<u8>) {
    encode_key(number, WireType::LengthDelimited, out);
    encode_varint(bytes.len() as u64, out);
    out.extend(bytes);
}

/// A field in gogoproto's encoding.
fn encode(number: u32, wire: Wire) -> Vec<u8> {
    let mut out = vec![];
    match wire {
        Wire::Nil => {}
        Wire::Number(value) => {
            encode_key(number, WireType::Varint, &mut out);
            encode_varint(value, &mut out);
        }
        Wire::Bytes(bytes) => encode_field(number, &bytes, &mut out),
        Wire::Numbers(all) => {
            let mut packed = vec![];
            for value in all {
                encode_varint(value, &mut packed);
            }
            encode_field(number, &packed, &mut out);
        }
        Wire::List(items) => {
            for item in items {
                encode_field(number, &item, &mut out);
            }
        }
    }
    out
}

#[cfg(test)]
mod time_tests {
    use super::*;

    // A local date can cross the year boundary when it is expressed in UTC.
    #[test]
    fn interchain_timestamp_calendar_uses_utc() -> Result<()> {
        let field: Field = serde_json::from_str(r#"{"name":"start","shape":"Time"}"#)
            .map_err(|e| Fail::Error(e.to_string()))?;
        let parse = |src: &[u8]| {
            let reader = Reader { source: src };
            let value = gojson::parse(src).map_err(Fail::Error)?;
            reader.value(&field.shape, &field, &value, &mut false)
        };
        for raw in [
            r#""0001-01-01T00:00:00+00:01""#,
            r#""9999-12-31T23:59:59-00:01""#,
        ] {
            assert_eq!(
                parse(raw.as_bytes()).err(),
                Some(Fail::Error("bad Timestamp".to_owned()))
            );
        }
        let start = parse(br#""0001-01-01T01:00:00+01:00""#)?;
        assert_eq!(start.json, br#""0001-01-01T00:00:00Z""#);
        let end = parse(br#""9999-12-31T23:59:59.999999999Z""#)?;
        assert_eq!(end.json, br#""9999-12-31T23:59:59.999999999Z""#);
        Ok(())
    }

    #[test]
    fn interchain_time_wire_and_json() -> Result<()> {
        for (nanos, json) in [
            (0, "\"1969-12-31T23:59:59Z\""),
            (1_000_000, "\"1969-12-31T23:59:59.001Z\""),
            (120_300_000, "\"1969-12-31T23:59:59.120300Z\""),
            (10, "\"1969-12-31T23:59:59.000000010Z\""),
        ] {
            let parsed = time_read(-1, nanos)?;
            assert_eq!(parsed.json, json.as_bytes());
            let Wire::Bytes(wire) = parsed.wire else {
                return fail("expected timestamp bytes");
            };
            assert_eq!(wire, encoded_time(-1, nanos));
        }
        assert!(time_read(0, -1).is_err());
        assert!(time_read(0, 1_000_000_000).is_err());
        for (value, json) in [
            (-1_000_000, "\"-0.001s\""),
            (-2_000_000_001, "\"-2.000000001s\""),
            (i64::MIN, "\"-9223372036.854775808s\""),
        ] {
            let parsed = duration_read(value)?;
            assert_eq!(parsed.json, json.as_bytes());
            let Wire::Bytes(wire) = parsed.wire else {
                return fail("expected duration bytes");
            };
            let t = <Timestamp as prost::Message>::decode(wire.as_slice())
                .map_err(|e| Fail::Error(e.to_string()))?;
            assert_eq!(time::unix_nanos(t.seconds, t.nanos), i128::from(value));
        }
        Ok(())
    }
}
