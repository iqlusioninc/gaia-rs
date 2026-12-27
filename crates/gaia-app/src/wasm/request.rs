//! How Go reads the queries of contracts.

use cosmwasm_std::{Binary, QueryRequest, SystemError};
use serde_json::{Value, json};

use crate::go_json::{self, Struct, Type, object};
use crate::unsupported;

/// A query, or why there is none.
pub(super) type Request = Result<Query, SystemError>;

pub(super) struct Query {
    /// A custom one is still in JSON.
    pub(super) request: QueryRequest<Binary>,
    /// Whether a raw query has no key, for which Go does not look.
    pub(super) is_without_key: bool,
}

/// What a module can be asked.
struct Kind {
    name: &'static str,
    variants: &'static [&'static str],
    /// The error for everything else.
    other: &'static str,
}

/// The fields of Go's `QueryRequest`, in the order in which `HandleQuery` looks
/// at them.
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

/// Go's `QueryRequest`.
static QUERY: Type = Type::Struct(&Struct {
    name: "types.QueryRequest",
    fields: &[
        (
            "bank",
            object!(
                "types.BankQuery",
                "supply": object!("types.SupplyQuery", "denom": Type::String),
                "balance": object!(
                    "types.BalanceQuery",
                    "address": Type::String,
                    "denom": Type::String,
                ),
                "all_balances": object!("types.AllBalancesQuery", "address": Type::String),
                "denom_metadata": object!("types.DenomMetadataQuery", "denom": Type::String),
                "all_denom_metadata": object!(
                    "types.AllDenomMetadataQuery",
                    "pagination": object!(
                        "types.PageRequest",
                        "key": Type::Bytes,
                        "limit": Type::Uint32,
                        "reverse": Type::Bool,
                    ),
                ),
            ),
        ),
        ("custom", Type::Raw),
        (
            "ibc",
            object!(
                "types.IBCQuery",
                "port_id": object!("types.PortIDQuery"),
                "list_channels": object!("types.ListChannelsQuery", "port_id": Type::String),
                "channel": object!(
                    "types.ChannelQuery",
                    "port_id": Type::String,
                    "channel_id": Type::String,
                ),
                "fee_enabled_channel": object!(
                    "types.FeeEnabledChannelQuery",
                    "channel_id": Type::String,
                    "port_id": Type::String,
                ),
            ),
        ),
        (
            "staking",
            object!(
                "types.StakingQuery",
                "all_validators": object!("types.AllValidatorsQuery"),
                "validator": object!("types.ValidatorQuery", "address": Type::String),
                "all_delegations": object!(
                    "types.AllDelegationsQuery",
                    "delegator": Type::String,
                ),
                "delegation": object!(
                    "types.DelegationQuery",
                    "delegator": Type::String,
                    "validator": Type::String,
                ),
                "bonded_denom": object!("struct {}"),
            ),
        ),
        (
            "distribution",
            object!(
                "types.DistributionQuery",
                "delegator_withdraw_address": object!(
                    "types.DelegatorWithdrawAddressQuery",
                    "delegator_address": Type::String,
                ),
                "delegation_rewards": object!(
                    "types.DelegationRewardsQuery",
                    "delegator_address": Type::String,
                    "validator_address": Type::String,
                ),
                "delegation_total_rewards": object!(
                    "types.DelegationTotalRewardsQuery",
                    "delegator_address": Type::String,
                ),
                "delegator_validators": object!(
                    "types.DelegatorValidatorsQuery",
                    "delegator_address": Type::String,
                ),
            ),
        ),
        (
            "stargate",
            object!(
                "types.StargateQuery",
                "data": Type::Bytes,
                "path": Type::String,
            ),
        ),
        (
            "grpc",
            object!(
                "types.GrpcQuery",
                "data": Type::Bytes,
                "path": Type::String,
            ),
        ),
        (
            "wasm",
            object!(
                "types.WasmQuery",
                "smart": object!(
                    "types.SmartQuery",
                    "contract_addr": Type::String,
                    "msg": Type::Bytes,
                ),
                "raw": object!(
                    "types.RawQuery",
                    "contract_addr": Type::String,
                    "key": Type::Bytes,
                ),
                "contract_info": object!(
                    "types.ContractInfoQuery",
                    "contract_addr": Type::String,
                ),
                "code_info": object!("types.CodeInfoQuery", "code_id": Type::Uint64),
            ),
        ),
    ],
});

/// `RustQuery`, up to the question which plugin answers.
pub(super) fn parse(json: &[u8]) -> sdk::Result<Request> {
    let request = match go_json::read(json, &QUERY) {
        Ok(request) => request,
        Err(error) => {
            return Ok(Err(SystemError::InvalidRequest {
                error: error.into_text(),
                request: json.into(),
            }));
        }
    };
    // Of several, Go answers the first.
    let found = KINDS.iter().find(|kind| !request[kind.name].is_null());
    let Some(kind) = found else {
        return Ok(Err(SystemError::Unknown {}));
    };
    let query = &request[kind.name];
    let mut query = if kind.variants.is_empty() {
        query.clone()
    } else {
        let variant = kind.variants.iter().find(|name| !query[**name].is_null());
        let Some(variant) = variant else {
            return Ok(Err(SystemError::UnsupportedRequest {
                kind: kind.other.into(),
            }));
        };
        json!({ *variant: query[*variant] })
    };
    let is_without_key = query["raw"]["key"].is_null();
    fill_bytes(&mut query);
    serde_json::from_value(json!({ kind.name: query }))
        .map(|request| {
            Ok(Query {
                request,
                is_without_key,
            })
        })
        .map_err(|e| unsupported(&format!("a contract's query ({e})")))
}

/// Makes bytes that are nil empty, for types that do not have both.
fn fill_bytes(query: &mut Value) {
    let Value::Object(fields) = query else {
        return;
    };
    for (name, value) in fields {
        if value.is_null() && ["msg", "key", "data"].contains(&name.as_str()) {
            *value = "".into();
        }
        fill_bytes(value);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn contracts_get_gaias_answers() {
        let fixtures = include_str!("../../testdata/contract_queries.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }
}
