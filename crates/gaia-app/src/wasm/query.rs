//! The queries that contracts make.

use cosmos_sdk_wasmd::bank::{AllBalances, single_coin};
use cosmwasm_std::{
    BankQuery, Binary, ContractResult, QueryRequest, SystemError, SystemResult, WasmQuery,
};
use cosmwasm_vm::BackendError;
use grpc_query::error::invalid_arg;
use grpc_query::{QResult, QueryError};
use kvstore::GasMeter;
use kvstore::unwind::{self, Unwind};
use prost::Message;
use sdk::error::sdk as errors;
use sdk::{Context, SdkError};
use serde::{Deserialize, Serialize};

use super::json::check_json;
use super::request::{Query, Request, parse};
use super::{
    Contracts, Failure, FailureKind, Result, STORE, bank, charge, distribution, find_contract,
    get_code, go_json, grpc, instance, is_pinned, no_contract, ports, runtime, settle_out_of_gas,
    setup_cost, staking, storage_prefix, wasm_error,
};
use crate::go_json::{Struct, Type};
use crate::router::Router;
use crate::{tokenfactory, unsupported};

const MAX_QUERY_DEPTH: u32 = 10;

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
static QUERY_RESULT: Type = Type::Struct(&Struct {
    name: "types.QueryResult",
    fields: &[("ok", Type::Bytes), ("error", Type::String)],
});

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

    let (result, unwound) = runtime::subquery(
        ctx,
        gas_limit,
        |ctx, sdk_limit| {
            let limit = GasMeter::new(sdk_limit);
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
            ((result, unwound), used)
        },
        charge,
    )
    .map_err(|_| BackendError::out_of_gas())?;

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
                Ok(single_coin(
                    &gostr::to_go_bytes(&coin.denom),
                    &coin.amount.to_string(),
                ))
            }
            #[expect(deprecated, reason = "older contracts use it")]
            QueryRequest::Bank(BankQuery::AllBalances { address }) => {
                let address = parse_address(&address)?;
                // Gaia does not impose a separate byte limit on this query.
                let mut rows = AllBalances::new(usize::MAX)
                    .map_err(|e| errors::json_marshal(e.to_string()))?;
                x_bank::visit_balances(ctx, &address, |denom, amount| {
                    rows.push(denom, &amount.to_string())
                        .map_err(|e| errors::json_marshal(e.to_string()))
                })?;
                Ok(rows.finish())
            }
            QueryRequest::Bank(BankQuery::Supply { denom }) => {
                let coin = x_bank::get_supply(ctx, &denom)?;
                check_denom(&denom)?;
                Ok(single_coin(
                    &gostr::to_go_bytes(&coin.denom),
                    &coin.amount.to_string(),
                ))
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
                // Go tells the address as the contract wrote it.
                let info =
                    find_contract(ctx, &contract)?.ok_or_else(|| no_contract(contract_addr))?;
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
            _ => Err(unsupported("a contract's query of an unknown kind").into()),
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
        let answer = router.run(
            ctx,
            contract,
            &code,
            |vm| cosmwasm_vm::call_query_raw(vm, &env, msg),
            |answer| go_json::read(answer, &QUERY_RESULT),
        )?;
        let answer = answer.map_err(|e| wasm_error(29, &e))?;
        match answer["error"].as_str() {
            Some("") | None => Option::<Binary>::deserialize(&answer["ok"])
                .map(|answer| answer.unwrap_or_default().into())
                .map_err(|e| unsupported(&format!("a contract's answer ({e})")).into()),
            Some(error) => Err(Failure::deterministic(wasm_error(9, error))),
        }
    }
}

/// `SmartQueryGasLimit`, unless the node is configured otherwise.
const SMART_QUERY_GAS: u64 = 3_000_000;

#[derive(Clone, PartialEq, prost::Message)]
struct SmartRequest {
    #[prost(string, tag = "1")]
    address: String,
    #[prost(bytes = "vec", tag = "2")]
    query_data: Vec<u8>,
}

impl prost::Name for SmartRequest {
    const PACKAGE: &'static str = "cosmwasm.wasm.v1";
    const NAME: &'static str = "QuerySmartContractStateRequest";
}

#[derive(Clone, PartialEq, prost::Message)]
struct SmartResponse {
    #[prost(bytes = "vec", tag = "1")]
    data: Vec<u8>,
}

/// `GrpcQuerier.SmartContractState`, if it is such a query. Only a node answers
/// it: contracts and interchain accounts ask in other ways.
pub(crate) fn answer_smart(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    path: &str,
    request: &[u8],
) -> Option<QResult<Vec<u8>>> {
    (path == "/cosmwasm.wasm.v1.Query/SmartContractState").then(|| {
        let request: SmartRequest = grpc_query::decode_request(request)?;
        check_json(&request.query_data).map_err(|_| invalid_arg("invalid query data"))?;
        let contract = sdk::address::acc_from_bech32(&request.address)?;
        ctx.gas = GasMeter::new(SMART_QUERY_GAS);
        let router = Router::new(contracts, None, 0);
        let asked = unwind::scope(|| router.query_smart(ctx, &contract, &request.query_data));
        let panic = || {
            let error = SdkError::new("undefined", x_ante::PANIC_CODE, "panic");
            Err(QueryError::Sdk(error))
        };
        match asked {
            (Ok(data), None) => Ok(SmartResponse { data }.encode_to_vec()),
            (Err(failure), None) if failure.error.is_panic() => panic(),
            (Err(failure), None) => Err(failure.error.into()),
            (_, Some(Unwind::Panic(_))) => panic(),
            (_, Some(Unwind::OutOfGas)) => {
                let (location, used) = settle_out_of_gas(&mut ctx.gas);
                Err(errors::out_of_gas(format!(
                    "out of gas in location: {location}; gasWanted: {SMART_QUERY_GAS}, \
                     gasUsed: {used}"
                ))
                .into())
            }
        }
    })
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
