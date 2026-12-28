//! `StakingQuerier`.

use cosmos_sdk_wasmd::staking::{self as wasm, DelegationKeeper};
use cosmwasm_std::StakingQuery;
use math::LegacyDec;
use sdk::error::sdk as errors;
use sdk::{Context, SdkError};
use serde::Serialize;
use x_staking::types::{Delegation, Validator};
use x_staking::{keys, store};

use super::query::parse_address;
use super::{Result, distribution, go_json};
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
            all_delegations(ctx, &delegator)
        }
        StakingQuery::Delegation {
            delegator,
            validator,
        } => {
            let delegator = parse_address(&delegator)?;
            let operator = sdk::address::val_from_bech32(&validator)
                .map_err(|_| errors::invalid_address(&validator))?;
            let response = wasm::delegation(
                super::vm::host_addresses(),
                &delegator,
                &operator,
                &mut Staking(ctx),
            )
            .map_err(keeper_error)?;
            go_json(&response)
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

/// Keep Gaia's metered context on every read, including the second
/// validator and delegation lookup inside the distribution keeper.
struct Staking<'a, 's>(&'a mut Context<'s>);

fn row(d: Delegation) -> wasm::Delegation<LegacyDec> {
    wasm::Delegation {
        delegator: d.delegator_address,
        validator: d.validator_address,
        shares: d.shares,
    }
}

fn keeper_error(err: wasm::Error<SdkError>) -> SdkError {
    match err {
        wasm::Error::Lookup(err) => err,
        wasm::Error::Delegator(msg) | wasm::Error::Validator(msg) => errors::invalid_address(msg),
    }
}

fn all_delegations(ctx: &mut Context<'_>, delegator: &[u8]) -> Result<Vec<u8>> {
    let rows = delegations(ctx, delegator)?.into_iter().map(row);
    let denom = store::bond_denom(ctx)?;
    let response =
        wasm::all_delegations(super::vm::host_addresses(), &denom, rows, |op, shares| {
            Staking::tokens(&store::validator(ctx, op)?, &shares)
        })
        .map_err(keeper_error)?;
    go_json(&response)
}

impl DelegationKeeper for Staking<'_, '_> {
    type Shares = LegacyDec;
    type Validator = Validator;
    type Error = SdkError;

    fn get_delegation(
        &mut self,
        owner: &[u8],
        op: &[u8],
    ) -> sdk::Result<Option<wasm::Delegation<LegacyDec>>> {
        Ok(store::get_delegation(self.0, owner, op)?.map(row))
    }

    fn validator(&mut self, op: &[u8]) -> sdk::Result<Validator> {
        store::validator(self.0, op)
    }

    fn bond_denom(&mut self) -> sdk::Result<String> {
        store::bond_denom(self.0)
    }

    fn tokens(validator: &Validator, shares: &LegacyDec) -> sdk::Result<String> {
        Ok(validator
            .tokens_from_shares(shares)?
            .truncate_int()
            .to_string())
    }

    fn receiving(&mut self, owner: &[u8], op: &[u8]) -> sdk::Result<bool> {
        store::has_receiving_redelegation(self.0, owner, op)
    }

    fn rewards(
        &mut self,
        owner: &[u8],
        op: &[u8],
        _: &Validator,
        _: &LegacyDec,
    ) -> sdk::Result<Vec<wasm::Coin>> {
        let rewards = distribution::rewards(self.0, owner, op)?;
        Ok(rewards
            .0
            .iter()
            .map(|coin| wasm::Coin {
                denom: coin.denom.clone(),
                amount: coin.amount.truncate_int().to_string(),
            })
            .collect())
    }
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

    #[test]
    fn wasmd_renders_stored_addresses_and_redelegation_limits() {
        // Go parses and then renders both stored addresses before returning them.
        let stores = &mut stores();
        let ctx = &mut context(stores);
        let operator = delegate(ctx);
        let op = sdk::address::val_from_bech32(&operator).unwrap();
        let owner = [1; 20];
        let account = x_auth::bech32(&owner).unwrap();
        let mut d = store::get_delegation(ctx, &owner, &op).unwrap().unwrap();
        d.delegator_address.make_ascii_uppercase();
        d.validator_address.make_ascii_uppercase();
        let key = keys::delegation(&owner, &op);
        ctx.set(x_staking::STORE_KEY, key.clone(), d.encode())
            .unwrap();
        let list = StakingQuery::AllDelegations {
            delegator: account.clone(),
        };
        let data = answer(ctx, list.clone()).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&data).unwrap();
        let first = &value["delegations"][0];
        assert_eq!(first["delegator"], account);
        assert_eq!(first["validator"], operator);
        assert_eq!(first["amount"]["amount"], "1000");
        let single = StakingQuery::Delegation {
            delegator: account.clone(),
            validator: operator.clone(),
        };
        for incoming in [false, true] {
            ctx.branch();
            if incoming {
                ctx.set(
                    x_staking::STORE_KEY,
                    keys::red_by_val_dst(&owner, &[7; 20], &op),
                    Vec::new(),
                )
                .unwrap();
            }
            let data = answer(ctx, single.clone()).unwrap();
            ctx.multistore().discard_branch();
            let one: serde_json::Value = serde_json::from_slice(&data).unwrap();
            let record = &one["delegation"];
            assert_eq!(record["delegator"], account);
            assert_eq!(record["validator"], operator);
            assert_eq!(record["amount"], first["amount"]);
            assert_eq!(
                record["can_redelegate"]["amount"],
                if incoming { "0" } else { "1000" }
            );
            assert_eq!(record["accumulated_rewards"], serde_json::json!([]));
        }
        d.delegator_address = "invalid".into();
        ctx.set(x_staking::STORE_KEY, key, d.encode()).unwrap();
        assert!(answer(ctx, list).is_err());
        assert!(answer(ctx, single).is_err());
        let absent = StakingQuery::Delegation {
            delegator: x_auth::bech32(&[9; 20]).unwrap(),
            validator: operator,
        };
        assert_eq!(answer(ctx, absent).unwrap(), b"{}");
    }
}
