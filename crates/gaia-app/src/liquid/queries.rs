//! The queries for this module. Interchain accounts can make the first two.

use celestia_proto::cosmos::base::query::v1beta1::{PageRequest, PageResponse};
use celestia_proto::cosmos::base::v1beta1::{Coin, DecCoin};
use cosmos_sdk_types::address::bech32::Codec;
use grpc_query::error::internal;
use grpc_query::pagination::{filtered_paginate, paginate};
use grpc_query::util::{acc, codec_to_bytes, decode, valoper};
use grpc_query::{QResult, QueryError};
use math::Int;
use sdk::Context;
use sdk::coins::math_err;
use sdk::dec_coins::DecCoins;
use x_distribution::keeper as distribution;
use x_staking::store as staking;

use super::lock::{self, Lock};
use super::records::{self, TokenizeShareRecord};
use super::{LIQUID_VALIDATOR, LiquidValidator, STORE, cap};
use crate::query::{run, types};

types! { "gaia.liquid.v1beta1"
    QueryParamsRequest {}
    QueryParamsResponse {
        params: Option<cap::Params> = (message, optional, tag = "1"),
    }
    QueryLiquidValidatorsRequest {
        pagination: Option<PageRequest> = (message, optional, tag = "1"),
    }
    QueryLiquidValidatorsResponse {
        liquid_validators: Vec<LiquidValidator> = (message, repeated, tag = "1"),
        pagination: Option<PageResponse> = (message, optional, tag = "2"),
    }
    QueryLiquidValidatorRequest {
        validator_addr: String = (string, tag = "1"),
    }
    QueryLiquidValidatorResponse {
        liquid_validator: Option<LiquidValidator> = (message, optional, tag = "1"),
    }
    QueryTokenizeShareRecordByIdRequest {
        id: u64 = (uint64, tag = "1"),
    }
    QueryTokenizeShareRecordByDenomRequest {
        denom: String = (string, tag = "1"),
    }
    // Also the response of the query by denom.
    QueryTokenizeShareRecordByIdResponse {
        record: Option<TokenizeShareRecord> = (message, optional, tag = "1"),
    }
    QueryTokenizeShareRecordsOwnedRequest {
        owner: String = (string, tag = "1"),
    }
    QueryTokenizeShareRecordsOwnedResponse {
        records: Vec<TokenizeShareRecord> = (message, repeated, tag = "1"),
    }
    QueryAllTokenizeShareRecordsRequest {
        pagination: Option<PageRequest> = (message, optional, tag = "1"),
    }
    QueryAllTokenizeShareRecordsResponse {
        records: Vec<TokenizeShareRecord> = (message, repeated, tag = "1"),
        pagination: Option<PageResponse> = (message, optional, tag = "2"),
    }
    QueryLastTokenizeShareRecordIdRequest {}
    QueryLastTokenizeShareRecordIdResponse {
        id: u64 = (uint64, tag = "1"),
    }
    QueryTotalTokenizeSharedAssetsRequest {}
    QueryTotalTokenizeSharedAssetsResponse {
        value: Option<Coin> = (message, optional, tag = "1"),
    }
    QueryTotalLiquidStaked {}
    QueryTotalLiquidStakedResponse {
        tokens: String = (string, tag = "1"),
    }
    QueryTokenizeShareLockInfo {
        address: String = (string, tag = "1"),
    }
    QueryTokenizeShareLockInfoResponse {
        status: String = (string, tag = "1"),
        expiration_time: String = (string, tag = "2"),
    }
    QueryTokenizeShareRecordRewardRequest {
        owner_address: String = (string, tag = "1"),
    }
    TokenizeShareRecordReward {
        record_id: u64 = (uint64, tag = "1"),
        reward: Vec<DecCoin> = (message, repeated, tag = "2"),
    }
    QueryTokenizeShareRecordRewardResponse {
        rewards: Vec<TokenizeShareRecordReward> = (message, repeated, tag = "1"),
        total: Vec<DecCoin> = (message, repeated, tag = "2"),
    }
}

const SERVICE: &str = "/gaia.liquid.v1beta1.Query/";

/// The answer, if it is a query that a transaction may make too.
pub(crate) fn answer(
    ctx: &mut Context<'_>,
    path: &str,
    request: &[u8],
) -> Option<QResult<Vec<u8>>> {
    Some(match path.strip_prefix(SERVICE)? {
        "Params" => run(ctx, request, |ctx, _: QueryParamsRequest| {
            let params = Some(cap::params(ctx)?);
            Ok(QueryParamsResponse { params })
        }),
        "LiquidValidators" => run(ctx, request, validators),
        _ => return None,
    })
}

