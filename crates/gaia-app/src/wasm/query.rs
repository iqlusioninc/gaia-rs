//! The queries that contracts make.

use cosmwasm_std::{
    BankQuery, Binary, ContractResult, QueryRequest, SystemError, SystemResult, WasmQuery,
};
use cosmwasm_vm::BackendError;
use kvstore::GasMeter;
use kvstore::unwind::{self, Unwind};
use sdk::Context;
use sdk::error::sdk as errors;
use serde::{Deserialize, Serialize};

use super::json::check_json;
use super::request::{Query, Request, parse};
use super::{
    Failure, FailureKind, GAS_MULTIPLIER, JsonCoin, Result, STORE, bank, charge, distribution,
    get_code, get_contract, go_json, grpc, instance, is_pinned, messages, ports, settle_out_of_gas,
    setup_cost, staking, storage_prefix, wasm_error,
};
use crate::go_json::{self, Struct, Type};
use crate::router::Router;
use crate::{tokenfactory, unsupported};

const MAX_QUERY_DEPTH: u32 = 10;

#[derive(Serialize)]
struct Amount<T> {
    amount: T,
}

#[derive(Serialize)]
struct ContractInfoResponse {
    code_id: u64,
    creator: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    admin: String,
    pinned: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    ibc_port: String,
}

#[derive(Serialize)]
struct CodeInfoResponse {
    code_id: u64,
    creator: String,
    checksum: String,
}

/// The answer of a contract.
static QUERY_RESULT: Struct = Struct {
    name: "types.QueryResult",
    fields: &[("ok", Type::Bytes), ("error", Type::String)],
};

