//! `DistributionQuerier`.

use cosmwasm_std::DistributionQuery;
use sdk::Context;
use sdk::dec_coins::DecCoins;
use serde::Serialize;
use x_distribution::{keeper, store};
use x_staking::types::{Delegation, Validator};

use super::{Result, go_json, staking};
use crate::unsupported;

#[derive(Serialize)]
struct JsonDecCoin {
    amount: String,
    denom: String,
}

fn json(coins: &DecCoins) -> Vec<JsonDecCoin> {
    let coin = |coin: &sdk::dec_coins::DecCoin| JsonDecCoin {
        amount: coin.amount.to_string(),
        denom: coin.denom.clone(),
    };
    coins.0.iter().map(coin).collect()
}

#[derive(Serialize)]
struct WithdrawAddress {
    withdraw_address: String,
}

#[derive(Serialize)]
struct Rewards {
    rewards: Vec<JsonDecCoin>,
}

#[derive(Serialize)]
struct DelegatorReward {
    reward: Vec<JsonDecCoin>,
    validator_address: String,
}

#[derive(Serialize)]
struct TotalRewards {
    rewards: Vec<DelegatorReward>,
    total: Vec<JsonDecCoin>,
}

#[derive(Serialize)]
struct Validators {
    validators: Option<Vec<String>>,
}

pub(super) fn answer(ctx: &mut Context<'_>, query: DistributionQuery) -> Result<Vec<u8>> {
    match query {
        DistributionQuery::DelegatorWithdrawAddress { delegator_address } => {
            let delegator = parse_delegator(&delegator_address)?;
            let address = store::get_withdraw_addr(ctx, &delegator)?;
            go_json(&WithdrawAddress {
                withdraw_address: x_auth::bech32(&address)?,
            })
        }
        DistributionQuery::DelegationRewards {
            delegator_address,
            validator_address,
        } => {
            check_present(&delegator_address, "delegator")?;
            check_present(&validator_address, "validator")?;
            let operator = sdk::address::val_codec_to_bytes(&validator_address)?;
            let validator = x_staking::store::validator(ctx, &operator)?;
            let delegator = parse_delegator(&delegator_address)?;
            go_json(&Rewards {
                rewards: json(&rewards_of(ctx, &delegator, &operator, &validator)?),
            })
        }
        DistributionQuery::DelegationTotalRewards { delegator_address } => {
            let delegator = parse_delegator(&delegator_address)?;
            let mut total = DecCoins::new();
            let mut all = vec![];
            // Gas can run out at each one, so they are not read beforehand.
            let prefix = x_staking::keys::delegations(&delegator);
            let mut stored = ctx.prefix_iter(x_staking::STORE_KEY, &prefix)?;
            while let Some((_, delegation)) = stored.next(ctx)? {
                let delegation = Delegation::decode(&delegation)?;
                let reward = delegation_rewards(ctx, &delegation).map_err(|e| {
                    if ctx.gas.first_out_of_gas().is_some() {
                        return e;
                    }
                    // Go panics.
                    unsupported(&format!("rewards of a contract ({})", e.log))
                })?;
                total = total.add(&reward)?;
                all.push(DelegatorReward {
                    reward: json(&reward),
                    validator_address: delegation.validator_address,
                });
            }
            go_json(&TotalRewards {
                rewards: all,
                total: json(&total),
            })
        }
        DistributionQuery::DelegatorValidators { delegator_address } => {
            let delegator = parse_delegator(&delegator_address)?;
            let validators: Vec<_> = staking::delegations(ctx, &delegator)?
                .into_iter()
                .map(|delegation| delegation.validator_address)
                .collect();
            go_json(&Validators {
                // Go has a nil slice for none.
                validators: Some(validators).filter(|validators| !validators.is_empty()),
            })
        }
        _ => Err(unsupported("a contract's distribution query").into()),
    }
}

fn parse_delegator(address: &str) -> sdk::Result<Vec<u8>> {
    check_present(address, "delegator")?;
    sdk::address::acc_codec_to_bytes(address)
}

/// Go's error is a gRPC status, which has no code of the SDK.
fn check_present(address: &str, whose: &str) -> sdk::Result<()> {
    if address.is_empty() {
        let log = format!("rpc error: code = InvalidArgument desc = empty {whose} address");
        return Err(sdk::error::internal(log));
    }
    Ok(())
}

/// `Querier.DelegationRewards`. Its changes are dropped with the query's.
pub(super) fn rewards(
    ctx: &mut Context<'_>,
    delegator: &[u8],
    operator: &[u8],
) -> sdk::Result<DecCoins> {
    let validator = x_staking::store::validator(ctx, operator)?;
    rewards_of(ctx, delegator, operator, &validator)
}

fn rewards_of(
    ctx: &mut Context<'_>,
    delegator: &[u8],
    operator: &[u8],
    validator: &Validator,
) -> sdk::Result<DecCoins> {
    let delegation = x_staking::store::get_delegation(ctx, delegator, operator)?
        .ok_or_else(x_staking::errors::no_delegation)?;
    let period = keeper::increment_validator_period(ctx, validator)?;
    keeper::calculate_delegation_rewards(ctx, validator, &delegation, period)
}

fn delegation_rewards(ctx: &mut Context<'_>, delegation: &Delegation) -> sdk::Result<DecCoins> {
    let operator = x_staking::addr::val_from_string(&delegation.validator_address)?;
    let validator = x_staking::store::validator(ctx, &operator)?;
    let period = keeper::increment_validator_period(ctx, &validator)?;
    keeper::calculate_delegation_rewards(ctx, &validator, delegation, period)
}
