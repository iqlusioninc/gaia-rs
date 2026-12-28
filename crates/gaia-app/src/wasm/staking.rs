//! `StakingQuerier`.

use cosmwasm_std::StakingQuery;
use sdk::Context;
use sdk::coins::Coin;
use sdk::error::sdk as errors;
use serde::Serialize;
use x_staking::types::{Delegation, Validator};
use x_staking::{keys, store};

use super::query::parse_address;
use super::{JsonCoin, Result, distribution, go_json};
use crate::unsupported;

#[derive(Serialize)]
struct BondedDenom {
    denom: String,
}

#[derive(Serialize)]
struct JsonValidator {
    address: String,
    commission: String,
    max_commission: String,
    max_change_rate: String,
}

impl From<Validator> for JsonValidator {
    fn from(validator: Validator) -> Self {
        Self {
            address: validator.operator_address,
            commission: validator.commission.rate.to_string(),
            max_commission: validator.commission.max_rate.to_string(),
            max_change_rate: validator.commission.max_change_rate.to_string(),
        }
    }
}

#[derive(Serialize)]
struct ValidatorResponse {
    validator: Option<JsonValidator>,
}

#[derive(Serialize)]
struct AllValidators {
    validators: Vec<JsonValidator>,
}

#[derive(Serialize)]
struct JsonDelegation {
    delegator: String,
    validator: String,
    amount: JsonCoin,
}

#[derive(Serialize)]
struct AllDelegations {
    delegations: Vec<JsonDelegation>,
}

#[derive(Serialize)]
struct DelegationResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    delegation: Option<FullDelegation>,
}

#[derive(Serialize)]
struct FullDelegation {
    delegator: String,
    validator: String,
    amount: JsonCoin,
    accumulated_rewards: Vec<JsonCoin>,
    can_redelegate: JsonCoin,
}

pub(super) fn answer(ctx: &mut Context<'_>, query: StakingQuery) -> Result<Vec<u8>> {
    match query {
        StakingQuery::BondedDenom {} => go_json(&BondedDenom {
            denom: store::bond_denom(ctx)?,
        }),
        StakingQuery::AllValidators {} => {
            let validators = bonded_validators(ctx)?;
            go_json(&AllValidators {
                validators: validators.into_iter().map(Into::into).collect(),
            })
        }
        StakingQuery::Validator { address } => {
            let operator = sdk::address::val_from_bech32(&address)?;
            let validator = store::get_validator(ctx, &operator)?;
            go_json(&ValidatorResponse {
                validator: validator.map(Into::into),
            })
        }
        StakingQuery::AllDelegations { delegator } => {
            let delegator = parse_address(&delegator)?;
            go_json(&AllDelegations {
                delegations: all_delegations(ctx, &delegator)?,
            })
        }
        StakingQuery::Delegation {
            delegator,
            validator,
        } => {
            let delegator = parse_address(&delegator)?;
            let operator = sdk::address::val_from_bech32(&validator)
                .map_err(|_| errors::invalid_address(&validator))?;
            let delegation = match store::get_delegation(ctx, &delegator, &operator)? {
                Some(delegation) => Some(full(ctx, &delegator, &operator, &delegation)?),
                None => None,
            };
            go_json(&DelegationResponse { delegation })
        }
        _ => Err(unsupported("a contract's staking query").into()),
    }
}

/// `GetBondedValidatorsByPower`. Unlike the shared one, it pays for moving past
/// the last validator when there are as many as allowed.
fn bonded_validators(ctx: &mut Context<'_>) -> Result<Vec<Validator>> {
    let max = usize::try_from(store::max_validators(ctx)?).unwrap_or(usize::MAX);
    let prefix = [keys::VALIDATORS_BY_POWER_INDEX];
    let end = cosmos_sdk_store::prefix_end(&prefix);
    let mut stored = ctx.reverse_iterator(x_staking::STORE_KEY, Some(&prefix), end.as_deref())?;
    let mut validators = vec![];
    while let Some((_, operator)) = stored.next(ctx)? {
        if validators.len() >= max {
            break;
        }
        let validator = store::validator(ctx, &operator)?;
        if validator.is_bonded() {
            validators.push(validator);
        }
    }
    Ok(validators)
}