/// The answer to any query for this module, from outside of the chain.
pub(crate) fn answer_outside(
    ctx: &mut Context<'_>,
    path: &str,
    request: &[u8],
) -> Option<QResult<Vec<u8>>> {
    Some(match path.strip_prefix(SERVICE)? {
        "LiquidValidator" => run(ctx, request, |ctx, query: QueryLiquidValidatorRequest| {
            let operator = codec_to_bytes(&query.validator_addr, valoper())?;
            let liquid_validator = Some(cap::validator(ctx, &operator)?);
            Ok(QueryLiquidValidatorResponse { liquid_validator })
        }),
        "TokenizeShareRecordById" => run(
            ctx,
            request,
            |ctx, query: QueryTokenizeShareRecordByIdRequest| {
                let record = Some(records::must_get(ctx, query.id)?);
                Ok(QueryTokenizeShareRecordByIdResponse { record })
            },
        ),
        "TokenizeShareRecordByDenom" => run(
            ctx,
            request,
            |ctx, query: QueryTokenizeShareRecordByDenomRequest| {
                let record = Some(records::by_denom(ctx, &query.denom)?);
                Ok(QueryTokenizeShareRecordByIdResponse { record })
            },
        ),
        "TokenizeShareRecordsOwned" => run(
            ctx,
            request,
            |ctx, query: QueryTokenizeShareRecordsOwnedRequest| {
                let owner = codec_to_bytes(&query.owner, acc())?;
                let records = records::by_owner(ctx, &owner)?;
                Ok(QueryTokenizeShareRecordsOwnedResponse { records })
            },
        ),
        "AllTokenizeShareRecords" => run(ctx, request, all_records),
        "LastTokenizeShareRecordId" => run(
            ctx,
            request,
            |ctx, _: QueryLastTokenizeShareRecordIdRequest| {
                let id = records::last_id(ctx)?;
                Ok(QueryLastTokenizeShareRecordIdResponse { id })
            },
        ),
        "TotalTokenizeSharedAssets" => run(ctx, request, total_tokenized),
        "TotalLiquidStaked" => run(ctx, request, |ctx, _: QueryTotalLiquidStaked| {
            let tokens = cap::total(ctx)?.to_string();
            Ok(QueryTotalLiquidStakedResponse { tokens })
        }),
        "TokenizeShareLockInfo" => run(ctx, request, lock_info),
        "TokenizeShareRecordReward" => run(ctx, request, rewards),
        _ => return answer(ctx, path, request),
    })
}

fn validators(
    ctx: &mut Context<'_>,
    query: QueryLiquidValidatorsRequest,
) -> QResult<QueryLiquidValidatorsResponse> {
    let mut liquid_validators = vec![];
    let page = query.pagination.as_ref();
    let pagination = paginate(ctx, STORE, LIQUID_VALIDATOR, page, |_, _, stored| {
        liquid_validators.push(decode(stored)?);
        Ok(())
    })
    .map_err(|e| internal(e.go_error_string()))?;
    Ok(QueryLiquidValidatorsResponse {
        liquid_validators,
        pagination: Some(pagination),
    })
}

fn all_records(
    ctx: &mut Context<'_>,
    query: QueryAllTokenizeShareRecordsRequest,
) -> QResult<QueryAllTokenizeShareRecordsResponse> {
    let mut all = vec![];
    let page = query.pagination.as_ref();
    let pagination = filtered_paginate(
        ctx,
        STORE,
        &[records::RECORD],
        page,
        |_, _, stored, is_in| {
            let record = decode(stored)?;
            if is_in {
                all.push(record);
            }
            Ok(true)
        },
    )
    .map_err(|e| internal(e.go_error_string()))?;
    Ok(QueryAllTokenizeShareRecordsResponse {
        records: all,
        pagination: Some(pagination),
    })
}