/// `QueryHandler.Query`, with `answer` for its plugins. An error is a panic
/// in Go.
pub(super) fn sub_query(
    ctx: &mut Context<'_>,
    request: &[u8],
    gas_limit: u64,
    answer: impl FnOnce(&mut Context<'_>, Request) -> Result<Vec<u8>>,
) -> core::result::Result<SystemResult<ContractResult<Binary>>, BackendError> {
    let request = parse(request).map_err(|e| BackendError::user_err(e.log))?;
    if let Err(error @ SystemError::InvalidRequest { .. }) = request {
        return Ok(SystemResult::Err(error));
    }

    let limit = GasMeter::new(gas_limit / GAS_MULTIPLIER);
    let outer = std::mem::replace(&mut ctx.gas, limit);
    let events = ctx.events.take();
    let depth = ctx.multistore().depth();
    ctx.branch();
    let (result, unwound) = unwind::scope(|| answer(ctx, request));
    while ctx.multistore().depth() > depth {
        ctx.multistore().discard_branch();
    }
    ctx.events.take();
    ctx.events.emit_all(events);
    if unwound == Some(Unwind::OutOfGas) {
        settle_out_of_gas(&mut ctx.gas);
    }
    let used = std::mem::replace(&mut ctx.gas, outer).consumed();
    charge(ctx, used, "contract sub-query").map_err(|_| BackendError::out_of_gas())?;

    match unwound {
        Some(Unwind::OutOfGas) => Err(BackendError::out_of_gas()),
        Some(Unwind::Panic(_)) => Err(BackendError::foreign_panic()),
        None => Ok(match result {
            Ok(answer) => SystemResult::Ok(ContractResult::Ok(answer.into())),
            Err(Failure {
                kind: FailureKind::System(error),
                ..
            }) => SystemResult::Err(error),
            Err(failure) => SystemResult::Ok(ContractResult::Err(failure.into_text())),
        }),
    }
}

impl Router<'_> {
    /// `QueryPlugins.HandleQuery`, with Gaia's plugins.
    pub(super) fn answer(
        self,
        ctx: &mut Context<'_>,
        contract: &[u8],
        request: Request,
    ) -> Result<Vec<u8>> {
        let Query {
            request,
            is_without_key,
        } = request.map_err(system_error)?;
        match request {
            QueryRequest::Bank(BankQuery::Balance { address, denom }) => {
                let address = parse_address(&address)?;
                let coin = x_bank::get_balance(ctx, &address, &denom)?;
                check_denom(&denom)?;
                go_json(&Amount {
                    amount: JsonCoin::from(&coin),
                })
            }
            #[expect(deprecated, reason = "older contracts use it")]
            QueryRequest::Bank(BankQuery::AllBalances { address }) => {
                let address = parse_address(&address)?;
                let coins = x_bank::get_all_balances(ctx, &address)?;
                go_json(&Amount {
                    amount: coins.iter().map(JsonCoin::from).collect::<Vec<_>>(),
                })
            }
            QueryRequest::Bank(BankQuery::Supply { denom }) => {
                let coin = x_bank::get_supply(ctx, &denom)?;
                check_denom(&denom)?;
                go_json(&Amount {
                    amount: JsonCoin::from(&coin),
                })
            }
            QueryRequest::Bank(BankQuery::DenomMetadata { denom }) => bank::metadata(ctx, &denom),
            QueryRequest::Bank(BankQuery::AllDenomMetadata { pagination }) => {
                bank::all_metadata(ctx, pagination)
            }
            QueryRequest::Custom(query) => tokenfactory::answer(ctx, &query)?
                .ok_or_else(|| not_allowed("unknown token query variant".into())),
            QueryRequest::Ibc(query) => ports::answer(ctx, contract, query),
            QueryRequest::Distribution(query) => distribution::answer(ctx, query),
            QueryRequest::Staking(query) => staking::answer(ctx, query),
            QueryRequest::Wasm(WasmQuery::Smart { contract_addr, msg }) => {
                let contract = parse_address(&contract_addr)?;
                check_json(&msg).map_err(|e| e.wrap("json msg"))?;
                self.query_smart(ctx, &contract, &msg)
            }
            QueryRequest::Wasm(WasmQuery::Raw { contract_addr, key }) => {
                let contract = parse_address(&contract_addr)?;
                if is_without_key {
                    return Ok(vec![]);
                }
                let key = [&storage_prefix(&contract), key.as_slice()].concat();
                Ok(ctx.get(STORE, &key)?.unwrap_or_default())
            }
            QueryRequest::Wasm(WasmQuery::ContractInfo { contract_addr }) => {
                let contract = parse_address(&contract_addr)?;
                let info = get_contract(ctx, &contract)?;
                go_json(&ContractInfoResponse {
                    code_id: info.code_id,
                    creator: info.creator,
                    admin: info.admin,
                    pinned: is_pinned(ctx, info.code_id)?,
                    ibc_port: info.ibc_port_id,
                })
            }
            QueryRequest::Wasm(WasmQuery::CodeInfo { code_id: 0 }) => {
                Err(wasm_error(12, "code id").into())
            }
            QueryRequest::Wasm(WasmQuery::CodeInfo { code_id }) => {
                let info = get_code(ctx, code_id)?;
                go_json(&CodeInfoResponse {
                    code_id,
                    creator: info.creator,
                    checksum: hex::encode(info.code_hash),
                })
            }
            #[expect(deprecated, reason = "older contracts use it")]
            QueryRequest::Stargate { .. } => Err(not_allowed(
                "Stargate queries are disabled on this chain".into(),
            )),
            QueryRequest::Grpc(query) => grpc::answer(ctx, &query),
            request => {
                let request = serde_json::to_value(request).unwrap_or_default();
                Err(unsupported(&format!(
                    "a contract's query of the kind {}",
                    messages::kind(&request)
                ))
                .into())
            }
        }
    }

    /// `Keeper.QuerySmart`.
    fn query_smart(self, ctx: &mut Context<'_>, contract: &[u8], msg: &[u8]) -> Result<Vec<u8>> {
        if self.query_depth >= MAX_QUERY_DEPTH {
            return Err(wasm_error(27, "").into());
        }
        let router = Router {
            query_depth: self.query_depth + 1,
            ..self
        };
        let (info, code) = instance(ctx, contract)?;
        let cost = setup_cost(ctx, info.code_id)?;
        charge(ctx, cost, "Loading CosmWasm module: query")?;
        let env = router.env(ctx, contract)?;
        let answer = router.run(ctx, contract, &code, |vm| {
            cosmwasm_vm::call_query_raw(vm, &env, msg)
        })?;
        let answer = answer.map_err(|e| wasm_error(29, &e))?;
        let answer = go_json::read(&answer, &QUERY_RESULT).map_err(|e| wasm_error(29, &e))?;
        match answer["error"].as_str() {
            Some("") | None => Option::<Binary>::deserialize(&answer["ok"])
                .map(|answer| answer.unwrap_or_default().into())
                .map_err(|e| unsupported(&format!("a contract's answer ({e})")).into()),
            Some(error) => Err(Failure::deterministic(wasm_error(9, error))),
        }
    }
}

/// `sdk.NewCoin`
fn check_denom(denom: &str) -> sdk::Result<()> {
    if sdk::coins::is_valid_denom(denom) {
        Ok(())
    } else {
        Err(sdk::error::go_panic(format!("invalid denom: {denom}")))
    }
}

/// wasmvm's `UnsupportedRequest`, which the contract is told about.
pub(super) fn not_allowed(kind: String) -> Failure {
    system_error(SystemError::UnsupportedRequest { kind })
}

fn system_error(error: SystemError) -> Failure {
    let log = match &error {
        SystemError::UnsupportedRequest { kind } => format!("unsupported request: {kind}"),
        _ => "unknown request".to_owned(),
    };
    Failure {
        error: sdk::error::internal(log),
        kind: FailureKind::System(error),
    }
}

pub(super) fn parse_address(text: &str) -> Result<Vec<u8>> {
    sdk::address::acc_from_bech32(text).map_err(|_| errors::invalid_address(text).into())
}
