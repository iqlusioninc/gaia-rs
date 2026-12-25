//! Pays the rewards of tokenized delegations to their owners.

use sdk::address::{acc_codec_to_bytes, val_codec_to_bytes};
use sdk::coins::Coins;
use sdk::error::sdk as errors;
use sdk::event::event;
use sdk::{Context, Result};
use x_staking::store as staking;

use super::{error, records};
use crate::{distribution, tx, unsupported};

/// Module accounts must not get rewards. `external` is a word that Go's error
/// has in one place.
pub(super) fn check_receiver(address: &[u8], external: &str) -> Result<()> {
    if tx::is_disputed(address) {
        return Err(unsupported("a module account that owns tokenized shares"));
    }
    if x_bank::is_blocked(address) {
        return Err(errors::unauthorized(format!(
            "{} is not allowed to receive {external}funds",
            x_auth::bech32(address)?
        )));
    }
    Ok(())
}

fn emit(ctx: &mut Context<'_>, owner: &[u8], amount: &Coins) -> Result<()> {
    ctx.events.emit(event(
        "withdraw_tokenize_share_reward",
        [
            ("withdraw_address", x_auth::bech32(owner)?),
            ("amount", amount.to_string()),
        ],
    ));
    Ok(())
}

/// `WithdrawTokenizeShareRecordReward`.
pub(super) fn withdraw(ctx: &mut Context<'_>, owner: &[u8], id: u64) -> Result<()> {
    let record = records::must_get(ctx, id)?;
    check_receiver(owner, "")?;
    if record.owner != x_auth::bech32(owner)? {
        return Err(error::not_owner());
    }
    let account = record.account();
    let operator = val_codec_to_bytes(&record.validator)?;
    staking::validator(ctx, &operator)?;
    staking::get_delegation(ctx, &account, &operator)?
        .ok_or_else(x_staking::errors::no_delegation)?;
    distribution::withdraw_delegation_rewards(ctx, &account, &operator)?;
    let rewards = x_bank::get_all_balances(ctx, &account)?;
    if !rewards.is_empty() {
        x_bank::send_coins(ctx, &account, owner, &rewards)?;
    }
    emit(ctx, owner, &rewards)
}

/// `WithdrawAllTokenizeShareRecordReward`: skips what cannot be withdrawn.
pub(super) fn withdraw_all(ctx: &mut Context<'_>, owner: &[u8]) -> Result<()> {
    check_receiver(owner, "external ")?;
    let mut total = Coins::new();
    for record in records::by_owner(ctx, owner)? {
        let account = record.account();
        let operator = val_codec_to_bytes(&record.validator)?;
        if staking::get_validator(ctx, &operator)?.is_none()
            || staking::get_delegation(ctx, &account, &operator)?.is_none()
        {
            continue;
        }
        let branch = ctx.branch();
        match withdraw_to(ctx, &account, &operator, owner) {
            // The withdrawal itself is lost as well if there is nothing to pay.
            Ok(rewards) if !rewards.is_empty() => {
                ctx.write(branch);
                total = total.add(&rewards)?;
            }
            // Go logs the error.
            Ok(_) | Err(_) => ctx.discard(branch),
        }
    }
    emit(ctx, owner, &total)
}

fn withdraw_to(
    ctx: &mut Context<'_>,
    account: &[u8],
    operator: &[u8],
    owner: &[u8],
) -> Result<Coins> {
    distribution::withdraw_delegation_rewards(ctx, account, operator)?;
    let rewards = x_bank::get_all_balances(ctx, account)?;
    if !rewards.is_empty() {
        x_bank::send_coins(ctx, account, owner, &rewards)?;
    }
    Ok(rewards)
}

/// `WithdrawSingleShareRecordReward`, for a record that is about to go.
pub(super) fn withdraw_last(ctx: &mut Context<'_>, id: u64) -> Result<()> {
    let record = records::must_get(ctx, id)?;
    let owner = acc_codec_to_bytes(&record.owner)?;
    check_receiver(&owner, "")?;
    let account = record.account();
    let operator = val_codec_to_bytes(&record.validator)?;
    let validator = staking::get_validator(ctx, &operator)?;
    let delegation = staking::get_delegation(ctx, &account, &operator)?;
    if validator.is_some() && delegation.is_some() {
        distribution::withdraw_delegation_rewards(ctx, &account, &operator)?;
    }
    let rewards = x_bank::get_all_balances(ctx, &account)?;
    if rewards.is_empty() {
        return Ok(());
    }
    x_bank::send_coins(ctx, &account, &owner, &rewards)?;
    emit(ctx, &owner, &rewards)
}
