//! Gaia Wasm host schema declarations and typed JSON results.
//!
//! Keep the VM thread's stack policy local. The SDK handles Go field
//! matching, repeated values, nil pointers, and custom method errors.

pub(crate) use cosmos_sdk_json::structure::{Fail, Result, Struct, Type};
use cosmwasm_std::Binary;
use serde::Deserialize;
use serde::de::DeserializeOwned;

/// Declare the name and fields for a Go pointer to a struct.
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

/// `json.Unmarshal` into one of our types.
pub(crate) fn read_as<T: Go>(json: &[u8]) -> Result<T> {
    let value = read(json, &T::TYPE)?;
    T::deserialize(value).map_err(|e| Fail::Error(e.to_string().into()))
}

/// Apply the Go schema on the host's decode stack.
pub(crate) fn read(json: &[u8], as_a: &Type) -> Result<serde_json::Value> {
    gojson::on_large_stack(json.len(), || cosmos_sdk_json::structure::read(json, as_a))
}

/// CR and LF are skipped but still count toward Go's reported byte offset.
#[test]
fn bytes_preserve_padding_rules_and_the_original_offset() -> Result<()> {
    let decoded = read(br#""A\rR=\n=""#, &Type::Bytes)?;
    assert_eq!(decoded, serde_json::json!("AQ=="));
    let err = read(br#""A\rQ=\nZ""#, &Type::Bytes)
        .err()
        .map(Fail::into_text);
    assert_eq!(err.as_deref(), Some("illegal base64 data at input byte 4"));
    Ok(())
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
