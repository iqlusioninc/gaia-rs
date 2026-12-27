//! How much stake is liquid, and may be.

use math::{Int, LegacyDec};
use prost::Message;
use sdk::coins::math_err;
use sdk::error::{internal, sdk as errors};
use sdk::{Context, Result};
use x_staking::store as staking;

use super::{LIQUID_VALIDATOR, LiquidValidator, STORE, TOTAL_LIQUID_STAKED, address_key, error};
use crate::mint::dec;

const PARAMS: &[u8] = &[0x51];

#[derive(Clone, PartialEq, Message)]
pub(super) struct Params {
    #[prost(bytes = "vec", tag = "8")]
    pub(super) global_liquid_staking_cap: Vec<u8>,
    #[prost(bytes = "vec", tag = "9")]
    pub(super) validator_liquid_staking_cap: Vec<u8>,
}

/// Checks and stores the parameters.
pub(super) fn set_params(ctx: &mut Context<'_>, params: &Params) -> Result<()> {
    let checked = |cap: &[u8], whose: &str| {
        if cap.is_empty() {
            return Err(crate::params::nil_pointer());
        }
        let cap = dec(cap)?;
        if cap.is_negative() {
            let log = format!("{whose} liquid staking cap cannot be negative: {cap}");
            return Err(internal(log));
        }
        if cap > LegacyDec::one() {
            let log = format!("{whose} liquid staking cap cannot be greater than 100%: {cap}");
            return Err(internal(log));
        }
        Ok(cap.marshal())
    };
    let params = Params {
        global_liquid_staking_cap: checked(&params.global_liquid_staking_cap, "global")?,
        validator_liquid_staking_cap: checked(&params.validator_liquid_staking_cap, "validator")?,
    };
    ctx.set(STORE, PARAMS.to_vec(), params.encode_to_vec())
}

pub(super) fn params(ctx: &mut Context<'_>) -> Result<Params> {
    match ctx.get(STORE, PARAMS)? {
        Some(bytes) => {
            Params::decode(bytes.as_slice()).map_err(|e| errors::logic(format!("liquid: {e}")))
        }
        None => Ok(Params {
            global_liquid_staking_cap: LegacyDec::one().marshal(),
            validator_liquid_staking_cap: LegacyDec::one().marshal(),
        }),
    }
}

/// `GetTotalLiquidStakedTokens`.
pub(super) fn total(ctx: &mut Context<'_>) -> Result<Int> {
    match ctx.get(STORE, TOTAL_LIQUID_STAKED)? {
        Some(bytes) => Int::unmarshal(&bytes).map_err(math_err),
        None => Ok(Int::zero()),
    }
}

pub(super) fn set_total(ctx: &mut Context<'_>, total: &Int) -> Result<()> {
    ctx.set(STORE, TOTAL_LIQUID_STAKED.to_vec(), total.marshal())
}

/// `SafelyIncreaseTotalLiquidStakedTokens`, for tokens that are staked already.
pub(super) fn increase_total(ctx: &mut Context<'_>, tokens: &Int) -> Result<()> {
    let cap = dec(&params(ctx)?.global_liquid_staking_cap)?;
    let liquid = total(ctx)?.checked_add(tokens).map_err(math_err)?;
    let staked = x_staking::validator::total_bonded_tokens(ctx)?;
    let share = liquid
        .to_legacy_dec()
        .checked_quo(&staked.to_legacy_dec())
        .map_err(math_err)?;
    if share > cap {
        return Err(error::global_cap());
    }
    let total = total(ctx)?.checked_add(tokens).map_err(math_err)?;
    set_total(ctx, &total)
}

/// `DecreaseTotalLiquidStakedTokens`.
pub(super) fn decrease_total(ctx: &mut Context<'_>, tokens: &Int) -> Result<()> {
    let total = total(ctx)?;
    if *tokens > total {
        return Err(error::total_underflow());
    }
    set_total(ctx, &total.checked_sub(tokens).map_err(math_err)?)
}

pub(super) fn validator(ctx: &mut Context<'_>, operator: &[u8]) -> Result<LiquidValidator> {
    let bytes = ctx
        .get(STORE, &address_key(LIQUID_VALIDATOR, operator))?
        .ok_or_else(error::no_validator)?;
    LiquidValidator::decode(bytes.as_slice()).map_err(|e| errors::logic(format!("liquid: {e}")))
}

fn set_shares(
    ctx: &mut Context<'_>,
    operator: &[u8],
    mut validator: LiquidValidator,
    shares: &LegacyDec,
) -> Result<()> {
    validator.liquid_shares = shares.marshal();
    let key = address_key(LIQUID_VALIDATOR, operator);
    ctx.set(STORE, key, validator.encode_to_vec())
}

/// `SafelyIncreaseValidatorLiquidShares`, for shares that the validator has
/// already.
pub(super) fn increase_validator(
    ctx: &mut Context<'_>,
    operator: &[u8],
    shares: &LegacyDec,
) -> Result<()> {
    let validator = validator(ctx, operator)?;
    let liquid = dec(&validator.liquid_shares)?
        .checked_add(shares)
        .map_err(math_err)?;
    let all = staking::validator(ctx, operator)?.delegator_shares;
    let share = liquid.checked_quo(&all).map_err(math_err)?;
    if share > dec(&params(ctx)?.validator_liquid_staking_cap)? {
        return Err(error::validator_cap());
    }
    set_shares(ctx, operator, validator, &liquid)
}

/// `DecreaseValidatorLiquidShares`.
pub(super) fn decrease_validator(
    ctx: &mut Context<'_>,
    operator: &[u8],
    shares: &LegacyDec,
) -> Result<()> {
    let validator = validator(ctx, operator)?;
    let liquid = dec(&validator.liquid_shares)?;
    if *shares > liquid {
        return Err(error::validator_underflow());
    }
    let liquid = liquid.checked_sub(shares).map_err(math_err)?;
    set_shares(ctx, operator, validator, &liquid)
}
