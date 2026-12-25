//! skip-mev `x/feemarket`: a gas price that follows block utilization.

use math::{Int, LegacyDec};
use prost::Message;
use sdk::error::sdk as errors;
use sdk::{Context, Result};

use crate::mint::load;

const STORE: &str = "feemarket";
const PARAMS_KEY: &[u8] = &[1];
const STATE_KEY: &[u8] = &[2];

#[derive(Clone, PartialEq, Message)]
struct Params {
    #[prost(bytes = "vec", tag = "1")]
    alpha: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    beta: Vec<u8>,
    #[prost(bytes = "vec", tag = "3")]
    gamma: Vec<u8>,
    #[prost(bytes = "vec", tag = "4")]
    delta: Vec<u8>,
    #[prost(bytes = "vec", tag = "5")]
    min_base_gas_price: Vec<u8>,
    #[prost(bytes = "vec", tag = "6")]
    min_learning_rate: Vec<u8>,
    #[prost(bytes = "vec", tag = "7")]
    max_learning_rate: Vec<u8>,
    #[prost(uint64, tag = "8")]
    max_block_utilization: u64,
    #[prost(bool, tag = "11")]
    enabled: bool,
}

#[derive(Clone, PartialEq, Message)]
struct State {
    #[prost(bytes = "vec", tag = "1")]
    base_gas_price: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    learning_rate: Vec<u8>,
    #[prost(uint64, repeated, tag = "3")]
    window: Vec<u64>,
    #[prost(uint64, tag = "4")]
    index: u64,
}

fn dec(bytes: &[u8]) -> math::Result<LegacyDec> {
    LegacyDec::unmarshal(bytes)
}

fn from_u64(n: u64) -> LegacyDec {
    Int::from_u64(n).to_legacy_dec()
}

/// `State.UpdateLearningRate`, without its fallback.
fn learning_rate(state: &State, params: &Params) -> math::Result<LegacyDec> {
    let total = state
        .window
        .iter()
        .fold(0u64, |sum, n| sum.wrapping_add(*n));
    let capacity =
        from_u64(params.max_block_utilization).checked_mul(&from_u64(state.window.len() as u64))?;
    let average = from_u64(total).checked_quo(&capacity)?;
    let (rate, gamma) = (dec(&state.learning_rate)?, dec(&params.gamma)?);
    if average <= gamma || average >= LegacyDec::one().checked_sub(&gamma)? {
        let rate = dec(&params.alpha)?.checked_add(&rate)?;
        Ok(LegacyDec::min_dec(&rate, &dec(&params.max_learning_rate)?))
    } else {
        let rate = rate.checked_mul(&dec(&params.beta)?)?;
        Ok(LegacyDec::max_dec(&rate, &dec(&params.min_learning_rate)?))
    }
}

/// `State.UpdateBaseGasPrice`, without its fallback. `current` is the
/// utilization of this block.
fn base_gas_price(state: &State, params: &Params, current: u64) -> math::Result<LegacyDec> {
    let target = params.max_block_utilization / 2;
    let utilization = from_u64(current)
        .checked_sub(&from_u64(target))?
        .checked_quo(&from_u64(target))?;
    let adjustment =
        LegacyDec::one().checked_add(&dec(&state.learning_rate)?.checked_mul(&utilization)?)?;
    let mut net = Int::zero();
    for n in &state.window {
        net = net.checked_add(&Int::from_u64(*n).checked_sub(&Int::from_u64(target))?)?;
    }
    let net = net.to_legacy_dec().checked_mul(&dec(&params.delta)?)?;
    let price = dec(&state.base_gas_price)?
        .checked_mul(&adjustment)?
        .checked_add(&net)?;
    Ok(LegacyDec::max_dec(
        &price,
        &dec(&params.min_base_gas_price)?,
    ))
}

/// Updates the learning rate, then the price, then moves to the next slot of
/// the window. `None` if the window is empty or the index is outside it.
fn next(mut state: State, params: &Params) -> Option<State> {
    let index = usize::try_from(state.index).ok()?;
    let current = *state.window.get(index)?;
    // Go recovers from any arithmetic panic by using the minimum.
    state.learning_rate = learning_rate(&state, params)
        .map_or_else(|_| params.min_learning_rate.clone(), |rate| rate.marshal());
    state.base_gas_price = base_gas_price(&state, params, current)
        .map_or_else(|_| params.min_base_gas_price.clone(), |p| p.marshal());
    let index = (index + 1) % state.window.len();
    state.index = index as u64;
    *state.window.get_mut(index)? = 0;
    Some(state)
}

/// `UpdateFeeMarket`.
pub(crate) fn end_block(ctx: &mut Context<'_>) -> Result<()> {
    let params: Params = load(ctx, STORE, PARAMS_KEY)?;
    if !params.enabled {
        return Ok(());
    }
    let state = next(load(ctx, STORE, STATE_KEY)?, &params)
        .ok_or_else(|| errors::logic("feemarket: index outside the window"))?;
    ctx.set(STORE, STATE_KEY.to_vec(), state.encode_to_vec())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use super::*;

    fn d(s: &str) -> Vec<u8> {
        LegacyDec::from_str_go(s).unwrap().marshal()
    }

    fn params() -> Params {
        Params {
            alpha: d("0.1"),
            beta: d("0.5"),
            gamma: d("0.25"),
            delta: d("0"),
            min_base_gas_price: d("1"),
            min_learning_rate: d("0.1"),
            max_learning_rate: d("0.4"),
            max_block_utilization: 100,
            enabled: true,
        }
    }

    fn state(window: &[u64]) -> State {
        State {
            base_gas_price: d("10"),
            learning_rate: d("0.2"),
            window: window.to_vec(),
            index: 0,
        }
    }

    #[test]
    fn follows_utilization() {
        // Window, then the next learning rate and price.
        let cases: [(&[u64], &str, &str); 4] = [
            // Empty: rate 0.2 + 0.1, price 10 * (1 - 0.3).
            (&[0, 0], "0.3", "7"),
            // Full: price 10 * (1 + 0.3).
            (&[100, 100], "0.3", "13"),
            // At the target: rate 0.2 * 0.5, price unchanged.
            (&[50, 50], "0.1", "10"),
            // This block is empty, the window is not: price 10 * (1 - 0.1).
            (&[0, 100], "0.1", "9"),
        ];
        for (window, rate, price) in cases {
            let next = next(state(window), &params()).unwrap();
            assert_eq!(next.learning_rate, d(rate), "{window:?}");
            assert_eq!(next.base_gas_price, d(price), "{window:?}");
            assert_eq!((next.index, next.window[1]), (1, 0), "{window:?}");
        }
    }

    #[test]
    fn stays_within_bounds_and_wraps_around() {
        let mut state = state(&[0, 0]);
        for _ in 0..40 {
            state = next(state, &params()).unwrap();
        }
        assert_eq!(state.learning_rate, d("0.4"));
        assert_eq!(state.base_gas_price, d("1"));
        assert_eq!(state.index, 0);
    }

    #[test]
    fn falls_back_to_the_minimum_like_go() {
        // Division by zero.
        let params = Params {
            max_block_utilization: 0,
            ..params()
        };
        let next = next(state(&[0]), &params).unwrap();
        assert_eq!(next.learning_rate, params.min_learning_rate);
        assert_eq!(next.base_gas_price, params.min_base_gas_price);
    }
}
