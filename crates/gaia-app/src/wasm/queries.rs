//! The queries that interchain accounts can make: `GrpcQuerier`.

use celestia_proto::cosmos::base::query::v1beta1::{PageRequest, PageResponse};
use grpc_query::error::invalid_arg;
use grpc_query::pagination::{DEFAULT_LIMIT, filtered_paginate};
use grpc_query::util::{decode, go_hex_decode};
use grpc_query::{QResult, QueryError, decode_request};
use prost::{Message, Name};
use sdk::Context;
use sdk::address::acc_from_bech32;
use sdk::error::{go_panic, internal};

use super::json::check_json;
use super::manage::{
    BY_CODE, BY_CREATOR, HISTORY, HistoryEntry, Params, predictable_address, validate_salt,
};
use super::{
    AccessConfig, CodeInfo, ContractInfo, Contracts, Failure, STORE, charge, code_key, get_code,
    get_contract, name, storage_prefix, wasm_error,
};

/// `AbsoluteTxPositionLen`.
const POSITION_LEN: usize = 16;
/// `maxResultEntries`.
const MAX_ENTRIES: u64 = 100;
/// `DefaultGasCostBuildAddress`.
const ADDRESS_COST: u64 = 10;

macro_rules! types {
    ($($name:ident { $($field:ident: $type:ty = ($($kind:tt)+),)* })*) => {
        $(
            #[derive(Clone, PartialEq, Message)]
            struct $name {
                $(#[prost($($kind)+)] $field: $type,)*
            }
            name!($name);
        )*
    };
}

types! {
    QueryParamsRequest {}
    QueryParamsResponse {
        params: Option<Params> = (message, optional, tag = "1"),
    }
    QueryContractInfoRequest {
        address: String = (string, tag = "1"),
    }
    QueryContractInfoResponse {
        address: String = (string, tag = "1"),
        contract_info: Option<ContractInfo> = (message, optional, tag = "2"),
    }
    QueryContractHistoryRequest {
        address: String = (string, tag = "1"),
        pagination: Option<PageRequest> = (message, optional, tag = "2"),
    }
    QueryContractHistoryResponse {
        entries: Vec<HistoryEntry> = (message, repeated, tag = "1"),
        pagination: Option<PageResponse> = (message, optional, tag = "2"),
    }
    QueryContractsByCodeRequest {
        code_id: u64 = (uint64, tag = "1"),
        pagination: Option<PageRequest> = (message, optional, tag = "2"),
    }
    QueryContractsByCreatorRequest {
        creator_address: String = (string, tag = "1"),
        pagination: Option<PageRequest> = (message, optional, tag = "2"),
    }
    // `QueryContractsByCodeResponse` and `QueryContractsByCreatorResponse`
    ContractsResponse {
        contracts: Vec<String> = (string, repeated, tag = "1"),
        pagination: Option<PageResponse> = (message, optional, tag = "2"),
    }
    QueryAllContractStateRequest {
        address: String = (string, tag = "1"),
        pagination: Option<PageRequest> = (message, optional, tag = "2"),
    }
    Model {
        key: Vec<u8> = (bytes = "vec", tag = "1"),
        value: Vec<u8> = (bytes = "vec", tag = "2"),
    }
    QueryAllContractStateResponse {
        models: Vec<Model> = (message, repeated, tag = "1"),
        pagination: Option<PageResponse> = (message, optional, tag = "2"),
    }
    QueryRawContractStateRequest {
        address: String = (string, tag = "1"),
        query_data: Vec<u8> = (bytes = "vec", tag = "2"),
    }
    QueryRawContractStateResponse {
        data: Vec<u8> = (bytes = "vec", tag = "1"),
    }
    QueryCodeRequest {
        code_id: u64 = (uint64, tag = "1"),
    }
    CodeInfoResponse {
        code_id: u64 = (uint64, tag = "1"),
        creator: String = (string, tag = "2"),
        data_hash: Vec<u8> = (bytes = "vec", tag = "3"),
        instantiate_permission: Option<AccessConfig> = (message, optional, tag = "6"),
    }
    QueryCodeResponse {
        code_info: Option<CodeInfoResponse> = (message, optional, tag = "1"),
        data: Vec<u8> = (bytes = "vec", tag = "2"),
    }
    QueryCodeInfoRequest {
        code_id: u64 = (uint64, tag = "1"),
    }
    QueryCodeInfoResponse {
        code_id: u64 = (uint64, tag = "1"),
        creator: String = (string, tag = "2"),
        checksum: Vec<u8> = (bytes = "vec", tag = "3"),
        instantiate_permission: Option<AccessConfig> = (message, optional, tag = "4"),
    }
    QueryCodesRequest {
        pagination: Option<PageRequest> = (message, optional, tag = "1"),
    }
    QueryCodesResponse {
        code_infos: Vec<CodeInfoResponse> = (message, repeated, tag = "1"),
        pagination: Option<PageResponse> = (message, optional, tag = "2"),
    }
    QueryPinnedCodesRequest {
        pagination: Option<PageRequest> = (message, optional, tag = "2"),
    }
    QueryPinnedCodesResponse {
        code_ids: Vec<u64> = (uint64, repeated, tag = "1"),
        pagination: Option<PageResponse> = (message, optional, tag = "2"),
    }
    QueryBuildAddressRequest {
        code_hash: String = (string, tag = "1"),
        creator_address: String = (string, tag = "2"),
        salt: String = (string, tag = "3"),
        init_args: Vec<u8> = (bytes = "vec", tag = "4"),
    }
    QueryBuildAddressResponse {
        address: String = (string, tag = "1"),
    }
}

impl From<Failure> for QueryError {
    fn from(failure: Failure) -> Self {
        failure.error.into()
    }
}

/// The answer, if it is such a query.
pub(crate) fn answer(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    path: &str,
    request: &[u8],
) -> Option<QResult<Vec<u8>>> {
    Some(match path.strip_prefix("/cosmwasm.wasm.v1.Query/")? {
        "Params" => run(ctx, request, params),
        "ContractInfo" => run(ctx, request, contract_info),
        "ContractHistory" => run(ctx, request, contract_history),
        "ContractsByCode" => run(ctx, request, contracts_by_code),
        "ContractsByCreator" => run(ctx, request, contracts_by_creator),
        "AllContractState" => run(ctx, request, all_contract_state),
        "RawContractState" => run(ctx, request, |ctx, query| {
            raw_contract_state(ctx, &query, has_field(request, 2))
        }),
        "Code" => run(ctx, request, |ctx, query| code(ctx, contracts, &query)),
        "CodeInfo" => run(ctx, request, code_info),
        "Codes" => run(ctx, request, codes),
        "PinnedCodes" => run(ctx, request, pinned_codes),
        "BuildAddress" => run(ctx, request, |ctx, query| {
            let address = build_address(&query, has_field(request, 4));
            charge(ctx, ADDRESS_COST, "build address")?;
            address
        }),
        _ => return None,
    })
}

fn run<Request: Message + Name + Default, Response: Message>(
    ctx: &mut Context<'_>,
    request: &[u8],
    query: impl FnOnce(&mut Context<'_>, Request) -> QResult<Response>,
) -> QResult<Vec<u8>> {
    let request = decode_request(request)?;
    Ok(query(ctx, request)?.encode_to_vec())
}

/// Go tells bytes that are empty from none. This is only for those that are
/// empty after decoding.
fn has_field(request: &[u8], tag: u64) -> bool {
    x_staking::msgs::empty_field(request, tag)
}

fn params(ctx: &mut Context<'_>, _: QueryParamsRequest) -> QResult<QueryParamsResponse> {
    let mut params = Params::load(ctx)?;
    // Not a pointer in Go, so it is always there.
    params.code_upload_access.get_or_insert_default();
    let params = Some(params);
    Ok(QueryParamsResponse { params })
}

fn contract_info(
    ctx: &mut Context<'_>,
    query: QueryContractInfoRequest,
) -> QResult<QueryContractInfoResponse> {
    let contract = acc_from_bech32(&query.address)?;
    let info = get_contract(ctx, &contract)?;
    Ok(QueryContractInfoResponse {
        address: x_auth::bech32(&contract)?,
        contract_info: Some(info),
    })
}

/// `ensurePaginationParams`.
fn limited(page: Option<PageRequest>) -> QResult<PageRequest> {
    let Some(mut page) = page else {
        return Ok(PageRequest {
            limit: DEFAULT_LIMIT,
            ..PageRequest::default()
        });
    };
    if page.offset != 0 || page.count_total {
        return Err(invalid_arg("offset and count queries not supported"));
    }
    if page.limit > MAX_ENTRIES || page.limit == 0 {
        page.limit = MAX_ENTRIES;
    }
    Ok(page)
}

/// `FilteredPaginate` over what is stored below a prefix. Go reads only the
/// entries that it returns.
fn list<T>(
    ctx: &mut Context<'_>,
    prefix: &[u8],
    page: &PageRequest,
    mut read: impl FnMut(&[u8], &[u8]) -> QResult<T>,
) -> QResult<(Vec<T>, Option<PageResponse>)> {
    let mut all = vec![];
    let page = filtered_paginate(ctx, STORE, prefix, Some(page), |_, key, value, is_in| {
        if is_in {
            all.push(read(key, value)?);
        }
        Ok(true)
    })?;
    Ok((all, Some(page)))
}

fn contract_history(
    ctx: &mut Context<'_>,
    query: QueryContractHistoryRequest,
) -> QResult<QueryContractHistoryResponse> {
    let contract = acc_from_bech32(&query.address)?;
    let page = limited(query.pagination)?;
    let prefix = [&[HISTORY], &contract[..]].concat();
    let (entries, pagination) = list(ctx, &prefix, &page, |_, entry| decode(entry))?;
    Ok(QueryContractHistoryResponse {
        entries,
        pagination,
    })
}

/// The contracts of an index that has when they were created before their
/// address.
fn list_contracts(
    ctx: &mut Context<'_>,
    prefix: &[u8],
    page: &PageRequest,
) -> QResult<ContractsResponse> {
    let (contracts, pagination) = list(ctx, prefix, page, |key, _| {
        let contract = key.get(POSITION_LEN..);
        let contract = contract.ok_or_else(|| go_panic("slice bounds out of range"))?;
        Ok(x_auth::bech32(contract)?)
    })?;
    Ok(ContractsResponse {
        contracts,
        pagination,
    })
}

fn check_code_id(id: u64) -> QResult<()> {
    if id == 0 {
        return Err(wasm_error(14, "code id").into());
    }
    Ok(())
}

fn contracts_by_code(
    ctx: &mut Context<'_>,
    query: QueryContractsByCodeRequest,
) -> QResult<ContractsResponse> {
    check_code_id(query.code_id)?;
    let page = limited(query.pagination)?;
    list_contracts(ctx, &code_key(BY_CODE, query.code_id), &page)
}

fn contracts_by_creator(
    ctx: &mut Context<'_>,
    query: QueryContractsByCreatorRequest,
) -> QResult<ContractsResponse> {
    let page = limited(query.pagination)?;
    let creator = acc_from_bech32(&query.creator_address)?;
    let prefix = [&[BY_CREATOR], &sdk::codec::length_prefixed(&creator)[..]].concat();
    list_contracts(ctx, &prefix, &page)
}

/// `HasContractInfo`.
fn check_exists(ctx: &mut Context<'_>, contract: &[u8]) -> QResult<()> {
    if ctx.has(STORE, &[&[2], contract].concat())? {
        return Ok(());
    }
    let address = x_auth::bech32(contract)?;
    Err(wasm_error(22, &format!("address {address}")).into())
}

fn all_contract_state(
    ctx: &mut Context<'_>,
    query: QueryAllContractStateRequest,
) -> QResult<QueryAllContractStateResponse> {
    let contract = acc_from_bech32(&query.address)?;
    let page = limited(query.pagination)?;
    check_exists(ctx, &contract)?;
    let (models, pagination) = list(ctx, &storage_prefix(&contract), &page, |key, value| {
        Ok(Model {
            key: key.to_vec(),
            value: value.to_vec(),
        })
    })?;
    Ok(QueryAllContractStateResponse { models, pagination })
}

fn raw_contract_state(
    ctx: &mut Context<'_>,
    query: &QueryRawContractStateRequest,
    has_empty_key: bool,
) -> QResult<QueryRawContractStateResponse> {
    let contract = acc_from_bech32(&query.address)?;
    check_exists(ctx, &contract)?;
    let key = &query.query_data[..];
    if key.is_empty() && !has_empty_key {
        return Ok(QueryRawContractStateResponse::default());
    }
    let value = ctx.get(STORE, &[&storage_prefix(&contract), key].concat())?;
    let data = value.unwrap_or_default();
    Ok(QueryRawContractStateResponse { data })
}

fn describe_code(code_id: u64, info: CodeInfo) -> CodeInfoResponse {
    CodeInfoResponse {
        code_id,
        creator: info.creator,
        data_hash: info.code_hash,
        instantiate_permission: Some(info.instantiate_config.unwrap_or_default()),
    }
}

fn code(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    query: &QueryCodeRequest,
) -> QResult<QueryCodeResponse> {
    check_code_id(query.code_id)?;
    let info = get_code(ctx, query.code_id)?;
    // `GetByteCode` reads it again.
    get_code(ctx, query.code_id)?;
    let data = contracts.byte_code(&info.code_hash)?;
    Ok(QueryCodeResponse {
        code_info: Some(describe_code(query.code_id, info)),
        data,
    })
}

fn code_info(ctx: &mut Context<'_>, query: QueryCodeInfoRequest) -> QResult<QueryCodeInfoResponse> {
    check_code_id(query.code_id)?;
    let info = describe_code(query.code_id, get_code(ctx, query.code_id)?);
    Ok(QueryCodeInfoResponse {
        code_id: info.code_id,
        creator: info.creator,
        checksum: info.data_hash,
        instantiate_permission: info.instantiate_permission,
    })
}

/// The number that a key is.
fn number(key: &[u8]) -> QResult<u64> {
    let bytes = key.first_chunk().filter(|_| key.len() == 8);
    let bytes = bytes.ok_or_else(|| go_panic("a key that is not a number"))?;
    Ok(u64::from_be_bytes(*bytes))
}

fn codes(ctx: &mut Context<'_>, query: QueryCodesRequest) -> QResult<QueryCodesResponse> {
    let page = limited(query.pagination)?;
    let (code_infos, pagination) = list(ctx, &[1], &page, |key, info| {
        Ok(describe_code(number(key)?, decode(info)?))
    })?;
    Ok(QueryCodesResponse {
        code_infos,
        pagination,
    })
}

fn pinned_codes(
    ctx: &mut Context<'_>,
    query: QueryPinnedCodesRequest,
) -> QResult<QueryPinnedCodesResponse> {
    let page = limited(query.pagination)?;
    let (code_ids, pagination) = list(ctx, &[7], &page, |key, _| number(key))?;
    Ok(QueryPinnedCodesResponse {
        code_ids,
        pagination,
    })
}

/// `BuildAddressPredictable`.
fn build_address(
    query: &QueryBuildAddressRequest,
    has_empty_args: bool,
) -> QResult<QueryBuildAddressResponse> {
    let from_hex = |text: &str, what: &str| {
        go_hex_decode(text).map_err(|e| internal(format!("invalid {what}: {e}")))
    };
    let code_hash = from_hex(&query.code_hash, "code hash")?;
    let creator =
        acc_from_bech32(&query.creator_address).map_err(|e| e.wrap("invalid creator address"))?;
    let salt = from_hex(&query.salt, "salt")?;
    if salt.is_empty() {
        return Err(invalid_arg("empty salt"));
    }
    if has_empty_args || !query.init_args.is_empty() {
        check_json(&query.init_args)?;
    }
    if code_hash.len() != 32 {
        return Err(go_panic("invalid checksum").into());
    }
    validate_salt(&salt).map_err(|e| go_panic(format!("salt: {}", e.log)))?;
    let address = predictable_address(&code_hash, &creator, &salt, &query.init_args);
    let address = x_auth::bech32(&address)?;
    Ok(QueryBuildAddressResponse { address })
}
