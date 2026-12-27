//! Reads JSON into structs as Go's `encoding/json` does, with its errors. They
//! can matter: a contract is told why its query could not be read.
//!
//! Go finds a field also if its name has other cases, ignores what it does not
//! know, and takes `null` for everything. If a name is there more than once, it
//! reads one value into the other.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use gojson::{Kind, Value};

/// A field's type in Go.
#[derive(Clone, Copy)]
pub(crate) enum Type {
    String,
    /// `[]byte`
    Bytes,
    Bool,
    Uint32,
    Uint64,
    /// `json.RawMessage`, which is given back like bytes.
    Raw,
    /// A pointer to a struct.
    Struct(&'static Struct),
}

pub(crate) struct Struct {
    /// With its package. An anonymous one has no fields.
    pub(crate) name: &'static str,
    pub(crate) fields: &'static [(&'static str, Type)],
}

/// The type of a pointer to a struct: its name, and its fields.
macro_rules! object {
    ($name:literal $(, $field:literal: $kind:expr)* $(,)?) => {
        $crate::go_json::Type::Struct(&$crate::go_json::Struct {
            name: $name,
            fields: &[$(($field, $kind)),*],
        })
    };
}
pub(crate) use object;

/// A Go value.
enum Read {
    String(String),
    /// The slice is shorter than its array if a shorter list was read into it.
    Bytes {
        array: Vec<u8>,
        len: usize,
        is_nil: bool,
    },
    Bool(bool),
    Number(u64),
    Struct(Option<Vec<Read>>),
}

type Fields = &'static [(&'static str, Type)];

/// Where Go is, for its errors: the innermost struct's name, and the names of
/// the fields around the value.
struct Place {
    name: &'static str,
    path: Vec<&'static str>,
}

/// `json.Unmarshal`. Everything that Go has is there, with `null` for a pointer
/// or bytes that are nil. Other bytes are in base64.
pub(crate) fn read(json: &[u8], as_a: &'static Struct) -> Result<serde_json::Value, String> {
    let value = gojson::parse(json)?;
    let mut fields = zeros(as_a.fields);
    let mut place = Place {
        name: "",
        path: vec![],
    };
    match &value.kind {
        Kind::Null => {}
        Kind::Object(members) => read_fields(json, members, as_a, &mut fields, &mut place)?,
        other => return Err(place.wrong(other.type_name(), as_a.name)),
    }
    Ok(written(as_a.fields, fields))
}

fn zeros(fields: Fields) -> Vec<Read> {
    fields
        .iter()
        .map(|(_, kind)| match kind {
            Type::String => Read::String(String::new()),
            Type::Bytes | Type::Raw => Read::nil(),
            Type::Bool => Read::Bool(false),
            Type::Uint32 | Type::Uint64 => Read::Number(0),
            Type::Struct(_) => Read::Struct(None),
        })
        .collect()
}

fn written(fields: Fields, values: Vec<Read>) -> serde_json::Value {
    let members = fields.iter().zip(values).map(|((name, kind), value)| {
        let value = match (value, kind) {
            (Read::String(text), _) => text.into(),
            (Read::Bytes { is_nil: true, .. }, _) | (Read::Struct(None), _) => {
                serde_json::Value::Null
            }
            (Read::Bytes { array, len, .. }, _) => BASE64.encode(&array[..len]).into(),
            (Read::Bool(value), _) => value.into(),
            (Read::Number(value), _) => value.into(),
            (Read::Struct(Some(values)), Type::Struct(kind)) => written(kind.fields, values),
            (Read::Struct(Some(_)), _) => serde_json::Value::Null,
        };
        ((*name).to_owned(), value)
    });
    serde_json::Value::Object(members.collect())
}

fn read_fields(
    json: &[u8],
    members: &[(String, Value)],
    as_a: &'static Struct,
    fields: &mut [Read],
    place: &mut Place,
) -> Result<(), String> {
    for (name, value) in members {
        let find = |is_it: &dyn Fn(&str) -> bool| as_a.fields.iter().position(|(n, _)| is_it(n));
        let found = find(&|field| field == name).or_else(|| find(&|field| is_folded(name, field)));
        let Some((index, field)) = found.and_then(|i| Some((i, fields.get_mut(i)?))) else {
            continue;
        };
        let (name, kind) = as_a.fields[index];
        let outer = std::mem::replace(&mut place.name, short(as_a.name));
        place.path.push(name);
        field.read(json, value, kind, place)?;
        place.path.pop();
        place.name = outer;
    }
    Ok(())
}

