use celestia_proto::cosmos::base::query::v1beta1::{PageRequest, PageResponse};
use grpc_query::QResult;
use grpc_query::error::{invalid_arg, not_found};
use grpc_query::pagination::{Collection, collection_paginate};
use grpc_query::util::go_hex_decode;
use sdk::Context;

use super::code::is_stored;
use super::{Contracts, STORE, error};
use crate::query::{run, types};

types! { "ibc.lightclients.wasm.v1"
    QueryCodeRequest {
        checksum: String = (string, tag = "1"),
    }
    QueryCodeResponse {
        data: Vec<u8> = (bytes = "vec", tag = "1"),
    }
    QueryChecksumsRequest {
        pagination: Option<PageRequest> = (message, optional, tag = "1"),
    }
    QueryChecksumsResponse {
        checksums: Vec<String> = (string, repeated, tag = "1"),
        pagination: Option<PageResponse> = (message, optional, tag = "2"),
    }
}

/// The answer, if it is a query for this module.
pub(crate) fn answer(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    path: &str,
    request: &[u8],
) -> Option<QResult<Vec<u8>>> {
    let method = path.strip_prefix("/ibc.lightclients.wasm.v1.Query/")?;
    Some(match method {
        "Code" => run(ctx, request, |ctx, query| code(ctx, contracts, &query)),
        "Checksums" => run(ctx, request, checksums),
        _ => return None,
    })
}

fn code(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    query: &QueryCodeRequest,
) -> QResult<QueryCodeResponse> {
    let checksum = go_hex_decode(&query.checksum).map_err(|_| invalid_arg("invalid checksum"))?;
    if !is_stored(ctx, &checksum)? {
        return Err(not_found(error(10, &query.checksum).log));
    }
    let data = contracts.byte_code(STORE, &checksum)?;
    Ok(QueryCodeResponse { data })
}

fn checksums(
    ctx: &mut Context<'_>,
    query: QueryChecksumsRequest,
) -> QResult<QueryChecksumsResponse> {
    let all = Collection {
        store: STORE,
        prefix: &[0],
    };
    let page = query.pagination.as_ref();
    let (checksums, page) =
        collection_paginate(ctx, all, page, None, |_, key, _| Ok(hex::encode(key)))?;
    Ok(QueryChecksumsResponse {
        checksums,
        pagination: Some(page),
    })
}
