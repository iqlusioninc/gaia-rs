//! Reads JSON into structs as Go's `encoding/json` does, with its errors. They
//! can matter: a contract is told why its query could not be read.
//!
//! Go finds a field also if its name has other cases, ignores what it does not
//! know, and takes `null` for almost everything. If a name is there more than
//! once, it reads one value into the other.

use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use cosmwasm_std::Binary;
use gojson::{Kind, Value};
use math::Int;
use serde::Deserialize;
use serde::de::DeserializeOwned;

/// A type in Go.
#[derive(Clone, Copy)]
pub(crate) enum Type {
    String,
    /// `[]byte`
    Bytes,
    Bool,
    Uint32,
    Uint64,
    /// With the option `string`.
    QuotedUint64,
    /// `json.RawMessage`, which is given back like bytes.
    Raw,
    /// `math.Int`
    Int,
    /// An enumeration that takes these texts only, and its name in errors.
    OneOf(&'static str, &'static [&'static str]),
    Struct(&'static Struct),
    /// A struct with a method that reads it on its own and then checks it.
    Checked(&'static Struct, Check),
    Pointer(&'static Type),
    List(&'static Type),
    /// wasmvm's `Array`, whose method reads a new list each time.
    Array(&'static Type),
}

type Check = fn(&mut serde_json::Value) -> Result<()>;

pub(crate) struct Struct {
    /// With its package. An anonymous one has no fields.
    pub(crate) name: &'static str,
    pub(crate) fields: Fields,
}

type Fields = &'static [(&'static str, Type)];

/// Why something cannot be read.
#[derive(Debug, PartialEq)]
pub(crate) enum Fail {
    Error(Error),
    Panic(&'static str),
}

#[derive(Debug, PartialEq)]
pub(crate) enum Error {
    Text(String),
    /// `UnmarshalTypeError`
    Type {
        /// What is there, and what should be.
        value: String,
        kind: String,
        /// Where: the struct, and the fields.
        name: &'static str,
        path: Vec<&'static str>,
    },
}

impl From<String> for Error {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (value, kind, name, path) = match self {
            Self::Text(text) => return f.write_str(text),
            Self::Type {
                value,
                kind,
                name,
                path,
            } => (value, kind, name, path),
        };
        write!(f, "json: cannot unmarshal {value} into Go ")?;
        if name.is_empty() && path.is_empty() {
            write!(f, "value of type {kind}")
        } else {
            write!(f, "struct field {name}.{} of type {kind}", path.join("."))
        }
    }
}

pub(crate) type Result<T> = std::result::Result<T, Fail>;

impl Fail {
    pub(crate) fn into_text(self) -> String {
        match self {
            Self::Error(error) => error.to_string(),
            Self::Panic(text) => text.into(),
        }
    }
}

/// The type of a pointer to a struct: its name, and its fields.
macro_rules! object {
    ($name:literal $(, $field:literal: $kind:expr)* $(,)?) => {
        $crate::go_json::Type::Pointer(&$crate::go_json::Type::Struct(
            &$crate::go_json::Struct {
                name: $name,
                fields: &[$(($field, $kind)),*],
            },
        ))
    };
}
pub(crate) use object;

/// A Rust type for what [`read`] gives back for a Go type.
pub(crate) trait Go: DeserializeOwned {
    const TYPE: Type;
}

macro_rules! types {
    ($($name:ty: $kind:expr,)*) => {
        $(impl Go for $name {
            const TYPE: Type = $kind;
        })*
    };
}

types! {
    String: Type::String,
    bool: Type::Bool,
    u32: Type::Uint32,
    u64: Type::Uint64,
    Bytes: Type::Bytes,
    Raw: Type::Raw,
    QuotedU64: Type::QuotedUint64,
    Amount: Type::Int,
}

/// Bytes, if they are not nil.
#[derive(Deserialize)]
pub(crate) struct Bytes(pub(crate) Option<Binary>);

impl Bytes {
    pub(crate) fn into_vec(self) -> Vec<u8> {
        self.0.unwrap_or_default().into()
    }
}

/// Some JSON, if it is there.
#[derive(Deserialize)]
pub(crate) struct Raw(pub(crate) Option<Binary>);

#[derive(Deserialize)]
pub(crate) struct QuotedU64(pub(crate) u64);

/// A `math.Int` in decimal, if it is not nil.
#[derive(Deserialize)]
pub(crate) struct Amount(pub(crate) Option<String>);

/// A plain Go slice, unlike `Vec` for wasmvm's `Array`.
#[derive(Deserialize)]
#[serde(bound = "T: Go")]
pub(crate) struct List<T: Go>(pub(crate) Vec<T>);

impl<T: Go> Go for List<T> {
    const TYPE: Type = Type::List(&T::TYPE);
}

impl<T: Go> Go for Vec<T> {
    const TYPE: Type = Type::Array(&T::TYPE);
}

impl<T: Go> Go for Option<T> {
    const TYPE: Type = Type::Pointer(&T::TYPE);
}

/// Structs like in Go, with their names there. After `checked by` is what Go's
/// method checks.
macro_rules! structs {
    ($(
        $(#[$meta:meta])*
        $name:ident = $go:literal $(checked by $check:path)? {
            $($(#[$field_meta:meta])* $field:ident $(= $json:literal)?: $kind:ty,)*
        }
    )*) => {
        $(
            $(#[$meta])*
            #[derive(serde::Deserialize)]
            pub(crate) struct $name {
                $(
                    $(#[$field_meta])*
                    $(#[serde(rename = $json)])?
                    pub(crate) $field: $kind,
                )*
            }

            impl $crate::go_json::Go for $name {
                const TYPE: $crate::go_json::Type = $crate::go_json::structs!(
                    @type
                    &$crate::go_json::Struct {
                        name: $go,
                        fields: &[$((
                            $crate::go_json::structs!(@name $field $($json)?),
                            <$kind as $crate::go_json::Go>::TYPE,
                        )),*],
                    }
                    $(, $check)?
                );
            }
        )*
    };
    (@type $of:expr) => { $crate::go_json::Type::Struct($of) };
    (@type $of:expr, $check:path) => { $crate::go_json::Type::Checked($of, $check) };
    (@name $field:ident) => { stringify!($field) };
    (@name $field:ident $json:literal) => { $json };
}
pub(crate) use structs;

/// A Go value.
enum Read {
    /// Of a number, an enumeration, ..: how it is written.
    Plain(serde_json::Value),
    /// The slice is shorter than its array if a shorter list was read into it.
    Bytes {
        array: Vec<u8>,
        len: usize,
        is_nil: bool,
    },
    /// The same.
    List {
        array: Vec<Read>,
        len: usize,
    },
    Struct(Vec<Read>),
    Pointer(Option<Box<Read>>),
}

/// Where Go is, for its errors: the innermost struct's name, and the names of
/// the fields around the value.
struct Place {
    name: &'static str,
    path: Vec<&'static str>,
    /// The first error after which Go goes on.
    error: Option<Error>,
}

/// `json.Unmarshal` into one of our types.
pub(crate) fn read_as<T: Go>(json: &[u8]) -> Result<T> {
    let value = read(json, &T::TYPE)?;
    T::deserialize(value).map_err(|e| Fail::Error(e.to_string().into()))
}

/// `json.Unmarshal`. Everything that Go has is there, with `null` for a pointer,
/// bytes or a `math.Int` that are nil. Other bytes are in base64.
pub(crate) fn read(json: &[u8], as_a: &Type) -> Result<serde_json::Value> {
    gojson::on_large_stack(json.len(), || {
        let value = gojson::parse(json).map_err(|e| Fail::Error(e.into()))?;
        read_new(json, &value, as_a)
    })
}

fn read_new(json: &[u8], value: &Value, as_a: &Type) -> Result<serde_json::Value> {
    Ok(parse_new(json, value, as_a)?.written(as_a))
}

fn parse_new(json: &[u8], value: &Value, as_a: &Type) -> Result<Read> {
    let mut place = Place {
        name: "",
        path: vec![],
        error: None,
    };
    let mut new = as_a.zero();
    if let Err(fail) = new.read(json, value, as_a, &mut place) {
        return Err(match fail {
            Fail::Error(error) => Fail::Error(place.around(error)),
            panic => panic,
        });
    }
    match place.error {
        Some(error) => Err(Fail::Error(error)),
        None => Ok(new),
    }
}

impl Type {
    fn zero(&self) -> Read {
        match self {
            Self::String | Self::OneOf(..) => Read::Plain("".into()),
            Self::Bytes | Self::Raw => Read::nil(),
            Self::Bool => Read::Plain(false.into()),
            Self::Uint32 | Self::Uint64 | Self::QuotedUint64 => Read::Plain(0.into()),
            Self::Int => Read::Plain(serde_json::Value::Null),
            Self::Struct(of) => Read::Struct(of.fields.iter().map(|(_, of)| of.zero()).collect()),
            Self::Checked(of, _) => Read::Plain(Self::Struct(of).zero().written(&Self::Struct(of))),
            Self::Pointer(_) => Read::Pointer(None),
            Self::List(_) | Self::Array(_) => Read::List {
                array: vec![],
                len: 0,
            },
        }
    }

    fn name(&self) -> String {
        match self {
            Self::String | Self::OneOf(..) => "string".into(),
            Self::Bytes | Self::Raw => "[]uint8".into(),
            Self::Bool => "bool".into(),
            Self::Uint32 => "uint32".into(),
            Self::Uint64 | Self::QuotedUint64 => "uint64".to_owned(),
            Self::Int => "math.Int".into(),
            Self::Struct(of) | Self::Checked(of, _) => of.name.into(),
            Self::Pointer(of) => of.name(),
            Self::List(of) | Self::Array(of) => format!("[]{}", of.name()),
        }
    }
}

fn read_fields(
    json: &[u8],
    members: &[(String, Value)],
    as_a: &Struct,
    fields: &mut [Read],
    place: &mut Place,
) -> Result<()> {
    for (name, value) in members {
        let tags = as_a.fields.iter().map(|(tag, _)| *tag);
        let found = cosmos_sdk_json::decode::ascii_field_index(name, tags);
        let Some((index, field)) = found.and_then(|i| Some((i, fields.get_mut(i)?))) else {
            continue;
        };
        let (name, kind) = &as_a.fields[index];
        let outer = std::mem::replace(&mut place.name, short(as_a.name));
        place.path.push(name);
        field.read(json, value, kind, place)?;
        place.path.pop();
        place.name = outer;
    }
    Ok(())
}

fn short(name: &'static str) -> &'static str {
    name.rsplit_once('.').map_or("", |(_, name)| name)
}

impl Place {
    /// `addErrorContext`: a method's error tells only of what is inside.
    fn around(&self, mut error: Error) -> Error {
        if let Error::Type { name, path, .. } = &mut error
            && !self.path.is_empty()
        {
            *name = self.name;
            path.splice(0..0, self.path.iter().copied());
        }
        error
    }

    /// Keeps an error with which Go goes on.
    fn save(&mut self, error: impl Into<Error>) {
        if self.error.is_none() {
            self.error = Some(self.around(error.into()));
        }
    }

    /// Keeps an `UnmarshalTypeError`.
    fn wrong(&mut self, value: &str, kind: &str) {
        self.save(Error::Type {
            value: value.into(),
            kind: kind.into(),
            name: "",
            path: vec![],
        });
    }
}

/// The text that a method reads first, which can be `null`.
fn read_text(json: &[u8], value: &Value) -> Result<String> {
    let text = read_new(json, value, &Type::String)?;
    Ok(text.as_str().unwrap_or_default().to_owned())
}

impl Read {
    fn nil() -> Self {
        Self::Bytes {
            array: vec![],
            len: 0,
            is_nil: true,
        }
    }

    fn bytes(array: Vec<u8>) -> Self {
        Self::Bytes {
            len: array.len(),
            array,
            is_nil: false,
        }
    }

    fn written(self, as_a: &Type) -> serde_json::Value {
        match (self, as_a) {
            (Self::Plain(value), _) => value,
            (
                Self::Bytes {
                    is_nil: false,
                    array,
                    len,
                },
                _,
            ) => BASE64.encode(&array[..len]).into(),
            (Self::List { array, len }, Type::List(of) | Type::Array(of)) => array
                .into_iter()
                .take(len)
                .map(|item| item.written(of))
                .collect(),
            (Self::Struct(values), Type::Struct(of)) => {
                let fields = of.fields.iter().zip(values);
                let written = fields.map(|((name, of), value)| ((*name).into(), value.written(of)));
                serde_json::Value::Object(written.collect())
            }
            (Self::Pointer(Some(value)), Type::Pointer(of)) => value.written(of),
            _ => serde_json::Value::Null,
        }
    }

    fn read(&mut self, json: &[u8], value: &Value, kind: &Type, place: &mut Place) -> Result<()> {
        // These have methods, which see `null` as well. Go stops at their errors.
        match kind {
            Type::Raw => {
                *self = Self::bytes(json[value.span.clone()].to_vec());
                return Ok(());
            }
            Type::Int => {
                let text = read_text(json, value)?;
                let amount = Int::parse(&text).map_err(|e| Fail::Error(e.to_string().into()))?;
                *self = Self::Plain(amount.to_string().into());
                return Ok(());
            }
            Type::OneOf(name, texts) => {
                let text = read_text(json, value)?;
                if !texts.contains(&text.as_str()) {
                    return Err(Fail::Error(format!("invalid {name} '{text}'").into()));
                }
                *self = Self::Plain(text.into());
                return Ok(());
            }
            Type::Checked(of, check) => {
                let mut new = read_new(json, value, &Type::Struct(of))?;
                check(&mut new)?;
                *self = Self::Plain(new);
                return Ok(());
            }
            Type::Array(of) => {
                *self = parse_new(json, value, &Type::List(of))?;
                return Ok(());
            }
            _ => {}
        }
        if let Kind::Null = value.kind {
            if let Type::Bytes | Type::Pointer(_) | Type::List(_) = kind {
                *self = kind.zero();
            }
            return Ok(());
        }
        match (self, &value.kind, kind) {
            (Self::Pointer(to), _, Type::Pointer(of)) => {
                to.get_or_insert_with(|| Box::new(of.zero()))
                    .read(json, value, of, place)?;
            }
            (Self::Struct(fields), Kind::Object(members), Type::Struct(of)) => {
                read_fields(json, members, of, fields, place)?;
            }
            (this, Kind::String(text), Type::String) => *this = Self::Plain(text.as_str().into()),
            (this, Kind::Bool(is_set), Type::Bool) => *this = Self::Plain((*is_set).into()),
            (this, Kind::String(text), Type::Bytes) => {
                match gojson::decode_base64_std(text.as_bytes()) {
                    Some(bytes) => *this = Self::bytes(bytes),
                    None => place.save(format!(
                        "illegal base64 data at input byte {}",
                        corrupt_position(text.as_bytes())
                    )),
                }
            }
            (this, Kind::Number(number), Type::Uint32 | Type::Uint64) => {
                this.read_number(number, kind, place);
            }
            (this, Kind::String(text), Type::QuotedUint64) => {
                let wrong = || {
                    let kind = kind.name();
                    format!(
                        "json: invalid use of ,string struct tag, trying to unmarshal {text:?} \
                         into {kind}"
                    )
                };
                match text.as_bytes().first() {
                    Some(b'-' | b'0'..=b'9') => this.read_number(text, kind, place),
                    _ if text == "null" => {}
                    // Go sees a string in the string.
                    Some(b'"')
                        if matches!(
                            gojson::parse(text.as_bytes()),
                            Ok(Value {
                                kind: Kind::String(_),
                                ..
                            })
                        ) =>
                    {
                        place.wrong("string", &kind.name());
                    }
                    None | Some(b'n' | b't' | b'f' | b'"') => place.save(wrong()),
                    Some(_) => return Err(Fail::Error(wrong().into())),
                }
            }
            (_, _, Type::QuotedUint64) => place.save(
                "json: invalid use of ,string struct tag, trying to unmarshal unquoted value into \
                 uint64"
                    .to_owned(),
            ),
            (Self::Bytes { array, len, is_nil }, Kind::Array(items), _) => {
                for (i, item) in items.iter().enumerate() {
                    if i == array.len() {
                        array.push(0);
                    }
                    // Of what was there before, `null` keeps a byte.
                    match &item.kind {
                        Kind::Null => {}
                        Kind::Number(number) => match number.parse() {
                            Ok(byte) => array[i] = byte,
                            Err(_) => place.wrong(&format!("number {number}"), "uint8"),
                        },
                        other => place.wrong(other.type_name(), "uint8"),
                    }
                }
                if items.is_empty() {
                    array.clear();
                }
                (*len, *is_nil) = (items.len(), false);
            }
            (Self::List { array, len }, Kind::Array(items), Type::List(of)) => {
                for (i, item) in items.iter().enumerate() {
                    if i == array.len() {
                        array.push(of.zero());
                    }
                    array[i].read(json, item, of, place)?;
                }
                if items.is_empty() {
                    array.clear();
                }
                *len = items.len();
            }
            (_, other, _) => place.wrong(other.type_name(), &kind.name()),
        }
        Ok(())
    }

    fn read_number(&mut self, number: &str, kind: &Type, place: &mut Place) {
        let is_in_range = |n: &u64| !matches!(kind, Type::Uint32) || u32::try_from(*n).is_ok();
        // Rust would also take a plus, which cannot be here.
        match number.parse::<u64>().ok().filter(is_in_range) {
            Some(number) => *self = Self::Plain(number.into()),
            None => place.wrong(&format!("number {number}"), &kind.name()),
        }
    }
}

/// Where Go's `base64.StdEncoding` finds that the text is corrupt.
fn corrupt_position(text: &[u8]) -> usize {
    let is_newline = |byte: &u8| matches!(byte, b'\r' | b'\n');
    let after_newlines = |from: usize| {
        let rest = text.get(from..).unwrap_or_default();
        from + rest.iter().take_while(|byte| is_newline(byte)).count()
    };
    // How many of a group's four characters there were
    let mut count = 0;
    for (i, byte) in text.iter().enumerate() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' => count = (count + 1) % 4,
            byte if is_newline(byte) => {}
            b'=' if count == 2 => {
                let second = after_newlines(i + 1);
                return match text.get(second) {
                    None => text.len(),
                    Some(b'=') => after_newlines(second + 1),
                    Some(_) => second - 1,
                };
            }
            b'=' if count == 3 => return after_newlines(i + 1),
            _ => return i,
        }
    }
    text.len() - count
}

/// A later exact spelling beats an earlier case-insensitive match.
#[test]
fn field_selection_preserves_exact_and_folded_names() -> Result<()> {
    const ROUTE: Type = Type::Struct(&Struct {
        name: "test.Route",
        fields: &[
            ("SIGN", Type::String),
            ("sign", Type::String),
            ("key", Type::String),
        ],
    });
    let input = r#"{"sign":"exact","ſign":"folded","Key":"k","sign":null}"#;
    let result = read(input.as_bytes(), &ROUTE)?;
    assert_eq!(
        result,
        serde_json::json!({"SIGN":"folded","sign":"exact","key":"k"})
    );
    Ok(())
}
