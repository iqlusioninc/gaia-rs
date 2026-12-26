//! cosmos-sdk v0.53.9 `x/auth/vesting`: creates accounts whose tokens are
//! released over time. Celestia only has one of the three messages, and its
//! has another field.

use celestia_proto::cosmos::auth::v1beta1::BaseAccount;
use celestia_proto::cosmos::base::v1beta1::Coin as RawCoin;
use celestia_proto::cosmos::vesting::v1beta1::{
    BaseVestingAccount, ContinuousVestingAccount, DelayedVestingAccount,
    MsgCreatePeriodicVestingAccount, MsgCreatePeriodicVestingAccountResponse,
    MsgCreatePermanentLockedAccount, MsgCreatePermanentLockedAccountResponse,
    MsgCreateVestingAccount, MsgCreateVestingAccountResponse, PeriodicVestingAccount,
    PermanentLockedAccount,
};
use sdk::address::acc_codec_to_bytes;
use sdk::coins::{Coins, raw_coins_is_valid, raw_coins_string};
use sdk::error::sdk as errors;
use sdk::{Context, Result};
use x_auth::Account;
use x_bank::msgs::is_send_enabled_coins;

use crate::unsupported;

/// Go refuses a transaction with a field that it does not know.
pub(crate) fn validate(msg: &MsgCreateVestingAccount) -> Result<()> {
    if msg.start_time == 0 {
        Ok(())
    } else {
        Err(unsupported("a new vesting account with a start time"))
    }
}

fn address(address: &str, which: &str) -> Result<Vec<u8>> {
    acc_codec_to_bytes(address)
        .map_err(|e| errors::invalid_address(format!("invalid '{which}' address: {}", e.log)))
}

/// `validateAmount`.
fn valid_amount(coins: &[RawCoin]) -> Result<Coins> {
    if coins.is_empty() || !raw_coins_is_valid(coins)? {
        return Err(errors::invalid_coins("").wrap(raw_coins_string(coins)));
    }
    Coins::from_proto(coins)
}

fn check_receiver(address: &[u8], name: &str) -> Result<()> {
    if x_bank::is_blocked(address) {
        return Err(errors::unauthorized(format!(
            "{name} is not allowed to receive funds"
        )));
    }
    Ok(())
}

fn check_is_new(ctx: &mut Context<'_>, address: &[u8], name: &str) -> Result<()> {
    if x_auth::get_account(ctx, address)?.is_some() {
        return Err(errors::invalid_request(format!(
            "account {name} already exists"
        )));
    }
    Ok(())
}

fn base_account(
    ctx: &mut Context<'_>,
    address: &[u8],
    amount: &Coins,
    end_time: i64,
) -> Result<BaseVestingAccount> {
    let account_number = x_auth::next_account_number(ctx)?;
    Ok(BaseVestingAccount {
        base_account: Some(BaseAccount {
            address: x_auth::bech32(address)?,
            account_number,
            ..BaseAccount::default()
        }),
        original_vesting: amount.to_proto(),
        end_time,
        ..BaseVestingAccount::default()
    })
}

/// `CreateVestingAccount`.
pub(crate) fn create(
    ctx: &mut Context<'_>,
    msg: &MsgCreateVestingAccount,
) -> Result<MsgCreateVestingAccountResponse> {
    let from = address(&msg.from_address, "from")?;
    let to = address(&msg.to_address, "to")?;
    let amount = valid_amount(&msg.amount)?;
    if msg.end_time <= 0 {
        return Err(errors::invalid_request("invalid end time"));
    }
    is_send_enabled_coins(ctx, &amount)?;
    check_receiver(&to, &msg.to_address)?;
    check_is_new(ctx, &to, &msg.to_address)?;
    let base = Some(base_account(ctx, &to, &amount, msg.end_time)?);
    let account = if msg.delayed {
        Account::DelayedVesting(DelayedVestingAccount {
            base_vesting_account: base,
        })
    } else {
        Account::ContinuousVesting(ContinuousVestingAccount {
            base_vesting_account: base,
            start_time: ctx.header.time.seconds,
        })
    };
    x_auth::set_account(ctx, &account)?;
    x_bank::send_coins(ctx, &from, &to, &amount)?;
    Ok(MsgCreateVestingAccountResponse {})
}

/// `CreatePermanentLockedAccount`.
pub(crate) fn create_locked(
    ctx: &mut Context<'_>,
    msg: &MsgCreatePermanentLockedAccount,
) -> Result<MsgCreatePermanentLockedAccountResponse> {
    let from = address(&msg.from_address, "from")?;
    let to = address(&msg.to_address, "to")?;
    let amount = valid_amount(&msg.amount)?;
    is_send_enabled_coins(ctx, &amount)?;
    check_receiver(&to, &msg.to_address)?;
    check_is_new(ctx, &to, &msg.to_address)?;
    let account = Account::PermanentLocked(PermanentLockedAccount {
        base_vesting_account: Some(base_account(ctx, &to, &amount, 0)?),
    });
    x_auth::set_account(ctx, &account)?;
    x_bank::send_coins(ctx, &from, &to, &amount)?;
    Ok(MsgCreatePermanentLockedAccountResponse {})
}

/// `CreatePeriodicVestingAccount`.
pub(crate) fn create_periodic(
    ctx: &mut Context<'_>,
    msg: &MsgCreatePeriodicVestingAccount,
) -> Result<MsgCreatePeriodicVestingAccountResponse> {
    let from = address(&msg.from_address, "from")?;
    let to = address(&msg.to_address, "to")?;
    if msg.start_time < 1 {
        return Err(errors::invalid_request(format!(
            "invalid start time of {}, length must be greater than 0",
            msg.start_time
        )));
    }
    let mut total = Coins::new();
    let mut end_time = msg.start_time;
    for (i, period) in msg.vesting_periods.iter().enumerate() {
        if period.length < 1 {
            return Err(errors::invalid_request(format!(
                "invalid period length of {} in period {i}, length must be greater than 0",
                period.length
            )));
        }
        total = total.add(&valid_amount(&period.amount)?)?;
        end_time = end_time.wrapping_add(period.length);
    }
    check_receiver(&to, &msg.to_address)?;
    check_is_new(ctx, &to, &msg.to_address)?;
    is_send_enabled_coins(ctx, &total)?;
    let base = base_account(ctx, &to, &total, end_time)?;
    // The rest of `PeriodicVestingAccount.Validate` always holds.
    if msg.start_time >= end_time {
        return Err(errors::invalid_request(
            "vesting start-time cannot be before end-time",
        ));
    }
    let account = Account::PeriodicVesting(PeriodicVestingAccount {
        base_vesting_account: Some(base),
        start_time: msg.start_time,
        vesting_periods: msg.vesting_periods.clone(),
    });
    x_auth::set_account(ctx, &account)?;
    x_bank::send_coins(ctx, &from, &to, &total)?;
    Ok(MsgCreatePeriodicVestingAccountResponse {})
}

#[cfg(test)]
mod tests {
    #[test]
    fn does_what_go_does_with_vesting_accounts() {
        let fixtures = include_str!("../testdata/vesting.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }
}
