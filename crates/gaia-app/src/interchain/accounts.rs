//! The queries about the accounts that this chain controls.

use celestia_proto::ibc::applications::interchain_accounts::controller::v1::Params;
use grpc_query::QResult;
use grpc_query::error::{invalid_arg, not_found};
use sdk::Context;

use super::{PORT_PREFIX, STORE, error, key, params};
use crate::query::{run, types};

types! { "ibc.applications.interchain_accounts.controller.v1"
    QueryInterchainAccountRequest {
        owner: String = (string, tag = "1"),
        connection_id: String = (string, tag = "2"),
    }
    QueryInterchainAccountResponse {
        address: String = (string, tag = "1"),
    }
    QueryParamsRequest {}
    QueryParamsResponse {
        params: Option<Params> = (message, optional, tag = "1"),
    }
}

/// The answer, if it is such a query.
pub(crate) fn answer(
    ctx: &mut Context<'_>,
    path: &str,
    request: &[u8],
) -> Option<QResult<Vec<u8>>> {
    let service = "/ibc.applications.interchain_accounts.controller.v1.Query/";
    Some(match path.strip_prefix(service)? {
        "InterchainAccount" => run(ctx, request, account),
        "Params" => run(ctx, request, |ctx, _: QueryParamsRequest| {
            let params = Some(params(ctx)?);
            Ok(QueryParamsResponse { params })
        }),
        _ => return None,
    })
}

fn account(
    ctx: &mut Context<'_>,
    query: QueryInterchainAccountRequest,
) -> QResult<QueryInterchainAccountResponse> {
    if query.owner.trim().is_empty() {
        let log = error(13, "owner address cannot be empty").log;
        let log = format!("failed to generate portID from owner address: {log}");
        return Err(invalid_arg(log));
    }
    let port = format!("{PORT_PREFIX}{}", query.owner);
    let connection = &query.connection_id;
    let address = ctx.get(STORE, &key("owner", &port, connection))?;
    let address = address.filter(|address| !address.is_empty());
    let address = address.ok_or_else(|| {
        not_found(format!(
            "failed to retrieve account address for {port} on connection {connection}"
        ))
    })?;
    let address = gostr::from_go_vec(address);
    Ok(QueryInterchainAccountResponse { address })
}
