//! cosmos-sdk v0.53.9 `x/distribution`: withdrawing rewards.
//!
//! The shared module ports Celestia's fork, which holds back the rewards that
//! a change of a delegation withdraws. The Cosmos SDK pays them at once.

use celestia_proto::cosmos::distribution::v1beta1::{
    MsgWithdrawDelegatorReward, MsgWithdrawDelegatorRewardResponse, MsgWithdrawValidatorCommission,
    MsgWithdrawValidatorCommissionResponse,
};
use math::{Int, LegacyDec};
use sdk::coins::{Coin, Coins};
use sdk::dec_coins::DecCoins;
use sdk::error::sdk as errors;
use sdk::event::event;
use sdk::{Context, Result, SdkError};
use x_distribution::{MODULE_NAME, STORE_KEY, errors as distribution_errors, keeper, store};
use x_staking::StakingHooks;
use x_staking::types::{Delegation, Validator};

use crate::{tx, unsupported};

/// The denom that the SDK reports for no rewards: Gaia registers no base denom.
const NO_REWARDS_DENOM: &str = "stake";

/// `resolveWithdrawDestination`. Only an account that became blocked after it
/// was chosen has the rewards go elsewhere, or not at all.
fn destination(ctx: &mut Context<'_>, owner: &[u8]) -> Result<Vec<u8>> {
    let address = store::get_withdraw_addr(ctx, owner)?;
    if x_bank::is_blocked(&address) || tx::is_disputed(&address) {
        return Err(unsupported("rewards for a module account"));
    }
    Ok(address)
}

/// `sendCoinsToDestination`: the remainder goes to the community pool.
fn pay(ctx: &mut Context<'_>, coins: &DecCoins, to: &[u8]) -> Result<Coins> {
    let (whole, remainder) = coins.truncate_decimal()?;
    if !whole.is_empty() {
        x_bank::send_from_module_to_account(ctx, MODULE_NAME, to, &whole)?;
    }
    if !remainder.is_zero() {
        let pool = store::get_fee_pool(ctx)?.add(&remainder)?;
        store::set_fee_pool(ctx, &pool)?;
    }
    Ok(whole)
}

/// `withdrawDelegationRewards`.
fn withdraw_rewards(
    ctx: &mut Context<'_>,
    validator: &Validator,
    delegation: &Delegation,
    to: &[u8],
) -> Result<Coins> {
    let delegator = x_auth::parse_bech32(&delegation.delegator_address)?;
    let operator = x_staking::addr::val_from_string(&delegation.validator_address)?;
    if !store::has_starting_info(ctx, &operator, &delegator)? {
        return Err(distribution_errors::empty_delegation_dist_info());
    }
    let period = keeper::increment_validator_period(ctx, validator)?;
    let earned = keeper::calculate_delegation_rewards(ctx, validator, delegation, period)?;
    let outstanding = store::get_outstanding(ctx, &operator)?;
    // They can be more by a rounding error.
    let rewards = earned.intersect(&outstanding);
    let mut paid = pay(ctx, &rewards, to)?;
    store::set_outstanding(ctx, &operator, &outstanding.sub(&rewards)?)?;

    let info = store::get_starting_info(ctx, &operator, &delegator)?;
    keeper::decrement_reference_count(ctx, &operator, info.previous_period)?;
    store::delete_starting_info(ctx, &operator, &delegator)?;
    if paid.is_empty() {
        paid = Coins(vec![Coin::with_amount(NO_REWARDS_DENOM, Int::zero())]);
    }
    ctx.events.emit(event(
        "withdraw_rewards",
        [
            ("amount", paid.to_string()),
            ("validator", validator.operator_address.clone()),
            ("delegator", delegation.delegator_address.clone()),
        ],
    ));
    Ok(paid)
}

fn delegation(ctx: &mut Context<'_>, delegator: &[u8], validator: &[u8]) -> Result<Delegation> {
    x_staking::store::get_delegation(ctx, delegator, validator)?
        .ok_or_else(x_staking::errors::no_delegation)
}

fn invalid_address(what: &str, error: &SdkError) -> SdkError {
    errors::invalid_address(format!("invalid {what} address: {}", error.log))
}

pub(crate) fn withdraw_delegator_reward(
    ctx: &mut Context<'_>,
    msg: &MsgWithdrawDelegatorReward,
) -> Result<MsgWithdrawDelegatorRewardResponse> {
    let operator = sdk::address::val_codec_to_bytes(&msg.validator_address)
        .map_err(|e| invalid_address("validator", &e))?;
    let delegator = sdk::address::acc_codec_to_bytes(&msg.delegator_address)
        .map_err(|e| invalid_address("delegator", &e))?;
    let paid = withdraw_delegation_rewards(ctx, &delegator, &operator)?;
    Ok(MsgWithdrawDelegatorRewardResponse {
        amount: paid.to_proto(),
    })
}