/// Whether Go takes the name for the field's, which is in lowercase. Of the
/// letters that are no ASCII, these are the only ones with such an other case.
fn is_folded(name: &str, field: &str) -> bool {
    let folded = name.chars().map(|c| match c {
        '\u{17f}' => 's',
        '\u{212a}' => 'k',
        c => c.to_ascii_lowercase(),
    });
    folded.eq(field.chars())
}

fn short(name: &'static str) -> &'static str {
    name.rsplit_once('.').map_or("", |(_, name)| name)
}

impl Place {
    /// `UnmarshalTypeError`
    fn wrong(&self, value: &str, kind: &str) -> String {
        if self.path.is_empty() {
            return format!("json: cannot unmarshal {value} into Go value of type {kind}");
        }
        let (name, path) = (self.name, self.path.join("."));
        format!("json: cannot unmarshal {value} into Go struct field {name}.{path} of type {kind}")
    }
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

    fn read(
        &mut self,
        json: &[u8],
        value: &Value,
        kind: Type,
        place: &mut Place,
    ) -> Result<(), String> {
        if let Type::Raw = kind {
            *self = Self::bytes(json[value.span.clone()].to_vec());
            return Ok(());
        }
        if let Kind::Null = value.kind {
            match self {
                Self::Bytes { .. } => *self = Self::nil(),
                Self::Struct(fields) => *fields = None,
                _ => {}
            }
            return Ok(());
        }
        let name = match kind {
            Type::String => "string",
            Type::Bytes | Type::Raw => "[]uint8",
            Type::Bool => "bool",
            Type::Uint32 => "uint32",
            Type::Uint64 => "uint64",
            Type::Struct(kind) => kind.name,
        };
        match (&value.kind, kind) {
            (Kind::String(text), Type::String) => *self = Self::String(text.clone()),
            (Kind::Bool(is_set), Type::Bool) => *self = Self::Bool(*is_set),
            (Kind::String(text), Type::Bytes) => {
                let bytes = gojson::decode_base64_std(text.as_bytes());
                *self = Self::bytes(bytes.ok_or_else(|| {
                    let position = corrupt_position(text.as_bytes());
                    format!("illegal base64 data at input byte {position}")
                })?);
            }
            (Kind::Array(items), Type::Bytes) => self.read_list(items, place)?,
            (Kind::Number(number), Type::Uint32 | Type::Uint64) => {
                let is_in_range =
                    |n: &u64| matches!(kind, Type::Uint64) || u32::try_from(*n).is_ok();
                let parsed = number.parse().ok().filter(is_in_range);
                *self = Self::Number(
                    parsed.ok_or_else(|| place.wrong(&format!("number {number}"), name))?,
                );
            }
            (Kind::Object(members), Type::Struct(kind)) => {
                if let Self::Struct(fields) = self {
                    let fields = fields.get_or_insert_with(|| zeros(kind.fields));
                    read_fields(json, members, kind, fields, place)?;
                }
            }
            (other, _) => return Err(place.wrong(other.type_name(), name)),
        }
        Ok(())
    }

    /// Reads a list of numbers. Of what was there before, `null` keeps a byte.
    fn read_list(&mut self, items: &[Value], place: &Place) -> Result<(), String> {
        let Self::Bytes { array, len, is_nil } = self else {
            return Ok(());
        };
        for (i, item) in items.iter().enumerate() {
            if i == array.len() {
                array.push(0);
            }
            match &item.kind {
                Kind::Null => {}
                Kind::Number(number) => {
                    array[i] = number
                        .parse()
                        .map_err(|_| place.wrong(&format!("number {number}"), "uint8"))?;
                }
                other => return Err(place.wrong(other.type_name(), "uint8")),
            }
        }
        if items.is_empty() {
            array.clear();
        }
        (*len, *is_nil) = (items.len(), false);
        Ok(())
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
