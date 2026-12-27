use grpc_query::QResult;
use sdk::{Context, Result};

use super::{DenomAuthorityMetadata, Params, STORE, get_admin, get_params};
use crate::query::{run, types};

types! { "osmosis.tokenfactory.v1beta1"
    QueryParamsRequest {}
    QueryParamsResponse {
        params: Option<Params> = (message, optional, tag = "1"),
    }
    QueryDenomAuthorityMetadataRequest {
        denom: String = (string, tag = "1"),
    }
    QueryDenomAuthorityMetadataResponse {
        authority_metadata: Option<DenomAuthorityMetadata> = (message, optional, tag = "1"),
    }
    QueryDenomsFromCreatorRequest {
        creator: String = (string, tag = "1"),
    }
    QueryDenomsFromCreatorResponse {
        denoms: Vec<String> = (string, repeated, tag = "1"),
    }
    QueryDenomsFromAdminRequest {
        admin: String = (string, tag = "1"),
    }
    QueryDenomsFromAdminResponse {
        denoms: Vec<String> = (string, repeated, tag = "1"),
    }
}

/// The answer, if it is a query for this module.
pub(crate) fn answer(
    ctx: &mut Context<'_>,
    path: &str,
    request: &[u8],
) -> Option<QResult<Vec<u8>>> {
    let method = path.strip_prefix("/osmosis.tokenfactory.v1beta1.Query/")?;
    Some(match method {
        "Params" => run(ctx, request, |ctx, _: QueryParamsRequest| {
            let params = Some(get_params(ctx)?);
            Ok(QueryParamsResponse { params })
        }),
        "DenomAuthorityMetadata" => run(ctx, request, authority),
        "DenomsFromCreator" => run(ctx, request, |ctx, query: QueryDenomsFromCreatorRequest| {
            let denoms = denoms_by(ctx, &query.creator)?;
            Ok(QueryDenomsFromCreatorResponse { denoms })
        }),
        "DenomsFromAdmin" => run(ctx, request, denoms_from_admin),
        _ => return None,
    })
}

fn authority(
    ctx: &mut Context<'_>,
    query: QueryDenomAuthorityMetadataRequest,
) -> QResult<QueryDenomAuthorityMetadataResponse> {
    let admin = get_admin(ctx, &query.denom)?;
    Ok(QueryDenomAuthorityMetadataResponse {
        authority_metadata: Some(DenomAuthorityMetadata { admin }),
    })
}

/// `GetDenomsFromCreator`.
pub(super) fn denoms_by(ctx: &mut Context<'_>, creator: &str) -> Result<Vec<String>> {
    let prefix = format!("creator|{creator}|");
    let mut denoms = vec![];
    let mut stored = ctx.prefix_iter(STORE, prefix.as_bytes())?;
    while let Some((key, _)) = stored.next(ctx)? {
        denoms.push(gostr::from_go_bytes(&key[prefix.len()..]).into_owned());
    }
    Ok(denoms)
}

fn denoms_from_admin(
    ctx: &mut Context<'_>,
    query: QueryDenomsFromAdminRequest,
) -> QResult<QueryDenomsFromAdminResponse> {
    let mut denoms = vec![];
    let mut stored = ctx.prefix_iter(STORE, b"creator|")?;
    while let Some((_, denom)) = stored.next(ctx)? {
        let denom = gostr::from_go_vec(denom);
        if get_admin(ctx, &denom)? == query.admin {
            denoms.push(denom);
        }
    }
    Ok(QueryDenomsFromAdminResponse { denoms })
}