/// `WithdrawDelegationRewards`.
pub(crate) fn withdraw_delegation_rewards(
    ctx: &mut Context<'_>,
    delegator: &[u8],
    operator: &[u8],
) -> Result<Coins> {
    let validator = x_staking::store::validator(ctx, operator)?;
    let delegation = delegation(ctx, delegator, operator)?;
    let to = destination(ctx, delegator)?;
    let paid = withdraw_rewards(ctx, &validator, &delegation, &to)?;
    keeper::initialize_delegation(ctx, operator, delegator)?;
    Ok(paid)
}

pub(crate) fn withdraw_validator_commission(
    ctx: &mut Context<'_>,
    msg: &MsgWithdrawValidatorCommission,
) -> Result<MsgWithdrawValidatorCommissionResponse> {
    let operator = sdk::address::val_codec_to_bytes(&msg.validator_address)
        .map_err(|e| invalid_address("validator", &e))?;
    let earned = store::get_commission(ctx, &operator)?;
    if earned.is_zero() {
        return Err(distribution_errors::no_validator_commission());
    }
    let (commission, remainder) = earned.truncate_decimal()?;
    store::set_commission(ctx, &operator, &remainder)?;
    let outstanding = store::get_outstanding(ctx, &operator)?;
    let left = outstanding.sub(&DecCoins::from_coins(&commission)?)?;
    store::set_outstanding(ctx, &operator, &left)?;
    if !commission.is_empty() {
        let to = destination(ctx, &operator)?;
        x_bank::send_from_module_to_account(ctx, MODULE_NAME, &to, &commission)?;
    }
    ctx.events.emit(event(
        "withdraw_commission",
        [("amount", commission.to_string())],
    ));
    Ok(MsgWithdrawValidatorCommissionResponse {
        amount: commission.to_proto(),
    })
}

/// The distribution module's staking hooks.
pub(crate) struct Hooks;

impl StakingHooks for Hooks {
    fn after_validator_created(&self, ctx: &mut Context<'_>, validator: &[u8]) -> Result<()> {
        x_distribution::Hooks.after_validator_created(ctx, validator)
    }

    fn after_validator_removed(
        &self,
        ctx: &mut Context<'_>,
        _: &[u8],
        validator: &[u8],
    ) -> Result<()> {
        let mut outstanding = store::get_outstanding(ctx, validator)?;
        let commission = store::get_commission(ctx, validator)?;
        if !commission.is_zero() {
            outstanding = outstanding.sub(&commission)?;
            let to = destination(ctx, validator)?;
            pay(ctx, &commission, &to)?;
        }
        let pool = store::get_fee_pool(ctx)?.add(&outstanding)?;
        store::set_fee_pool(ctx, &pool)?;
        ctx.delete(STORE_KEY, &store::outstanding_key(validator))?;
        ctx.delete(STORE_KEY, &store::commission_key(validator))?;
        store::delete_prefix(ctx, &store::slash_event_prefix(validator))?;
        store::delete_prefix(ctx, &store::historical_prefix(validator))?;
        ctx.delete(STORE_KEY, &store::current_key(validator))
    }

    fn before_delegation_created(
        &self,
        ctx: &mut Context<'_>,
        delegator: &[u8],
        validator: &[u8],
    ) -> Result<()> {
        x_distribution::Hooks.before_delegation_created(ctx, delegator, validator)
    }

    fn before_delegation_shares_modified(
        &self,
        ctx: &mut Context<'_>,
        delegator: &[u8],
        operator: &[u8],
    ) -> Result<()> {
        let validator = x_staking::store::validator(ctx, operator)?;
        let delegation = delegation(ctx, delegator, operator)?;
        let to = destination(ctx, delegator)?;
        withdraw_rewards(ctx, &validator, &delegation, &to).map(|_| ())
    }

    fn after_delegation_modified(
        &self,
        ctx: &mut Context<'_>,
        delegator: &[u8],
        validator: &[u8],
    ) -> Result<()> {
        x_distribution::Hooks.after_delegation_modified(ctx, delegator, validator)
    }

    fn before_validator_slashed(
        &self,
        ctx: &mut Context<'_>,
        validator: &[u8],
        fraction: &LegacyDec,
    ) -> Result<()> {
        x_distribution::Hooks.before_validator_slashed(ctx, validator, fraction)
    }
}
