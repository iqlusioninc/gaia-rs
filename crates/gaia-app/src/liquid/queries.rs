//! The queries that interchain accounts can make.

use celestia_proto::cosmos::base::query::v1beta1::{PageRequest, PageResponse};
use grpc_query::error::internal;
use grpc_query::pagination::paginate;
use grpc_query::util::decode;
use grpc_query::{QResult, decode_request};
use prost::{Message, Name};
use sdk::Context;

use super::{LIQUID_VALIDATOR, LiquidValidator, STORE, cap};

#[derive(Clone, PartialEq, Message)]
struct QueryParamsRequest {}

#[derive(Clone, PartialEq, Message)]
struct QueryParamsResponse {
    #[prost(message, optional, tag = "1")]
    params: Option<cap::Params>,
}

#[derive(Clone, PartialEq, Message)]
struct QueryLiquidValidatorsRequest {
    #[prost(message, optional, tag = "1")]
    pagination: Option<PageRequest>,
}

#[derive(Clone, PartialEq, Message)]
struct QueryLiquidValidatorsResponse {
    #[prost(message, repeated, tag = "1")]
    liquid_validators: Vec<LiquidValidator>,
    #[prost(message, optional, tag = "2")]
    pagination: Option<PageResponse>,
}

impl Name for QueryParamsRequest {
    const PACKAGE: &'static str = "gaia.liquid.v1beta1";
    const NAME: &'static str = "QueryParamsRequest";
}

impl Name for QueryLiquidValidatorsRequest {
    const PACKAGE: &'static str = "gaia.liquid.v1beta1";
    const NAME: &'static str = "QueryLiquidValidatorsRequest";
}

/// The answer, if it is such a query.
pub(crate) fn answer(
    ctx: &mut Context<'_>,
    path: &str,
    request: &[u8],
) -> Option<QResult<Vec<u8>>> {
    match path.strip_prefix("/gaia.liquid.v1beta1.Query/")? {
        "Params" => Some(params(ctx, request)),
        "LiquidValidators" => Some(validators(ctx, request)),
        _ => None,
    }
}

fn params(ctx: &mut Context<'_>, request: &[u8]) -> QResult<Vec<u8>> {
    decode_request::<QueryParamsRequest>(request)?;
    let params = Some(cap::params(ctx)?);
    Ok(QueryParamsResponse { params }.encode_to_vec())
}

fn validators(ctx: &mut Context<'_>, request: &[u8]) -> QResult<Vec<u8>> {
    let request: QueryLiquidValidatorsRequest = decode_request(request)?;
    let mut liquid_validators = vec![];
    let page = request.pagination.as_ref();
    let pagination = paginate(ctx, STORE, LIQUID_VALIDATOR, page, |_, _, stored| {
        liquid_validators.push(decode(stored)?);
        Ok(())
    })
    .map_err(|e| internal(e.go_error_string()))?;
    Ok(QueryLiquidValidatorsResponse {
        liquid_validators,
        pagination: Some(pagination),
    }
    .encode_to_vec())
}
