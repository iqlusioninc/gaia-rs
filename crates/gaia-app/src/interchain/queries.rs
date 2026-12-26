//! `MsgModuleQuerySafe`: queries that an interchain account makes, and any
//! other account can.

pub(crate) use celestia_proto::ibc::applications::interchain_accounts::host::v1::{
    MsgModuleQuerySafe, MsgModuleQuerySafeResponse,
};
use grpc_query::QueryError;
use prost::Message;
use prost::encoding::{DecodeContext, WireType, decode_key, decode_varint, skip_field};
use sdk::error::{go_panic, internal};
use sdk::{Context, Result, SdkError};
use x_ibc::errors::ibc as ibc_errors;

use crate::wasm::Contracts;
use crate::{ibc, liquid, unsupported, wasm};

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
        if has_empty_key(&request.data) {
            return Err(unsupported("a query for a page with an empty key"));
        }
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

/// What of a page shows whether its key matters although it is empty.
#[derive(Clone, PartialEq, Message)]
struct Page {
    #[prost(bytes = "vec", optional, tag = "1")]
    key: Option<Vec<u8>>,
    #[prost(uint64, tag = "2")]
    offset: u64,
    #[prost(bool, tag = "5")]
    reverse: bool,
}

/// Whether the request may have a page with a key that is empty but present.
/// To Go that is a key, which excludes an offset and is where a reversed page
/// starts. The shared crates take it for no key.
fn has_empty_key(request: &[u8]) -> bool {
    let mut rest = request;
    let mut is_empty = false;
    let mut is_relevant = false;
    while let Ok((tag, wire_type)) = decode_key(&mut rest) {
        if wire_type != WireType::LengthDelimited {
            if skip_field(wire_type, tag, &mut rest, DecodeContext::default()).is_err() {
                break;
            }
            continue;
        }
        let len = decode_varint(&mut rest).map(usize::try_from);
        let Ok(Ok(Some((field, after)))) = len.map(|len| len.map(|len| rest.split_at_checked(len)))
        else {
            break;
        };
        rest = after;
        if let Ok(page) = Page::decode(field) {
            is_empty |= page.key.is_some_and(|key| key.is_empty());
            is_relevant |= page.offset > 0 || page.reverse;
        }
    }
    is_empty && is_relevant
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
    let handler = is_allowed.then(|| grpc_query::router().route(path))??;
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
    use super::has_empty_key;

    #[test]
    fn finds_empty_keys_of_pages() {
        // An address, then a page.
        let request = |page: &[u8]| {
            let mut request = b"\x0a\x02ab".to_vec();
            prost::encoding::bytes::encode(2, &page.to_vec(), &mut request);
            request
        };
        assert!(has_empty_key(&request(&[0x0a, 0, 0x10, 1])));
        assert!(has_empty_key(&request(&[0x0a, 0, 0x28, 1])));
        assert!(!has_empty_key(&request(&[0x0a, 0])));
        assert!(!has_empty_key(&request(&[0x0a, 1, 7, 0x28, 1])));
        assert!(!has_empty_key(&request(&[0x10, 1])));
        // A number before the page.
        assert!(has_empty_key(&[0x08, 5, 0x12, 4, 0x0a, 0, 0x10, 1]));
        assert!(!has_empty_key(&[0x0a, 9]));
    }

    #[test]
    fn answers_as_gaia_does() {
        let fixtures = include_str!("../../testdata/queries.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }
}
