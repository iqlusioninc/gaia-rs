//! cosmos-sdk `x/mint`.

use math::{Int, LegacyDec};
use prost::Message;
use sdk::coins::{Coin, Coins, math_err};
use sdk::error::sdk as errors;
use sdk::event::event;
use sdk::{Context, Result};

const STORE: &str = "mint";
const MINTER_KEY: &[u8] = &[0];
const PARAMS_KEY: &[u8] = &[1];

// Decimals are strings in the protobuf schema, with the scaled integer's
// digits as text.

#[derive(Clone, PartialEq, Message)]
struct Minter {
    #[prost(bytes = "vec", tag = "1")]
    inflation: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    annual_provisions: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
struct Params {
    #[prost(string, tag = "1")]
    mint_denom: String,
    #[prost(bytes = "vec", tag = "2")]
    inflation_rate_change: Vec<u8>,
    #[prost(bytes = "vec", tag = "3")]
    inflation_max: Vec<u8>,
    #[prost(bytes = "vec", tag = "4")]
    inflation_min: Vec<u8>,
    #[prost(bytes = "vec", tag = "5")]
    goal_bonded: Vec<u8>,
    #[prost(uint64, tag = "6")]
    blocks_per_year: u64,
}

/// Loads a message that must exist.
pub(crate) fn load<M: Message + Default>(
    ctx: &mut Context<'_>,
    store: &str,
    key: &[u8],
) -> Result<M> {
    let bytes = ctx
        .get(store, key)?
        .ok_or_else(|| errors::logic(format!("{store}: nothing at key {key:?}")))?;
    M::decode(bytes.as_slice()).map_err(|e| errors::logic(format!("{store}: {e}")))
}

pub(crate) fn dec(bytes: &[u8]) -> Result<LegacyDec> {
    LegacyDec::unmarshal(bytes).map_err(math_err)
}

/// `Minter.NextInflationRate`.
fn next_inflation_rate(
    inflation: &LegacyDec,
    params: &Params,
    bonded_ratio: &LegacyDec,
) -> math::Result<LegacyDec> {
    let change_per_year = LegacyDec::one()
        .checked_sub(&bonded_ratio.checked_quo(&LegacyDec::unmarshal(&params.goal_bonded)?)?)?
        .checked_mul(&LegacyDec::unmarshal(&params.inflation_rate_change)?)?;
    let blocks = Int::from_u64(params.blocks_per_year).to_legacy_dec();
    let next = inflation.checked_add(&change_per_year.checked_quo(&blocks)?)?;
    let next = LegacyDec::min_dec(&next, &LegacyDec::unmarshal(&params.inflation_max)?);
    Ok(LegacyDec::max_dec(
        &next,
        &LegacyDec::unmarshal(&params.inflation_min)?,
    ))
}

/// `DefaultMintFn`: mints the block's inflation into the fee collector.
pub(crate) fn begin_block(ctx: &mut Context<'_>) -> Result<()> {
    let minter: Minter = load(ctx, STORE, MINTER_KEY)?;
    let params: Params = load(ctx, STORE, PARAMS_KEY)?;
    let bond_denom = x_staking::store::bond_denom(ctx)?;
    let supply = x_bank::get_supply(ctx, &bond_denom)?.amount;
    let bonded_ratio = if supply.is_positive() {
        let bonded = x_staking::validator::total_bonded_tokens(ctx)?;
        let bonded = bonded.to_legacy_dec();
        bonded.checked_quo_int(&supply).map_err(math_err)?
    } else {
        LegacyDec::zero()
    };

    let inflation =
        next_inflation_rate(&dec(&minter.inflation)?, &params, &bonded_ratio).map_err(math_err)?;
    let provisions = inflation.checked_mul_int(&supply).map_err(math_err)?;
    let minter = Minter {
        inflation: inflation.marshal(),
        annual_provisions: provisions.marshal(),
    };
    ctx.set(STORE, MINTER_KEY.to_vec(), minter.encode_to_vec())?;

    let amount = provisions
        .checked_quo_int(&Int::from_u64(params.blocks_per_year))
        .map_err(math_err)?
        .truncate_int();
    let coin = Coin::with_amount(params.mint_denom, amount);
    let minted = Coins::sanitized(vec![coin.clone()])?;
    if !minted.is_empty() {
        x_bank::mint_coins(ctx, STORE, &minted)?;
    }
    x_bank::send_from_module_to_module(ctx, STORE, x_auth::FEE_COLLECTOR, &minted)?;
    ctx.events.emit(event(
        "mint",
        [
            ("bonded_ratio", bonded_ratio.to_string()),
            ("inflation", inflation.to_string()),
            ("annual_provisions", provisions.to_string()),
            ("amount", coin.amount.to_string()),
        ],
    ));
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use super::*;

    fn d(s: &str) -> LegacyDec {
        LegacyDec::from_str_go(s).unwrap()
    }

    #[test]
    fn inflation_moves_toward_the_goal_within_its_bounds() {
        let params = Params {
            inflation_rate_change: d("1").marshal(),
            inflation_max: d("0.2").marshal(),
            inflation_min: d("0.07").marshal(),
            goal_bonded: d("0.5").marshal(),
            blocks_per_year: 100,
            ..Params::default()
        };
        let next = |now, bonded| {
            next_inflation_rate(&d(now), &params, &d(bonded))
                .unwrap()
                .to_string()
        };
        assert_eq!(next("0.1", "0.5"), "0.100000000000000000");
        assert_eq!(next("0.1", "0.25"), "0.105000000000000000");
        assert_eq!(next("0.1", "0.75"), "0.095000000000000000");
        assert_eq!(next("0.2", "0.1"), "0.200000000000000000");
        assert_eq!(next("0.07", "0.9"), "0.070000000000000000");
    }
}
