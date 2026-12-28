//! skip-mev `x/feemarket`: a gas price that follows block utilization.

pub(crate) mod queries;

use math::{Int, LegacyDec};
use prost::{Message, Name};
use sdk::coins::{Coin, Coins, is_valid_denom, math_err};
use sdk::error::sdk as errors;
use sdk::event::event;
use sdk::tx::Tx;
use sdk::{Context, ExecMode, Result, SdkError};
use x_ante::{Fail, txview};

use crate::mint::load;
use crate::unsupported;

const STORE: &str = "feemarket";
const PARAMS_KEY: &[u8] = &[1];
const STATE_KEY: &[u8] = &[2];
const ENABLED_HEIGHT_KEY: &[u8] = &[3];
/// The largest window whose memory, 32 GiB, a node should have. Go crashes
/// without it.
const MAX_WINDOW: u64 = 1 << 32;
/// The largest value that the SDK's stores take.
const MAX_VALUE: usize = (1 << 31) - 1;
/// The largest window that Go tries to have memory for. It panics above that.
const MAX_ALLOCATED: u64 = (1 << 48) / 8;
/// The module account that holds a transaction's fee while it runs.
const FEE_COLLECTOR: &str = "feemarket-fee-collector";

#[derive(Clone, PartialEq, Message)]
pub(crate) struct Params {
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
    #[prost(uint64, tag = "9")]
    window: u64,
    #[prost(string, tag = "10")]
    fee_denom: String,
    #[prost(bool, tag = "11")]
    enabled: bool,
    #[prost(bool, tag = "12")]
    distribute_fees: bool,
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

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgParams {
    #[prost(message, optional, tag = "1")]
    params: Option<Params>,
    #[prost(string, tag = "2")]
    pub(crate) authority: String,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgParamsResponse {}

macro_rules! names {
    ($($name:ident)*) => {
        $(impl Name for $name {
            const PACKAGE: &'static str = "feemarket.feemarket.v1";
            const NAME: &'static str = stringify!($name);

            fn type_url() -> String {
                format!("/{}", Self::full_name())
            }
        })*
    };
}

names!(MsgParams MsgParamsResponse);

/// The message server's `Params`, which does not validate them.
pub(crate) fn update_params(ctx: &mut Context<'_>, msg: &MsgParams) -> Result<MsgParamsResponse> {
    if msg.authority != x_staking::msgs::gov_authority()? {
        return Err(sdk::error::internal("invalid authority to execute message"));
    }
    let mut new = msg.params.clone().unwrap_or_default();
    for number in [
        &mut new.alpha,
        &mut new.beta,
        &mut new.gamma,
        &mut new.delta,
        &mut new.min_base_gas_price,
        &mut new.min_learning_rate,
        &mut new.max_learning_rate,
    ] {
        // Go writes a number that is not there as zero.
        *number = if number.is_empty() {
            LegacyDec::zero().marshal()
        } else {
            dec(number).map_err(math_err)?.marshal()
        };
    }
    if new.window > MAX_ALLOCATED {
        let log = "runtime error: makeslice: len out of range";
        return Err(sdk::error::go_panic(log));
    }
    if new.window > MAX_WINDOW {
        return Err(unsupported("a window that needs over 32 GiB of memory"));
    }
    let window = usize::try_from(new.window).map_err(|e| sdk::error::go_panic(e.to_string()))?;
    // Go writes at least a byte for each block.
    if window > MAX_VALUE {
        return Err(too_large());
    }
    let old: Params = load(ctx, STORE, PARAMS_KEY)?;
    if !old.enabled && new.enabled {
        let height = ctx.height().to_string().into_bytes();
        ctx.set(STORE, ENABLED_HEIGHT_KEY.to_vec(), height)?;
    }
    ctx.set(STORE, PARAMS_KEY.to_vec(), new.encode_to_vec())?;
    let state = State {
        base_gas_price: new.min_base_gas_price,
        learning_rate: new.min_learning_rate,
        window: vec![0; window],
        index: 0,
    };
    save(ctx, &state)?;
    Ok(MsgParamsResponse {})
}

fn save(ctx: &mut Context<'_>, state: &State) -> Result<()> {
    if state.encoded_len() > MAX_VALUE {
        return Err(too_large());
    }
    ctx.set(STORE, STATE_KEY.to_vec(), state.encode_to_vec())
}

fn too_large() -> SdkError {
    sdk::error::go_panic("value is too large")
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
/// the window. `None` if Go divides by zero when it logs the utilization, from
/// which it does not recover.
fn next(mut state: State, params: &Params) -> Option<State> {
    if state.window.is_empty() || params.max_block_utilization == 0 {
        return None;
    }
    let index = usize::try_from(state.index).ok();
    let current = index.and_then(|index| state.window.get(index).copied());
    // Go recovers from any arithmetic panic by using the minimum.
    state.learning_rate = learning_rate(&state, params)
        .map_or_else(|_| params.min_learning_rate.clone(), |rate| rate.marshal());
    state.base_gas_price = current
        .and_then(|current| base_gas_price(&state, params, current).ok())
        .map_or_else(|| params.min_base_gas_price.clone(), |p| p.marshal());
    state.index = state.index.wrapping_add(1) % state.window.len() as u64;
    let index = usize::try_from(state.index).ok()?;
    *state.window.get_mut(index)? = 0;
    Some(state)
}

/// What Go panics with if a calculation has too large a result.
fn overflow(error: math::MathError) -> SdkError {
    sdk::error::go_panic(error.panic_message())
}

/// The checks of `NewCoin` and `NewDecCoinFromDec`, which panic.
fn check_coin(denom: &str, is_negative: bool) -> Result<()> {
    if !is_valid_denom(denom) {
        return Err(sdk::error::go_panic(format!("invalid denom: {denom}")));
    }
    if is_negative {
        return Err(sdk::error::go_panic("negative coin amount"));
    }
    Ok(())
}

/// `GetMinGasPrice`, for the fee market's own denom.
fn min_gas_price(ctx: &mut Context<'_>) -> Result<LegacyDec> {
    let state: State = load(ctx, STORE, STATE_KEY)?;
    let params: Params = load(ctx, STORE, PARAMS_KEY)?;
    let price = dec(&state.base_gas_price).map_err(math_err)?;
    check_coin(&params.fee_denom, price.is_negative())?;
    Ok(price)
}

/// `GetTxPriority`. Only the mempool uses the priority, but it can panic.
fn check_priority(fee: &Coin, gas_limit: u64, price: &LegacyDec) -> Result<()> {
    // Only when simulating.
    if gas_limit == 0 {
        return Ok(());
    }
    if price.is_zero() {
        return match fee.amount.to_i64() {
            Some(_) => Ok(()),
            None => Err(sdk::error::go_panic("Int64() out of bound")),
        };
    }
    fee.amount
        .to_legacy_dec()
        .checked_quo_int(&Int::from_u64(gas_limit))
        .and_then(|paid| paid.checked_quo(price))
        .and_then(|ratio| ratio.checked_mul_int64(1_000_000))
        .map(|_| ())
        .map_err(overflow)
}

/// `CheckTxFee`: the fee must pay for the gas limit. Returns the fee for the
/// gas consumed so far.
fn consumed_fee(
    ctx: &Context<'_>,
    price: &LegacyDec,
    fee: &Coin,
    gas_limit: u64,
) -> Result<Option<Int>> {
    if price.is_zero() {
        return Ok(None);
    }
    let cost = |gas| {
        from_u64(gas)
            .checked_mul(price)
            .and_then(|cost| cost.ceil())
            .and_then(|cost| cost.round_int())
            .map_err(overflow)
    };
    let (required, consumed) = (cost(gas_limit)?, cost(ctx.gas.consumed())?);
    if fee.amount < required {
        return Err(errors::insufficient_fee(format!(
            "got: {fee} required: {required}{}, minGasPrice: {price}{}, gas: {}",
            fee.denom,
            fee.denom,
            ctx.gas.consumed()
        )));
    }
    Ok(Some(consumed))
}

/// The one coin that a transaction must pay with, and its gas limit. In a
/// simulation, it is zero of the coin.
fn fee(ctx: &mut Context<'_>, tx: &Tx, params: &Params) -> Result<(Coin, u64)> {
    let fee = tx.auth_info.fee.clone().unwrap_or_default();
    let simulate = ctx.mode == ExecMode::Simulate;
    if fee.gas_limit == 0 && !simulate {
        return Err(SdkError::new("sdk", 41, "must provide positive gas"));
    }
    if fee.amount.len() == 1 || (simulate && fee.amount.is_empty()) {
        check_coin(&params.fee_denom, false)?;
    }
    if simulate && fee.amount.len() <= 1 {
        let nothing = Coin::with_amount(params.fee_denom.clone(), Int::zero());
        return Ok((nothing, fee.gas_limit));
    }
    match fee.amount.as_slice() {
        [] => Err(SdkError::new(
            "feemarket",
            1,
            "got length 0: no fee coin provided. Must provide one.",
        )),
        [coin] if coin.denom == params.fee_denom => Ok((Coin::from_proto(coin)?, fee.gas_limit)),
        // `DefaultFeemarketDenomResolver`, which only knows the fee market's.
        [coin] => {
            min_gas_price(ctx)?;
            Err(sdk::error::internal(format!(
                "unable to get min gas price for denom {}: error resolving denom",
                coin.denom
            )))
        }
        coins => Err(SdkError::new(
            "feemarket",
            2,
            format!(
                "got length {}: too many fee coins provided.  Only one fee coin may be provided",
                coins.len()
            ),
        )),
    }
}

fn coins(coin: &Coin) -> Coins {
    Coins(if coin.is_zero() {
        vec![]
    } else {
        vec![coin.clone()]
    })
}

fn view(fail: Fail) -> SdkError {
    match fail {
        Fail::Err(e) | Fail::ZeroCtx(e) => e,
        Fail::Panic(log) => sdk::error::go_panic(log),
    }
}

/// The account that pays the fee, which a grant may have to allow.
fn payer(ctx: &mut Context<'_>, tx: &Tx, fee: &Coins) -> Result<Vec<u8>> {
    // The raw bytes of the addresses, as in Go.
    let name = |address: &[u8]| gostr::from_go_bytes(address).into_owned();
    let mut payer = txview::fee_payer(tx).map_err(view)?;
    if let Some(granter) = txview::fee_granter(tx).map_err(view)? {
        if granter != payer {
            x_feegrant::use_granted_fees(ctx, &granter, &payer, fee, tx.msgs()).map_err(|e| {
                let (granter, payer) = (name(&granter), name(&payer));
                e.wrap(format!("{granter} does not allow to pay fees for {payer}"))
            })?;
        }
        payer = granter;
    }
    if x_auth::get_account(ctx, &payer)?.is_none() {
        return Err(errors::unknown_address(format!(
            "fee payer address: {} does not exist",
            name(&payer)
        )));
    }
    Ok(payer)
}

/// `FeeMarketCheckDecorator`: checks the fee and moves it to the module.
/// Without the fee market, the whole fee is paid here.
pub(crate) fn escrow_fee(ctx: &mut Context<'_>, tx: &Tx) -> Result<()> {
    let params: Params = load(ctx, STORE, PARAMS_KEY)?;
    if !params.enabled {
        return deduct_fee(ctx, tx);
    }
    load::<Params>(ctx, STORE, PARAMS_KEY)?;
    let (fee, gas_limit) = fee(ctx, tx, &params)?;
    let price = min_gas_price(ctx)?;
    if ctx.mode != ExecMode::Simulate {
        consumed_fee(ctx, &price, &fee, gas_limit).map_err(|e| e.wrap("error checking fee"))?;
    }

    payer(ctx, tx, &coins(&fee))
        .and_then(|payer| {
            x_bank::send_from_account_to_module(ctx, &payer, FEE_COLLECTOR, &coins(&fee))
        })
        .map_err(|e| e.wrap("error escrowing funds"))?;
    let price = min_gas_price(ctx)?;
    check_priority(&fee, gas_limit, &price)
}

/// `DeductFeeDecorator` with Gaia's `minTxFeesChecker`.
fn deduct_fee(ctx: &mut Context<'_>, tx: &Tx) -> Result<()> {
    let fee = tx.auth_info.fee.clone().unwrap_or_default();
    let given = (fee.amount.iter())
        .map(Coin::from_proto)
        .collect::<Result<Vec<_>>>()?;
    if ctx.mode != ExecMode::Simulate {
        check_fee(ctx, &given, fee.gas_limit)?;
    }

    let paid = Coins(given);
    let payer = payer(ctx, tx, &paid)?;
    if paid.iter().any(|coin| !coin.is_zero()) {
        if !paid.is_valid() {
            return Err(errors::insufficient_fee(format!(
                "invalid fee amount: {paid}"
            )));
        }
        x_bank::send_from_account_to_module(ctx, &payer, "fee_collector", &paid).map_err(|e| {
            if e.is_panic() || (e.codespace == "sdk" && e.code == 11) {
                return e;
            }
            errors::insufficient_funds(e.log)
        })?;
    }
    ctx.events.emit(event(
        "tx",
        [
            ("fee", paid.to_string()),
            ("fee_payer", x_auth::bech32(&payer)?),
        ],
    ));
    Ok(())
}

/// Whether `given` is enough for the gas limit.
fn check_fee(ctx: &mut Context<'_>, given: &[Coin], gas_limit: u64) -> Result<()> {
    if gas_limit == 0 {
        return Err(SdkError::new("sdk", 41, "must provide positive gas"));
    }
    let params: Params = load(ctx, STORE, PARAMS_KEY)?;
    let required = dec(&params.min_base_gas_price)
        .map_err(math_err)?
        .checked_mul_int(&Int::from_u64(gas_limit))
        .and_then(|cost| cost.ceil())
        .and_then(|cost| cost.round_int())
        .map_err(overflow)?;
    check_coin(&params.fee_denom, required.is_negative())?;
    let required = coins(&Coin::with_amount(params.fee_denom, required));
    let [paid] = given else {
        return Err(sdk::error::internal(format!(
            "expected exactly one fee coin; got {}, required: {required}",
            Coins(given.to_vec())
        )));
    };
    // `IsAnyGTE`, for which nothing is enough if nothing is required.
    let least = required.amount_of(&paid.denom);
    if least.is_zero() || paid.amount < least {
        return Err(sdk::error::internal(format!(
            "not enough fees provided; got {paid}, required: {required}"
        )));
    }
    Ok(())
}

/// `FeeMarketDeductDecorator`: pays for the gas that was used, and gives the
/// rest of the fee to the proposer.
pub(crate) fn pay_fee(ctx: &mut Context<'_>, tx: &Tx) -> Result<()> {
    let params: Params = load(ctx, STORE, PARAMS_KEY)?;
    if !params.enabled {
        return Ok(());
    }
    let enabled_height = ctx.get(STORE, ENABLED_HEIGHT_KEY)?;
    let enabled_height = enabled_height
        .and_then(|height| String::from_utf8(height).ok()?.parse().ok())
        .unwrap_or(-1);
    if ctx.height() <= enabled_height {
        return Ok(());
    }
    let mut state: State = load(ctx, STORE, STATE_KEY)?;
    let gas = ctx.gas.consumed();
    let (fee, gas_limit) = fee(ctx, tx, &params)?;
    let price = min_gas_price(ctx)?;
    let simulate = ctx.mode == ExecMode::Simulate;
    let consumed = if simulate {
        Some(Int::zero())
    } else {
        consumed_fee(ctx, &price, &fee, gas_limit)?
    };
    // With a price of zero, the whole fee is paid and there is no tip.
    let (paid, tip) = match consumed {
        Some(paid) => {
            let tip = fee.amount.checked_sub(&paid).map_err(overflow)?;
            if tip.is_negative() {
                return Err(sdk::error::go_panic("negative coin amount"));
            }
            let tip = Coin::with_amount(fee.denom.clone(), tip);
            (Coin::with_amount(fee.denom, paid), Some(tip))
        }
        None => (fee, None),
    };

    let params: Params = load(ctx, STORE, PARAMS_KEY)?;
    let collector = x_auth::module_address(FEE_COLLECTOR);
    if params.distribute_fees {
        let to = x_bank::module_account_addr(ctx, "fee_collector")?;
        x_bank::send_coins(ctx, &collector, &to, &coins(&paid))?;
    }
    let mut events = vec![event("fee_pay", [("fee", paid.to_string())])];
    if let Some(tip) = tip {
        let proposer = ctx.header.proposer_address.clone();
        if x_bank::is_blocked(&proposer) {
            return Err(errors::unauthorized("the proposer may not receive funds"));
        }
        x_bank::send_coins(ctx, &collector, &proposer, &coins(&tip))?;
        events.push(event(
            "tip_pay",
            [
                ("tip", tip.to_string()),
                ("tip_payee", x_auth::bech32(&proposer)?),
            ],
        ));
    }
    ctx.events.emit_all(events);

    let slot = usize::try_from(state.index)
        .ok()
        .and_then(|index| state.window.get_mut(index))
        .ok_or_else(|| sdk::error::go_panic("runtime error: index out of range"))?;
    *slot = slot.wrapping_add(gas);
    if *slot > params.max_block_utilization {
        return Err(sdk::error::internal(format!(
            "block utilization of {slot} cannot exceed max block utilization of {}",
            params.max_block_utilization
        ))
        .wrap("unable to update fee market state"));
    }
    save(ctx, &state)?;
    if simulate {
        // In place of what sending the fee would cost.
        ctx.gas
            .consume(12_490, "simulation send gas consumption")
            .map_err(|_| errors::out_of_gas("simulation send gas consumption"))?;
    }
    Ok(())
}

/// `UpdateFeeMarket`.
pub(crate) fn end_block(ctx: &mut Context<'_>) -> Result<()> {
    let params: Params = load(ctx, STORE, PARAMS_KEY)?;
    if !params.enabled {
        return Ok(());
    }
    let state = next(load(ctx, STORE, STATE_KEY)?, &params)
        .ok_or_else(|| sdk::error::go_panic("division by zero"))?;
    save(ctx, &state)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use sdk::store::{Kind, MultiStore};
    use sdk::{ExecMode, Header};
    use sha2::{Digest, Sha256};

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
            window: 2,
            fee_denom: "uatom".into(),
            distribute_fees: false,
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
        let crowded = |max_block_utilization| Params {
            max_block_utilization,
            min_learning_rate: d("0.3"),
            ..params()
        };
        // The target is zero.
        let next = |params| super::next(state(&[0]), &params);
        let state = next(crowded(1)).unwrap();
        assert_eq!(state.base_gas_price, params().min_base_gas_price);
        // Go halts.
        assert_eq!(next(crowded(0)), None);
    }

    #[test]
    fn updates_as_gaia_does() {
        let fixtures = include_str!("../testdata/market_blocks.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }

    /// Runs a proposal's message with this window. The hashes of the state then
    /// and after the block, or a panic, are from Gaia v29.2.1.
    fn state_with(window: u64, check: impl FnOnce(&mut Context<'_>, Result<()>)) {
        crate::configure_shared_crates().unwrap();
        let mut stores = MultiStore::new();
        stores.mount(STORE, Kind::Iavl).unwrap();
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        ctx.set(STORE, PARAMS_KEY.to_vec(), params().encode_to_vec())
            .unwrap();
        let one = || d("1");
        let new = Params {
            alpha: one(),
            beta: one(),
            gamma: d("0.25"),
            delta: one(),
            min_base_gas_price: one(),
            min_learning_rate: one(),
            max_learning_rate: one(),
            max_block_utilization: 30_000_000,
            window,
            fee_denom: "stake".into(),
            enabled: true,
            distribute_fees: false,
        };
        let msg = MsgParams {
            params: Some(new),
            authority: x_staking::msgs::gov_authority().unwrap(),
        };
        let result = update_params(ctx, &msg).map(|_| ());
        check(ctx, result);
    }

    #[test]
    fn takes_long_windows() {
        let hash = |ctx: &mut Context<'_>| {
            let state = ctx.get(STORE, STATE_KEY).unwrap().unwrap();
            hex::encode(Sha256::digest(state))
        };
        state_with(3_000_000, |ctx, result| {
            result.unwrap();
            let expected = "53c026e0ec0afea6a65048bb9dde32897462b27073bfd7f9275286c5f39f310f";
            assert_eq!(hash(ctx), expected);
            end_block(ctx).unwrap();
            let expected = "f5476616878da731428900e5002588de0d94b29e830c06f34b60061f4468c120";
            assert_eq!(hash(ctx), expected);
        });
    }

    #[test]
    fn refuses_windows_that_do_not_fit() {
        for window in [1 << 31, MAX_WINDOW, MAX_ALLOCATED + 1] {
            state_with(window, |_, result| assert!(result.unwrap_err().is_panic()));
            assert_eq!(crate::UNSUPPORTED.take(), None);
        }
        // This depends on the memory of the node.
        state_with(MAX_WINDOW + 1, |_, result| assert!(result.is_err()));
        assert!(crate::UNSUPPORTED.take().is_some());
    }
}
