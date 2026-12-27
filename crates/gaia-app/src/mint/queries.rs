use grpc_query::QResult;
use sdk::Context;

use super::{MINTER_KEY, Minter, PARAMS_KEY, Params, STORE, load};
use crate::query::{run, types};

types! { "cosmos.mint.v1beta1"
    QueryParamsRequest {}
    QueryParamsResponse {
        params: Option<Params> = (message, optional, tag = "1"),
    }
    QueryInflationRequest {}
    QueryInflationResponse {
        inflation: Vec<u8> = (bytes = "vec", tag = "1"),
    }
    QueryAnnualProvisionsRequest {}
    QueryAnnualProvisionsResponse {
        annual_provisions: Vec<u8> = (bytes = "vec", tag = "1"),
    }
}

/// The answer, if it is a query for this module.
pub(crate) fn answer(
    ctx: &mut Context<'_>,
    path: &str,
    request: &[u8],
) -> Option<QResult<Vec<u8>>> {
    Some(match path.strip_prefix("/cosmos.mint.v1beta1.Query/")? {
        "Params" => run(ctx, request, |ctx, _: QueryParamsRequest| {
            let params = Some(load(ctx, STORE, PARAMS_KEY)?);
            Ok(QueryParamsResponse { params })
        }),
        "Inflation" => run(ctx, request, |ctx, _: QueryInflationRequest| {
            let Minter { inflation, .. } = load(ctx, STORE, MINTER_KEY)?;
            Ok(QueryInflationResponse { inflation })
        }),
        "AnnualProvisions" => run(ctx, request, |ctx, _: QueryAnnualProvisionsRequest| {
            let Minter {
                annual_provisions, ..
            } = load(ctx, STORE, MINTER_KEY)?;
            Ok(QueryAnnualProvisionsResponse { annual_provisions })
        }),
        _ => return None,
    })
}