fn total_tokenized(
    ctx: &mut Context<'_>,
    _: QueryTotalTokenizeSharedAssetsRequest,
) -> QResult<QueryTotalTokenizeSharedAssetsResponse> {
    let mut total = Int::zero();
    for record in records::all(ctx)? {
        let operator = codec_to_bytes(&record.validator, valoper())?;
        let validator = staking::validator(ctx, &operator)?;
        let delegation = staking::get_delegation(ctx, &record.account(), &operator)?
            .ok_or_else(x_staking::errors::no_delegation)?;
        let tokens = validator.tokens_from_shares(&delegation.shares)?;
        total = tokens
            .round_int()
            .and_then(|tokens| total.checked_add(&tokens))
            .map_err(math_err)?;
    }
    let value = Coin {
        denom: staking::bond_denom(ctx)?,
        amount: total.to_string(),
    };
    Ok(QueryTotalTokenizeSharedAssetsResponse { value: Some(value) })
}

fn lock_info(
    ctx: &mut Context<'_>,
    query: QueryTokenizeShareLockInfo,
) -> QResult<QueryTokenizeShareLockInfoResponse> {
    // This query panics on a codec error. The recovered Go diagnostic
    // includes the site at which the executing SDK wrapped the error.
    let address = Codec::Auth(acc())
        .decode(&gostr::to_go_bytes(&query.address))
        .map_err(|err| QueryError::Panic(err.sdk_diagnostic(crate::SDK_VERSION)))?;
    let (status, expiration_time) = match lock::get(ctx, &address)? {
        Lock::Locked => ("LOCKED", String::new()),
        Lock::Unlocked => ("UNLOCKED", String::new()),
        Lock::Expiring(time) => ("LOCK_EXPIRING", sdk::time::go_time_string(&time)),
    };
    Ok(QueryTokenizeShareLockInfoResponse {
        status: format!("TOKENIZE_SHARE_LOCK_STATUS_{status}"),
        expiration_time,
    })
}

fn rewards(
    ctx: &mut Context<'_>,
    query: QueryTokenizeShareRecordRewardRequest,
) -> QResult<QueryTokenizeShareRecordRewardResponse> {
    let owner = codec_to_bytes(&query.owner_address, acc())?;
    let mut total = DecCoins::new();
    let mut rewards = vec![];
    for record in records::by_owner(ctx, &owner)? {
        let operator = codec_to_bytes(&record.validator, valoper())?;
        let account = record.account();
        let balances = x_bank::get_all_balances(ctx, &account)?;
        let mut reward = DecCoins::from_coins(&balances)?;
        let validator = staking::get_validator(ctx, &operator)?;
        let delegation = staking::get_delegation(ctx, &account, &operator)?;
        if let (Some(validator), Some(delegation)) = (validator, delegation) {
            let period = distribution::increment_validator_period(ctx, &validator)?;
            let earned =
                distribution::calculate_delegation_rewards(ctx, &validator, &delegation, period)?;
            reward = earned.add(&reward)?;
        } else if reward.is_zero() {
            continue;
        }
        total = total.add(&reward)?;
        rewards.push(TokenizeShareRecordReward {
            record_id: record.id,
            reward: reward.to_proto(),
        });
    }
    Ok(QueryTokenizeShareRecordRewardResponse {
        rewards,
        total: total.to_proto(),
    })
}

/// The recovered Go panic reports the SDK call site that wrapped the error.
#[test]
fn lock_query_uses_the_gaia_address_diagnostic()
-> Result<(), cosmos_sdk_types::address::bech32::EncodeError> {
    let stores = &mut super::tests::stores();
    let ctx = &mut super::tests::context(stores);
    for (prefix, size, expected) in [
        (
            "other",
            20,
            "hrp does not match bech32 prefix: expected 'cosmos' got 'other': internal logic error [cosmos/cosmos-sdk@v0.53.9/codec/address/bech32_codec.go:37]",
        ),
        (
            "cosmos",
            0,
            "addresses cannot be empty: unknown address [cosmos/cosmos-sdk@v0.53.9/types/address.go:173]",
        ),
        (
            "cosmos",
            256,
            "address max length is 255, got 256: unknown address [cosmos/cosmos-sdk@v0.53.9/types/address.go:177]",
        ),
    ] {
        let address =
            cosmos_sdk_types::address::bech32::convert_and_encode(prefix, &vec![1; size])?;
        let result = lock_info(ctx, QueryTokenizeShareLockInfo { address });
        assert_eq!(result.err(), Some(QueryError::Panic(expected.into())));
    }
    let result = lock_info(
        ctx,
        QueryTokenizeShareLockInfo {
            address: String::new(),
        },
    );
    assert_eq!(
        result.err(),
        Some(QueryError::Panic(
            "empty address string is not allowed".into()
        ))
    );
    Ok(())
}
