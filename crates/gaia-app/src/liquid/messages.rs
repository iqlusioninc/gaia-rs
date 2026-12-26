//! The messages of `x/liquid`.

use celestia_proto::cosmos::base::v1beta1::Coin as ProtoCoin;
use math::Int;
use prost::{Message, Name};
use protobuf_wkt::Timestamp;
use sdk::address::{acc_codec_to_bytes, val_codec_to_bytes};
use sdk::coins::{Coin, Coins};
use sdk::error::sdk as errors;
use sdk::event::event;
use sdk::{Context, Result};
use x_auth::Account;
use x_staking::types::BondStatus;
use x_staking::{BONDED_POOL, NOT_BONDED_POOL, delegation, store as staking};

use super::records::{self, TokenizeShareRecord};
use super::{Lock, cap, error, lock, rewards};

/// The module that mints the tokens for shares.
const MINTER: &str = "mint";

macro_rules! messages {
    ($($(#[$doc:meta])* $name:ident {
        $($field:ident: $type:ty = $kind:tt $tag:literal,)*
    })*) => {
        $(
            $(#[$doc])*
            #[derive(Clone, PartialEq, Message)]
            pub(crate) struct $name {
                $(#[prost($kind, tag = $tag)] pub(super) $field: $type,)*
            }

            impl Name for $name {
                const PACKAGE: &'static str = "gaia.liquid.v1beta1";
                const NAME: &'static str = stringify!($name);

                fn type_url() -> String {
                    format!("/{}", Self::full_name())
                }
            }
        )*
    };
}

messages! {
    /// Changes how much stake may be liquid.
    MsgUpdateParams {
        authority: String = string "1",
        params: Option<cap::Params> = message "2",
    }
    MsgUpdateParamsResponse {}
    /// Turns a part of a delegation into tokens.
    MsgTokenizeShares {
        delegator_address: String = string "1",
        validator_address: String = string "2",
        amount: Option<ProtoCoin> = message "3",
        tokenized_share_owner: String = string "4",
    }
    MsgTokenizeSharesResponse {
        amount: Option<ProtoCoin> = message "1",
    }
    /// Turns such tokens into a delegation again.
    MsgRedeemTokensForShares {
        delegator_address: String = string "1",
        amount: Option<ProtoCoin> = message "2",
    }
    MsgRedeemTokensForSharesResponse {
        amount: Option<ProtoCoin> = message "1",
    }
    /// Gives the rewards of a tokenized delegation to somebody else.
    MsgTransferTokenizeShareRecord {
        tokenize_share_record_id: u64 = uint64 "1",
        sender: String = string "2",
        new_owner: String = string "3",
    }
    MsgTransferTokenizeShareRecordResponse {}
    /// Forbids to tokenize the account's delegations.
    MsgDisableTokenizeShares {
        delegator_address: String = string "1",
    }
    MsgDisableTokenizeSharesResponse {}
    /// Allows it again after the unbonding time.
    MsgEnableTokenizeShares {
        delegator_address: String = string "1",
    }
    MsgEnableTokenizeSharesResponse {
        completion_time: Option<Timestamp> = message "1",
    }
    MsgWithdrawTokenizeShareRecordReward {
        owner_address: String = string "1",
        record_id: u64 = uint64 "2",
    }
    MsgWithdrawTokenizeShareRecordRewardResponse {}
    MsgWithdrawAllTokenizeShareRecordReward {
        owner_address: String = string "1",
    }
    MsgWithdrawAllTokenizeShareRecordRewardResponse {}
}

fn positive(coin: Option<&ProtoCoin>) -> Result<Coin> {
    let (coin, valid) = x_staking::msgs::parse_coin(coin);
    if valid && coin.amount.is_positive() {
        Ok(coin)
    } else {
        Err(errors::invalid_request("invalid shares amount"))
    }
}

/// `sdk.Coins{coin}`, which is not valid if the amount is zero.
fn single(coin: &Coin) -> Coins {
    Coins(vec![coin.clone()])
}

/// The tokens that a validator's removed shares were are not bonded any more.
fn leave_bonded_pool(ctx: &mut Context<'_>, tokens: &Coin) -> Result<()> {
    let coins = Coins::sanitized(vec![tokens.clone()])?;
    x_bank::send_from_module_to_module(ctx, BONDED_POOL, NOT_BONDED_POOL, &coins)
}

fn delegate(
    ctx: &mut Context<'_>,
    delegator: &[u8],
    validator: &[u8],
    tokens: &Int,
) -> Result<String> {
    // It has changed since it was last read.
    let validator = staking::validator(ctx, validator)?;
    delegation::delegate(
        ctx,
        delegator,
        tokens,
        BondStatus::Unbonded,
        &validator,
        true,
    )?;
    Ok(validator.operator_address)
}

pub(crate) fn update_params(
    ctx: &mut Context<'_>,
    msg: &MsgUpdateParams,
) -> Result<MsgUpdateParamsResponse> {
    crate::params::check_authority(&msg.authority)?;
    cap::set_params(ctx, &msg.params.clone().unwrap_or_default())?;
    Ok(MsgUpdateParamsResponse {})
}

pub(crate) fn tokenize(
    ctx: &mut Context<'_>,
    msg: &MsgTokenizeShares,
) -> Result<MsgTokenizeSharesResponse> {
    let operator = val_codec_to_bytes(&msg.validator_address)?;
    let validator = staking::validator(ctx, &operator)?;
    let delegator = acc_codec_to_bytes(&msg.delegator_address)?;
    acc_codec_to_bytes(&msg.tokenized_share_owner)?;
    let amount = positive(msg.amount.as_ref())?;
    match lock::get(ctx, &delegator)? {
        Lock::Unlocked => {}
        Lock::Locked => return Err(error::disabled()),
        Lock::Expiring(time) => {
            let time = sdk::time::go_time_string(&time);
            return Err(error::disabled().wrap(format!("tokenization will be allowed at {time}")));
        }
    }
    let denom = staking::bond_denom(ctx)?;
    if amount.denom != denom {
        return Err(error::only_bond_denom());
    }
    if let Some(account) = x_auth::get_account(ctx, &delegator)?
        && x_auth::vesting::is_vesting(&account)
        && !has_vested_delegation(&account, &ctx.header.time, &amount)?
    {
        return Err(error::vesting());
    }
    let shares = delegation::validate_unbond_amount(ctx, &delegator, &operator, &amount.amount)?;
    if shares.is_zero() {
        return Err(error::insufficient_shares().wrap("cannot tokenize zero shares"));
    }
    if staking::has_receiving_redelegation(ctx, &delegator, &operator)? {
        return Err(error::redelegation_in_progress());
    }
    cap::increase_total(ctx, &amount.amount)?;
    cap::increase_validator(ctx, &operator, &shares)?;

    let record =
        TokenizeShareRecord::next(ctx, &msg.tokenized_share_owner, &msg.validator_address)?;
    let account = record.account();
    let tokens = delegation::unbond(ctx, &delegator, &operator, &shares)?;
    let tokens = Coin::with_amount(denom, tokens);
    if validator.is_bonded() {
        leave_bonded_pool(ctx, &tokens)?;
    }
    x_bank::undelegate_coins_from_module_to_account(
        ctx,
        NOT_BONDED_POOL,
        &delegator,
        &single(&tokens),
    )?;
    // The validator as it was, but the shares may be fewer by a rounding error.
    let shares = validator.shares_from_tokens(&tokens.amount)?.truncate_int();
    let share_token = Coin::with_amount(record.denom(), shares);
    x_bank::mint_coins(ctx, MINTER, &single(&share_token))?;
    x_bank::send_from_module_to_account(ctx, MINTER, &delegator, &single(&share_token))?;
    records::add(ctx, &record)?;
    x_bank::send_coins(ctx, &delegator, &account, &single(&tokens))?;
    delegate(ctx, &account, &operator, &tokens.amount)?;
    ctx.events.emit(event(
        "tokenize_shares",
        [
            ("delegator", msg.delegator_address.clone()),
            ("validator", msg.validator_address.clone()),
            ("share_owner", msg.tokenized_share_owner.clone()),
            ("share_record_id", record.id.to_string()),
            ("amount", amount.to_string()),
            ("tokenized_shares", share_token.to_string()),
        ],
    ));
    Ok(MsgTokenizeSharesResponse {
        amount: Some(share_token.to_proto()),
    })
}

/// `CheckVestedDelegationInVestingAccount`: whether the account delegated the
/// amount of what has vested.
fn has_vested_delegation(account: &Account, now: &Timestamp, amount: &Coin) -> Result<bool> {
    let base = match account {
        Account::ContinuousVesting(a) => &a.base_vesting_account,
        Account::DelayedVesting(a) => &a.base_vesting_account,
        Account::PeriodicVesting(a) => &a.base_vesting_account,
        Account::PermanentLocked(a) => &a.base_vesting_account,
        Account::Base(_) | Account::Module(_) | Account::Interchain(_) => &None,
    };
    let Some(base) = base else {
        return Ok(false);
    };
    let of_denom = |coins: &[ProtoCoin]| -> Result<Int> {
        Ok(Coins::from_proto(coins)?.amount_of(&amount.denom))
    };
    let vesting = x_auth::vesting::vesting_coins(account, now)?.amount_of(&amount.denom);
    let mut vested = of_denom(&base.delegated_free)?;
    // What has vested since the account last changed its delegations.
    let since = of_denom(&base.delegated_vesting)?
        .checked_sub(&vesting)
        .map_err(sdk::coins::math_err)?;
    if since.is_positive() {
        vested = vested.checked_add(&since).map_err(sdk::coins::add_panic)?;
    }
    Ok(vested >= amount.amount)
}

pub(crate) fn redeem(
    ctx: &mut Context<'_>,
    msg: &MsgRedeemTokensForShares,
) -> Result<MsgRedeemTokensForSharesResponse> {
    let delegator = acc_codec_to_bytes(&msg.delegator_address)?;
    let share_token = positive(msg.amount.as_ref())?;
    let balance = x_bank::get_balance(ctx, &delegator, &share_token.denom)?;
    if balance.amount < share_token.amount {
        return Err(error::not_enough_balance());
    }
    let record = records::by_denom(ctx, &share_token.denom)?;
    let account = record.account();
    let operator = val_codec_to_bytes(&record.validator)?;
    let validator = staking::validator(ctx, &operator)?;
    let delegated = staking::get_delegation(ctx, &account, &operator)?
        .ok_or_else(x_staking::errors::no_delegation)?
        .shares;
    // All of them, also the fraction that has no token.
    let shares = if share_token.amount == delegated.truncate_int() {
        delegated
    } else {
        share_token.amount.to_legacy_dec()
    };
    let tokens = validator.tokens_from_shares(&shares)?.truncate_int();
    if tokens.is_zero() {
        return Err(error::tiny_redemption());
    }
    cap::decrease_total(ctx, &tokens)?;
    cap::decrease_validator(ctx, &operator, &shares)?;

    let tokens = delegation::unbond(ctx, &account, &operator, &shares)?;
    if validator.is_bonded() {
        let denom = staking::bond_denom(ctx)?;
        leave_bonded_pool(ctx, &Coin::with_amount(denom, tokens.clone()))?;
    }
    if staking::get_delegation(ctx, &account, &operator)?.is_none() {
        rewards::withdraw_last(ctx, record.id)?;
        records::remove(ctx, record.id)?;
    }
    let burnt = single(&share_token);
    x_bank::send_from_account_to_module(ctx, &delegator, NOT_BONDED_POOL, &burnt)?;
    x_bank::burn_coins(ctx, NOT_BONDED_POOL, &burnt)?;

    let returned = Coin::with_amount(staking::bond_denom(ctx)?, tokens);
    x_bank::send_from_module_to_account(ctx, NOT_BONDED_POOL, &delegator, &single(&returned))?;
    let validator = delegate(ctx, &delegator, &operator, &returned.amount)?;
    ctx.events.emit(event(
        "redeem_shares",
        [
            ("delegator", msg.delegator_address.clone()),
            ("validator", validator),
            ("amount", share_token.to_string()),
        ],
    ));
    Ok(MsgRedeemTokensForSharesResponse {
        amount: Some(returned.to_proto()),
    })
}

pub(crate) fn transfer_record(
    ctx: &mut Context<'_>,
    msg: &MsgTransferTokenizeShareRecord,
) -> Result<MsgTransferTokenizeShareRecordResponse> {
    let mut record =
        records::get(ctx, msg.tokenize_share_record_id)?.ok_or_else(error::no_record)?;
    if record.owner != msg.sender {
        return Err(error::not_owner());
    }
    let address = |text: &str| acc_codec_to_bytes(text).map_err(|_| errors::invalid_address(""));
    let old = address(&record.owner)?;
    let new = address(&msg.new_owner)?;
    rewards::check_receiver(&old, "")?;
    rewards::check_receiver(&new, "")?;
    records::transfer(ctx, &mut record, &old, &new, &msg.new_owner)?;
    ctx.events.emit(event(
        "transfer_tokenize_share_record",
        [
            ("share_record_id", record.id.to_string()),
            ("sender", msg.sender.clone()),
            ("share_owner", msg.new_owner.clone()),
        ],
    ));
    Ok(MsgTransferTokenizeShareRecordResponse {})
}

/// The signer. Go panics if it is not an address.
fn signer(address: &str) -> Result<Vec<u8>> {
    acc_codec_to_bytes(address).map_err(|e| sdk::error::go_panic(e.log))
}

pub(crate) fn disable(
    ctx: &mut Context<'_>,
    msg: &MsgDisableTokenizeShares,
) -> Result<MsgDisableTokenizeSharesResponse> {
    let delegator = signer(&msg.delegator_address)?;
    match lock::get(ctx, &delegator)? {
        Lock::Unlocked => {}
        Lock::Locked => return Err(error::already_disabled()),
        Lock::Expiring(time) => lock::cancel_expiration(ctx, &delegator, &time)?,
    }
    lock::set(ctx, &delegator, &sdk::time::go_zero())?;
    Ok(MsgDisableTokenizeSharesResponse {})
}

pub(crate) fn enable(
    ctx: &mut Context<'_>,
    msg: &MsgEnableTokenizeShares,
) -> Result<MsgEnableTokenizeSharesResponse> {
    let delegator = signer(&msg.delegator_address)?;
    match lock::get(ctx, &delegator)? {
        Lock::Locked => {}
        Lock::Unlocked => return Err(error::already_enabled()),
        Lock::Expiring(time) => {
            let time = sdk::time::go_time_string(&time);
            return Err(error::already_enabled().wrap(format!(
                "tokenize shares re-enablement already in progress, ending at {time}"
            )));
        }
    }
    let time = lock::expire(ctx, &delegator)?;
    Ok(MsgEnableTokenizeSharesResponse {
        completion_time: Some(time),
    })
}

pub(crate) fn withdraw(
    ctx: &mut Context<'_>,
    msg: &MsgWithdrawTokenizeShareRecordReward,
) -> Result<MsgWithdrawTokenizeShareRecordRewardResponse> {
    let owner = acc_codec_to_bytes(&msg.owner_address)?;
    rewards::withdraw(ctx, &owner, msg.record_id)?;
    Ok(MsgWithdrawTokenizeShareRecordRewardResponse {})
}

pub(crate) fn withdraw_all(
    ctx: &mut Context<'_>,
    msg: &MsgWithdrawAllTokenizeShareRecordReward,
) -> Result<MsgWithdrawAllTokenizeShareRecordRewardResponse> {
    let owner = acc_codec_to_bytes(&msg.owner_address)?;
    rewards::withdraw_all(ctx, &owner)?;
    Ok(MsgWithdrawAllTokenizeShareRecordRewardResponse {})
}