/// The delegations of `delegator`, in the order of the store.
pub(super) fn delegations(ctx: &mut Context<'_>, delegator: &[u8]) -> Result<Vec<Delegation>> {
    let prefix = x_staking::keys::delegations(delegator);
    let mut delegations = vec![];
    let mut stored = ctx.prefix_iter(x_staking::STORE_KEY, &prefix)?;
    while let Some((_, delegation)) = stored.next(ctx)? {
        delegations.push(Delegation::decode(&delegation)?);
    }
    Ok(delegations)
}

/// `sdkToDelegations`, of `GetAllDelegatorDelegations`.
fn all_delegations(ctx: &mut Context<'_>, delegator: &[u8]) -> Result<Vec<JsonDelegation>> {
    let delegations = delegations(ctx, delegator)?;
    let denom = store::bond_denom(ctx)?;
    let mut all = vec![];
    for delegation in delegations {
        let operator = sdk::address::val_from_bech32(&delegation.validator_address)?;
        let validator = store::validator(ctx, &operator)?;
        all.push(JsonDelegation {
            amount: tokens(&validator, &delegation, &denom)?,
            delegator: delegation.delegator_address,
            validator: delegation.validator_address,
        });
    }
    Ok(all)
}

fn tokens(validator: &Validator, delegation: &Delegation, denom: &str) -> Result<JsonCoin> {
    let tokens = validator.tokens_from_shares(&delegation.shares)?;
    let tokens = tokens.truncate_int();
    Ok(JsonCoin::from(&Coin::with_amount(denom, tokens)))
}

/// `sdkToFullDelegation`.
fn full(
    ctx: &mut Context<'_>,
    delegator: &[u8],
    operator: &[u8],
    delegation: &Delegation,
) -> Result<FullDelegation> {
    let validator = store::validator(ctx, operator)?;
    let denom = store::bond_denom(ctx)?;
    let amount = || tokens(&validator, delegation, &denom);
    let can_redelegate = if store::has_receiving_redelegation(ctx, delegator, operator)? {
        JsonCoin::from(&Coin::new(denom.clone(), 0))
    } else {
        amount()?
    };
    // `getAccumulatedRewards`.
    let rewards = distribution::rewards(ctx, delegator, operator)?;
    Ok(FullDelegation {
        delegator: delegation.delegator_address.clone(),
        validator: delegation.validator_address.clone(),
        amount: amount()?,
        accumulated_rewards: rewards
            .0
            .iter()
            .map(|coin| JsonCoin {
                denom: coin.denom.clone(),
                amount: coin.amount.truncate_int().to_string(),
            })
            .collect(),
        can_redelegate,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

    use x_staking::types::BondStatus;

    use super::*;
    use crate::liquid::tests::{context, delegate, stores};

    #[test]
    fn charges_for_moving_past_the_last_validator() {
        let stores = &mut stores();
        let ctx = &mut context(stores);
        let operator = delegate(ctx);
        let operator = sdk::address::val_from_bech32(&operator).unwrap();
        let mut validator = store::validator(ctx, &operator).unwrap();
        validator.status = BondStatus::Bonded;
        store::set_validator(ctx, &validator).unwrap();
        store::set_validator_by_power_index(ctx, &validator).unwrap();

        let extra = [1, 2].map(|max_validators| {
            let mut params = store::get_params(ctx).unwrap();
            params.max_validators = max_validators;
            store::set_params(ctx, &params).unwrap();
            let before = ctx.gas.consumed();
            assert_eq!(bonded_validators(ctx).unwrap().len(), 1);
            let own = ctx.gas.consumed() - before;
            store::get_bonded_validators_by_power(ctx).unwrap();
            own - (ctx.gas.consumed() - before - own)
        });
        // 30, and 3 for each byte of the key and the address. With room for
        // more validators, the shared function moves on too.
        assert_eq!(extra, [30 + 3 * (30 + 20), 0]);
    }
}
