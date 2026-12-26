//! How Go reads the queries of contracts.

use cosmwasm_std::{QueryRequest, SystemError};
use serde_json::Value;

use crate::unsupported;

/// A query, or why there is none.
pub(super) type Request = Result<QueryRequest<Value>, SystemError>;

/// What a module can be asked.
struct Kind {
    name: &'static str,
    variants: &'static [&'static str],
    /// The error for everything else.
    other: &'static str,
}

/// The fields of Go's `QueryRequest`, in the order in which `HandleQuery` looks
/// at them. Those without variants are not looked into here.
const KINDS: [Kind; 8] = [
    Kind {
        name: "bank",
        variants: &[
            "all_balances",
            "balance",
            "supply",
            "denom_metadata",
            "all_denom_metadata",
        ],
        other: "unknown BankQuery variant",
    },
    Kind {
        name: "custom",
        variants: &[],
        other: "",
    },
    Kind {
        name: "ibc",
        variants: &["port_id", "list_channels", "channel"],
        other: "unknown IBCQuery variant",
    },
    Kind {
        name: "staking",
        variants: &[
            "bonded_denom",
            "all_validators",
            "validator",
            "all_delegations",
            "delegation",
        ],
        other: "unknown Staking variant",
    },
    Kind {
        name: "stargate",
        variants: &[],
        other: "",
    },
    Kind {
        name: "grpc",
        variants: &[],
        other: "",
    },
    Kind {
        name: "wasm",
        variants: &["smart", "raw", "contract_info", "code_info"],
        other: "unknown WasmQuery variant",
    },
    Kind {
        name: "distribution",
        variants: &[
            "delegator_withdraw_address",
            "delegation_rewards",
            "delegation_total_rewards",
            "delegator_validators",
        ],
        other: "unknown distribution query",
    },
];

/// Go ignores what it does not know. Its errors have the names of its types, so
/// that what has other types than it should is not supported.
pub(super) fn parse(request: &[u8]) -> sdk::Result<Request> {
    let not_supported = |e: serde_json::Error| unsupported(&format!("a contract's query ({e})"));
    let request: Value = serde_json::from_slice(request).map_err(not_supported)?;
    if has_unusual_name(&request) {
        return Err(unsupported("a contract's query with unusual names"));
    }
    if let Some(error) = unknown(&request) {
        return Ok(Err(error));
    }
    serde_json::from_value(request)
        .map(Ok)
        .map_err(not_supported)
}

/// Go also finds a field if its name has other cases.
fn has_unusual_name(value: &Value) -> bool {
    let is_unusual = |name: &str| !name.is_ascii() || name.contains(|c: char| c.is_uppercase());
    match value {
        Value::Object(fields) => fields
            .iter()
            .any(|(name, value)| is_unusual(name) || has_unusual_name(value)),
        Value::Array(values) => values.iter().any(has_unusual_name),
        _ => false,
    }
}

fn unknown(request: &Value) -> Option<SystemError> {
    if request.is_null() {
        return Some(SystemError::Unknown {});
    }
    let fields = request.as_object()?;
    let found = KINDS.iter().find_map(|kind| {
        // Go keeps a `null` for the custom query only.
        let query = fields.get(kind.name)?;
        (kind.name == "custom" || !query.is_null()).then_some((kind, query))
    });
    let Some((kind, query)) = found else {
        return Some(SystemError::Unknown {});
    };
    if kind.variants.is_empty() {
        return None;
    }
    let query = query.as_object()?;
    let is_known = |variant: &&str| query.get(*variant).is_some_and(|value| !value.is_null());
    (!kind.variants.iter().any(is_known)).then(|| SystemError::UnsupportedRequest {
        kind: kind.other.into(),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn contracts_get_gaias_answers() {
        let fixtures = include_str!("../../testdata/contract_queries.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }
}
