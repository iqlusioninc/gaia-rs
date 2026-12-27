//! cosmos-sdk `x/mint`.

pub(crate) mod queries;

pub(crate) use celestia_proto::cosmos::mint::v1beta1::MsgUpdateParams;
use celestia_proto::cosmos::mint::v1beta1::MsgUpdateParamsResponse;
use math::{Int, LegacyDec};
use prost::Message;
use sdk::coins::{Coin, Coins, is_valid_denom, math_err};
use sdk::error::{internal, sdk as errors};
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

/// `UpdateParams`. A failed proposal keeps the error's text.
pub(crate) fn update_params(
    ctx: &mut Context<'_>,
    msg: &MsgUpdateParams,
) -> Result<MsgUpdateParamsResponse> {
    let governance = x_staking::msgs::gov_authority()?;
    if msg.authority != governance {
        return Err(x_staking::errors::gov_invalid_signer().wrap(format!(
            "invalid authority; expected {governance}, got {}",
            msg.authority
        )));
    }
    let new = msg.params.clone().unwrap_or_default();
    // What Go's decoder checks before any handler.
    let decimal = |text: &str| match text {
        "" => Ok(None),
        text => dec(text.as_bytes()).map(Some),
    };
    let rate_change = decimal(&new.inflation_rate_change)?;
    let max = decimal(&new.inflation_max)?;
    let min = decimal(&new.inflation_min)?;
    let goal = decimal(&new.goal_bonded)?;

    let denom = &new.mint_denom;
    if denom.trim().is_empty() {
        return Err(internal("mint denom cannot be blank"));
    }
    if !is_valid_denom(denom) {
        return Err(internal(format!("invalid denom: {denom}")));
    }
    let rate_change = fraction("inflation rate change", rate_change)?;
    let max = fraction("max inflation", max)?;
    let min = fraction("min inflation", min)?;
    if let Some(goal) = goal.as_ref().filter(|goal| !goal.is_positive()) {
        return Err(internal(format!("goal bonded must be positive: {goal}")));
    }
    let goal = fraction("goal bonded", goal)?;
    let blocks = new.blocks_per_year;
    if blocks == 0 {
        return Err(internal("blocks per year must be positive: 0"));
    }
    if i64::try_from(blocks).is_err() {
        return Err(internal(format!(
            "blocks per year too large: {blocks}, maximum value is: {}",
            i64::MAX
        )));
    }
    if max < min {
        return Err(internal(format!(
            "max inflation ({max}) must be greater than or equal to min inflation ({min})"
        )));
    }

    let params = Params {
        mint_denom: new.mint_denom,
        inflation_rate_change: rate_change.marshal(),
        inflation_max: max.marshal(),
        inflation_min: min.marshal(),
        goal_bonded: goal.marshal(),
        blocks_per_year: blocks,
    };
    ctx.set(STORE, PARAMS_KEY.to_vec(), params.encode_to_vec())?;
    Ok(MsgUpdateParamsResponse {})
}

/// A parameter that must be between 0 and 1.
fn fraction(name: &str, value: Option<LegacyDec>) -> Result<LegacyDec> {
    let Some(value) = value else {
        return Err(internal(format!("{name} cannot be nil: <nil>")));
    };
    if value.is_negative() {
        return Err(internal(format!("{name} cannot be negative: {value}")));
    }
    if value > LegacyDec::one() {
        return Err(internal(format!("{name} too large: {value}")));
    }
    Ok(value)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use super::*;

    fn d(s: &str) -> LegacyDec {
        LegacyDec::from_str_go(s).unwrap()
    }

    #[test]
    fn governance_sets_parameters() {
        use celestia_proto::cosmos::mint::v1beta1::Params as Wire;
        use sdk::store::{Kind, MultiStore};

        crate::configure_shared_crates().unwrap();
        let mut stores = MultiStore::new();
        stores.mount(STORE, Kind::Iavl).unwrap();
        let ctx = &mut Context::new(&mut stores, sdk::Header::default(), sdk::ExecMode::Finalize);
        let text = |s| String::from_utf8(d(s).marshal()).unwrap();
        // Of mainnet's proposal 1063.
        let good = Wire {
            mint_denom: "uatom".into(),
            inflation_rate_change: text("1"),
            inflation_max: text("0.1"),
            inflation_min: text("0.07"),
            goal_bonded: text("0.67"),
            blocks_per_year: 4_360_000,
        };
        let mut set = |change: &dyn Fn(&mut Wire)| {
            let mut params = good.clone();
            change(&mut params);
            let message = MsgUpdateParams {
                authority: x_staking::msgs::gov_authority().unwrap(),
                params: Some(params),
            };
            update_params(ctx, &message).map_err(|e| e.log)
        };
        set(&|_| ()).unwrap();
        type Change = Box<dyn Fn(&mut Wire)>;
        let cases: [(Change, &str); 6] = [
            (
                Box::new(|p| p.mint_denom = " ".into()),
                "mint denom cannot be blank",
            ),
            (
                Box::new(|p| p.inflation_max.clear()),
                "max inflation cannot be nil: <nil>",
            ),
            (
                Box::new(move |p| p.goal_bonded = text("0")),
                "goal bonded must be positive: 0.000000000000000000",
            ),
            (
                Box::new(move |p| p.inflation_rate_change = text("1.5")),
                "inflation rate change too large: 1.500000000000000000",
            ),
            (
                Box::new(move |p| p.inflation_max = text("0.05")),
                "max inflation (0.050000000000000000) must be greater than or equal to min \
                 inflation (0.070000000000000000)",
            ),
            (
                Box::new(|p| p.blocks_per_year = 0),
                "blocks per year must be positive: 0",
            ),
        ];
        for (change, log) in &cases {
            assert_eq!(set(change).unwrap_err(), *log);
        }
        let stored: Params = load(ctx, STORE, PARAMS_KEY).unwrap();
        assert_eq!(dec(&stored.inflation_max).unwrap(), d("0.1"));
        let message = MsgUpdateParams {
            authority: x_auth::bech32(&[1; 20]).unwrap(),
            params: Some(good),
        };
        let error = update_params(ctx, &message).unwrap_err();
        assert_eq!((error.codespace, error.code), ("gov", 13));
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
