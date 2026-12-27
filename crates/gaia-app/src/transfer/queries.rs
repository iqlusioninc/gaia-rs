use celestia_proto::cosmos::base::query::v1beta1::{PageRequest, PageResponse};
use celestia_proto::cosmos::base::v1beta1::Coin;
use celestia_proto::ibc::applications::transfer::v1::Params;
use grpc_query::QResult;
use grpc_query::error::{invalid_arg, not_found};
use grpc_query::pagination::paginate;
use grpc_query::util::{decode, go_hex_decode, validate_denom};
use prost::Message;
use sdk::Context;
use sdk::error::go_panic;
use x_ibc::errors::channel as channel_errors;
use x_ibc::host;

use super::{DENOM_KEY, Denom, StoredDenom};
use crate::query::{run, types};

const STORE: &str = x_transfer::STORE_KEY;

types! { "ibc.applications.transfer.v1"
    QueryDenomRequest {
        hash: String = (string, tag = "1"),
    }
    QueryDenomResponse {
        denom: Option<StoredDenom> = (message, optional, tag = "1"),
    }
    QueryDenomsRequest {
        pagination: Option<PageRequest> = (message, optional, tag = "1"),
    }
    QueryDenomsResponse {
        denoms: Vec<StoredDenom> = (message, repeated, tag = "1"),
        pagination: Option<PageResponse> = (message, optional, tag = "2"),
    }
    QueryParamsRequest {}
    QueryParamsResponse {
        params: Option<Params> = (message, optional, tag = "1"),
    }
    QueryDenomHashRequest {
        trace: String = (string, tag = "1"),
    }
    QueryDenomHashResponse {
        hash: String = (string, tag = "1"),
    }
    QueryEscrowAddressRequest {
        port_id: String = (string, tag = "1"),
        channel_id: String = (string, tag = "2"),
    }
    QueryEscrowAddressResponse {
        escrow_address: String = (string, tag = "1"),
    }
    QueryTotalEscrowForDenomRequest {
        denom: String = (string, tag = "1"),
    }
    QueryTotalEscrowForDenomResponse {
        amount: Option<Coin> = (message, optional, tag = "1"),
    }
}

/// The answer, if it is a query for this module.
pub(crate) fn answer(
    ctx: &mut Context<'_>,
    path: &str,
    request: &[u8],
) -> Option<QResult<Vec<u8>>> {
    let method = path.strip_prefix("/ibc.applications.transfer.v1.Query/")?;
    Some(match method {
        "Denom" => run(ctx, request, denom),
        "Denoms" => run(ctx, request, denoms),
        "Params" => run(ctx, request, |ctx, _: QueryParamsRequest| {
            let params = Some(x_transfer::get_params(ctx)?);
            Ok(QueryParamsResponse { params })
        }),
        "DenomHash" => run(ctx, request, denom_hash),
        "EscrowAddress" => run(ctx, request, escrow_address),
        "TotalEscrowForDenom" => run(ctx, request, total_escrow),
        _ => return None,
    })
}

fn denom_not_found(name: &str) -> grpc_query::QueryError {
    not_found(format!("{name}: denomination not found"))
}

fn denom(ctx: &mut Context<'_>, query: QueryDenomRequest) -> QResult<QueryDenomResponse> {
    let hash = query.hash.strip_prefix("ibc/").unwrap_or(&query.hash);
    let hash = go_hex_decode(hash)
        .and_then(|hash| match hash.len() {
            0 | 32 => Ok(hash),
            len => Err(format!("expected size to be 32 bytes, got {len} bytes")),
        })
        .map_err(|e| invalid_arg(format!("invalid denom trace hash: , error: {e}")))?;
    let key = [&[DENOM_KEY], hash.as_slice()].concat();
    let stored = ctx.get(STORE, &key)?.unwrap_or_default();
    if stored.is_empty() {
        return Err(denom_not_found(&query.hash));
    }
    let denom = StoredDenom::decode(stored.as_slice()).map_err(|e| go_panic(e.to_string()))?;
    Ok(QueryDenomResponse { denom: Some(denom) })
}

fn denoms(ctx: &mut Context<'_>, query: QueryDenomsRequest) -> QResult<QueryDenomsResponse> {
    let mut denoms: Vec<StoredDenom> = vec![];
    let page = query.pagination.as_ref();
    let page = paginate(ctx, STORE, &[DENOM_KEY], page, |_, _, stored| {
        denoms.push(decode(stored)?);
        Ok(())
    })?;
    // `Denoms.Less`: a path has the hops, and the base after them.
    let hops = |denom: &StoredDenom| {
        let hops = denom.trace.iter();
        let hops = hops.map(|hop| format!("{}/{}/", hop.port_id, hop.channel_id));
        hops.collect::<String>()
    };
    denoms.sort_by_cached_key(|denom| (denom.base.clone(), denom.trace.len(), hops(denom)));
    let pagination = Some(page);
    Ok(QueryDenomsResponse { denoms, pagination })
}

fn denom_hash(
    ctx: &mut Context<'_>,
    query: QueryDenomHashRequest,
) -> QResult<QueryDenomHashResponse> {
    let denom = Denom::parse(&query.trace)?;
    denom.validate().map_err(|e| invalid_arg(e.log))?;
    let hash = denom.hash();
    if !ctx.has(STORE, &[&[DENOM_KEY], hash.as_slice()].concat())? {
        return Err(denom_not_found(&query.trace));
    }
    let hash = hex::encode_upper(hash);
    Ok(QueryDenomHashResponse { hash })
}

fn escrow_address(
    ctx: &mut Context<'_>,
    query: QueryEscrowAddressRequest,
) -> QResult<QueryEscrowAddressResponse> {
    let (port, channel) = (&query.port_id, &query.channel_id);
    host::port_identifier_validator(port).map_err(|e| invalid_arg(e.log))?;
    host::channel_identifier_validator(channel).map_err(|e| invalid_arg(e.log))?;
    if !ctx.has(x_ibc::STORE_KEY, &host::channel_key(port, channel))? {
        let log = format!("port ID ({port}) channel ID ({channel})");
        return Err(not_found(channel_errors::channel_not_found(log).log));
    }
    let address = x_transfer::escrow_address(port, channel);
    Ok(QueryEscrowAddressResponse {
        escrow_address: x_auth::bech32(&address)?,
    })
}

fn total_escrow(
    ctx: &mut Context<'_>,
    query: QueryTotalEscrowForDenomRequest,
) -> QResult<QueryTotalEscrowForDenomResponse> {
    validate_denom(&query.denom)?;
    let total = x_transfer::get_total_escrow_for_denom(ctx, &query.denom)?;
    let amount = Coin {
        denom: total.denom,
        amount: total.amount,
    };
    Ok(QueryTotalEscrowForDenomResponse {
        amount: Some(amount),
    })
}
