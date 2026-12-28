//! `MsgModuleQuerySafe`: queries that an interchain account makes, and any
//! other account can.

pub(crate) use celestia_proto::ibc::applications::interchain_accounts::host::v1::{
    MsgModuleQuerySafe, MsgModuleQuerySafeResponse,
};
use grpc_query::QueryError;
use sdk::error::{go_panic, internal};
use sdk::{Context, Result, SdkError};
use x_ibc::errors::ibc as ibc_errors;

use crate::wasm::Contracts;
use crate::{ibc, liquid, wasm};

/// The services of `newModuleQuerySafeAllowList` that come from the shared
/// crates. Of the others, each module knows its own queries.
const SHARED: [(&str, &[&str]); 3] = [
    (
        "/cosmos.auth.v1beta1.Query/",
        &[
            "Account",
            "AccountAddressByID",
            "AccountInfo",
            "Accounts",
            "ModuleAccountByName",
            "ModuleAccounts",
            "Params",
        ],
    ),
    (
        "/cosmos.bank.v1beta1.Query/",
        &[
            "AllBalances",
            "Balance",
            "DenomMetadata",
            "DenomMetadataByQueryString",
            "DenomOwners",
            "DenomOwnersByQuery",
            "DenomsMetadata",
            "Params",
            "SendEnabled",
            "SpendableBalanceByDenom",
            "SpendableBalances",
            "SupplyOf",
            "TotalSupply",
        ],
    ),
    (
        "/cosmos.staking.v1beta1.Query/",
        &[
            "Delegation",
            "DelegatorDelegations",
            "DelegatorUnbondingDelegations",
            "DelegatorValidator",
            "DelegatorValidators",
            "HistoricalInfo",
            "Params",
            "Pool",
            "Redelegations",
            "UnbondingDelegation",
            "Validator",
            "ValidatorDelegations",
            "ValidatorUnbondingDelegations",
            "Validators",
        ],
    ),
];

/// `ValidateBasic`.
pub(crate) fn validate(msg: &MsgModuleQuerySafe) -> Result<()> {
    crate::params::validate_signer(&msg.signer)?;
    if msg.requests.is_empty() {
        return Err(ibc_errors::invalid_request("no queries provided"));
    }
    Ok(())
}

/// Answers all of the queries, or none.
pub(crate) fn answer(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgModuleQuerySafe,
) -> Result<MsgModuleQuerySafeResponse> {
    let mut responses = vec![];
    for request in &msg.requests {
        let path = &request.path;
        let answer = answer_shared(ctx, path, &request.data)
            .or_else(|| wasm::queries::answer(ctx, contracts, path, &request.data))
            .or_else(|| liquid::queries::answer(ctx, path, &request.data))
            .or_else(|| ibc::queries::answer(ctx, contracts, path, &request.data));
        let Some(answer) = answer else {
            let log = format!("not module query safe: {path}");
            return Err(ibc_errors::invalid_request(log));
        };
        responses.push(answer.map_err(returned)?);
    }
    let height = u64::try_from(ctx.height()).map_err(|e| go_panic(e.to_string()))?;
    Ok(MsgModuleQuerySafeResponse { height, responses })
}

fn answer_shared(
    ctx: &mut Context<'_>,
    path: &str,
    request: &[u8],
) -> Option<core::result::Result<Vec<u8>, QueryError>> {
    let is_allowed = SHARED.iter().any(|(service, methods)| {
        path.strip_prefix(service)
            .is_some_and(|method| methods.contains(&method))
    });
    let handler = is_allowed.then(|| crate::query::shared_router().route(path))??;
    Some(handler(ctx, request))
}

/// The error as Go returns it. Only those of the SDK have a code.
fn returned(error: QueryError) -> SdkError {
    match error {
        QueryError::Sdk(error) => error,
        QueryError::Panic(log) => go_panic(log),
        other => internal(other.go_error_string()),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn answers_as_gaia_does() {
        let fixtures = include_str!("../../testdata/queries.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }
}
