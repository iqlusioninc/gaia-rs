//! cosmos-sdk v0.53.9 `x/distribution`: withdrawing rewards, and to where.
//!
//! The SDK chooses when to pay and how to settle the change. Gaia
//! resolves blocked destinations and permits vesting accounts to
//! register their own withdrawal addresses.

use std::cell::Cell;

use celestia_proto::cosmos::distribution::v1beta1::{
    MsgSetWithdrawAddress, MsgSetWithdrawAddressResponse, MsgWithdrawDelegatorReward,
    MsgWithdrawDelegatorRewardResponse, MsgWithdrawValidatorCommission,
    MsgWithdrawValidatorCommissionResponse,
};
use cosmos_sdk_coins::distribution::{self as rewards, Settlement, Trigger};
use math::{Int, LegacyDec};
use sdk::coins::{Coin, Coins};
use sdk::dec_coins::DecCoins;
use sdk::error::sdk as errors;
use sdk::event::event;
use sdk::{Context, Result, SdkError};
use x_distribution::{MODULE_NAME, errors as distribution_errors, keeper, store};
use x_staking::StakingHooks;
use x_staking::types::{Delegation, Validator};

/// The denom that the SDK reports for no rewards: Gaia registers no base denom.
const NO_REWARDS_DENOM: &str = "stake";

thread_local! {
    /// `IsStrictWithdraw`.
    static IS_STRICT: Cell<bool> = const { Cell::new(false) };
}

/// Runs a message of x/staking. If it withdraws rewards that cannot go to the
/// address chosen for them, it fails. In all other cases they go elsewhere.
pub(crate) fn strictly<M, R>(
    ctx: &mut Context<'_>,
    msg: &M,
    handle: fn(&mut Context<'_>, &M) -> Result<R>,
) -> Result<R> {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            IS_STRICT.set(self.0);
        }
    }
    let _reset = Reset(IS_STRICT.replace(true));
    handle(ctx, msg)
}

/// Where rewards go.
struct Destination {
    /// The address that the owner chose.
    chosen: Vec<u8>,
    /// `None` is the community pool.
    actual: Option<Vec<u8>>,
}

/// `resolveWithdrawDestinationStrict`.
fn chosen_destination(ctx: &mut Context<'_>, owner: &[u8]) -> Result<Vec<u8>> {
    let address = store::get_withdraw_addr(ctx, owner)?;
    if x_bank::is_blocked(&address) {
        let address = x_auth::bech32(&address)?;
        return Err(errors::unauthorized(format!(
            "{address} is not allowed to receive funds"
        )));
    }
    Ok(address)
}

/// `resolveWithdrawDestination`. An address can become blocked after it was
/// chosen.
fn destination(ctx: &mut Context<'_>, owner: &[u8]) -> Result<Destination> {
    if IS_STRICT.get() {
        let chosen = chosen_destination(ctx, owner)?;
        let actual = Some(chosen.clone());
        return Ok(Destination { chosen, actual });
    }
    let chosen = store::get_withdraw_addr(ctx, owner)?;
    let actual = [chosen.as_slice(), owner]
        .into_iter()
        .find(|address| !x_bank::is_blocked(address))
        .map(<[u8]>::to_vec);
    Ok(Destination { chosen, actual })
}

/// `emitWithdrawDestinationRedirectedEvent`, if they do not go where they were
/// meant to.
fn report_redirection(
    ctx: &mut Context<'_>,
    to: &Destination,
    operator: String,
    delegator: Option<String>,
) -> Result<()> {
    let actual = match &to.actual {
        Some(actual) if *actual == to.chosen => return Ok(()),
        Some(actual) => x_auth::bech32(actual)?,
        None => "community_pool".into(),
    };
    let mut attributes = vec![
        ("original_withdraw_address", x_auth::bech32(&to.chosen)?),
        ("withdraw_address", actual),
        ("validator", operator),
    ];
    attributes.extend(delegator.map(|delegator| ("delegator", delegator)));
    let event = event("withdraw_addr_redirected", attributes);
    ctx.events.emit(event);
    Ok(())
}

/// `sendCoinsToDestination`: the remainder goes to the community pool.
fn send_to_destination(
    ctx: &mut Context<'_>,
    whole: &Coins,
    remainder: DecCoins,
    to: Option<&[u8]>,
) -> Result<DecCoins> {
    let Some(to) = to else {
        return remainder.add(&DecCoins::from_coins(whole)?);
    };
    if !whole.is_empty() {
        x_bank::send_from_module_to_account(ctx, MODULE_NAME, to, whole)?;
    }
    Ok(remainder)
}

fn credit_pool(ctx: &mut Context<'_>, remainder: &DecCoins) -> Result<()> {
    let pool = store::get_fee_pool(ctx)?.add(remainder)?;
    store::set_fee_pool(ctx, &pool)
}

fn pay_reward(
    ctx: &mut Context<'_>,
    operator: &[u8],
    trigger: Trigger,
    earned: &DecCoins,
    outstanding: &DecCoins,
    to: Option<&[u8]>,
) -> Result<Coins> {
    let mut plan = rewards::withdrawal(
        crate::SDK_VERSION,
        trigger,
        &earned.0,
        &outstanding.0,
        |denom, amount| Coin::with_amount(denom, amount),
    )
    .map_err(|e| sdk::error::go_panic(e.panic_message()))?;
    let paid = Coins(std::mem::take(&mut plan.whole));
    plan.remainder = send_to_destination(ctx, &paid, DecCoins(plan.remainder), to)?.0;
    plan.settle(|write| match write {
        Settlement::CommunityPool(amount) => credit_pool(ctx, &DecCoins(amount)),
        Settlement::Debit(amount) => {
            let left = outstanding.sub(&DecCoins(amount))?;
            store::set_outstanding(ctx, operator, &left)
        }
    })?;
    Ok(paid)
}

/// `withdrawDelegationRewards`.
fn withdraw_rewards(
    ctx: &mut Context<'_>,
    validator: &Validator,
    delegation: &Delegation,
    trigger: Trigger,
    to: Option<&[u8]>,
) -> Result<Coins> {
    let delegator = x_auth::parse_bech32(&delegation.delegator_address)?;
    let operator = x_staking::addr::val_from_string(&delegation.validator_address)?;
    if !store::has_starting_info(ctx, &operator, &delegator)? {
        return Err(distribution_errors::empty_delegation_dist_info());
    }
    let period = keeper::increment_validator_period(ctx, validator)?;
    let earned = keeper::calculate_delegation_rewards(ctx, validator, delegation, period)?;
    let outstanding = store::get_outstanding(ctx, &operator)?;
    let mut paid = pay_reward(ctx, &operator, trigger, &earned, &outstanding, to)?;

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
    keeper::withdraw_delegation_rewards_with(ctx, delegator, operator, |ctx, validator, stake| {
        let to = chosen_destination(ctx, delegator)?;
        withdraw_rewards(ctx, validator, stake, Trigger::Explicit, Some(&to))
    })
}

pub(crate) fn set_withdraw_address(
    ctx: &mut Context<'_>,
    msg: &MsgSetWithdrawAddress,
) -> Result<MsgSetWithdrawAddressResponse> {
    let delegator = sdk::address::acc_codec_to_bytes(&msg.delegator_address)
        .map_err(|e| invalid_address("delegator", &e))?;
    let to = sdk::address::acc_codec_to_bytes(&msg.withdraw_address)
        .map_err(|e| invalid_address("withdraw", &e))?;
    keeper::set_withdraw_addr(ctx, &delegator, &to)?;
    Ok(MsgSetWithdrawAddressResponse {})
}

pub(crate) fn withdraw_validator_commission(
    ctx: &mut Context<'_>,
    msg: &MsgWithdrawValidatorCommission,
) -> Result<MsgWithdrawValidatorCommissionResponse> {
    let operator = sdk::address::val_codec_to_bytes(&msg.validator_address)
        .map_err(|e| invalid_address("validator", &e))?;
    let commission =
        keeper::withdraw_validator_commission_with(ctx, &operator, chosen_destination)?;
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
        keeper::remove_validator_with(ctx, validator, |ctx, whole, remainder| {
            let to = destination(ctx, validator)?;
            let change = send_to_destination(ctx, &whole, remainder, to.actual.as_deref())?;
            if !change.is_zero() {
                credit_pool(ctx, &change)?;
            }
            let operator = x_staking::addr::val_to_string(validator)?;
            report_redirection(ctx, &to, operator, None)
        })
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
        withdraw_rewards(
            ctx,
            &validator,
            &delegation,
            Trigger::BeforeSharesChange,
            to.actual.as_deref(),
        )?;
        let delegator = Some(delegation.delegator_address);
        report_redirection(ctx, &to, validator.operator_address, delegator)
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

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use sdk::store::{Kind, MultiStore};
    use sdk::{ExecMode, Header};
    use x_auth::Account;
    use x_distribution::STORE_KEY;

    use super::*;

    /// As a chain does that starts with the state of another one.
    #[test]
    fn community_pool_gets_fees_without_votes() {
        crate::configure_shared_crates().unwrap();
        sdk::version::set_app_version(12);
        for (height, moved) in [(1, false), (2, true)] {
            let mut stores = MultiStore::new();
            for store in [x_auth::STORE_KEY, x_bank::STORE_KEY, STORE_KEY] {
                stores.mount(store, Kind::Iavl).unwrap();
            }
            let header = Header {
                height,
                ..Header::default()
            };
            let ctx = &mut Context::new(&mut stores, header, ExecMode::Finalize);
            store::set_fee_pool(ctx, &DecCoins::default()).unwrap();
            let collector = x_bank::module_account_addr(ctx, x_auth::FEE_COLLECTOR).unwrap();
            let fees = Coin::new("uatom", 7);
            x_bank::set_balance(ctx, &collector, &fees).unwrap();
            x_distribution::begin_block(ctx).unwrap();
            let left = x_bank::get_all_balances(ctx, &collector).unwrap();
            assert_eq!(left.is_empty(), moved);
            let pool = store::get_fee_pool(ctx).unwrap();
            let expected = if moved {
                "7.000000000000000000uatom"
            } else {
                ""
            };
            assert_eq!(pool.to_string(), expected);
        }
    }

    #[test]
    fn vesting_accounts_can_set_a_withdraw_address() {
        const OWNER: [u8; 20] = [1; 20];
        crate::configure_shared_crates().unwrap();
        sdk::version::set_app_version(12);
        let mut stores = MultiStore::new();
        for store in [x_auth::STORE_KEY, STORE_KEY] {
            stores.mount(store, Kind::Iavl).unwrap();
        }
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        let params = store::Params {
            community_tax: LegacyDec::zero(),
            base_proposer_reward: None,
            bonus_proposer_reward: None,
            withdraw_addr_enabled: true,
        };
        store::set_params(ctx, &params).unwrap();
        let mut account = Account::DelayedVesting(Default::default());
        if let Account::DelayedVesting(vesting) = &mut account {
            let base = vesting.base_vesting_account.get_or_insert_default();
            base.base_account.get_or_insert_default().address = x_auth::bech32(&OWNER).unwrap();
        }
        x_auth::set_account(ctx, &account).unwrap();

        let msg = MsgSetWithdrawAddress {
            delegator_address: x_auth::bech32(&OWNER).unwrap(),
            withdraw_address: x_auth::bech32(&[2; 20]).unwrap(),
        };
        // The shared handler does not allow it.
        x_distribution::handle_set_withdraw_address(ctx, &msg).unwrap_err();
        set_withdraw_address(ctx, &msg).unwrap();
        assert_eq!(store::get_withdraw_addr(ctx, &OWNER).unwrap(), [2; 20]);
    }

    #[test]
    fn missing_stake_stops_before_the_withdraw_destination() -> Result<()> {
        crate::configure_shared_crates().unwrap();
        sdk::version::set_app_version(12);
        // Only staking is mounted. Reading a destination or accrued rewards
        // would reach an unrelated module and mask the staking error.
        let mut stores = MultiStore::new();
        stores.mount(x_staking::STORE_KEY, Kind::Iavl).unwrap();
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        let operator = [1; 20];
        let owner = [2; 20];
        let err = withdraw_delegation_rewards(ctx, &owner, &operator).unwrap_err();
        assert_eq!(err, x_staking::errors::no_validator_found());

        let validator = Validator::new(
            x_staking::addr::val_to_string(&operator)?,
            celestia_proto::Any::default(),
            Default::default(),
        );
        x_staking::store::set_validator(ctx, &validator)?;
        let err = withdraw_delegation_rewards(ctx, &owner, &operator).unwrap_err();
        assert_eq!(err, x_staking::errors::no_delegation());
        Ok(())
    }

    #[test]
    fn redirected_rewards_credit_the_pool_before_outstanding() -> Result<()> {
        use sdk::dec_coins::DecCoin;
        crate::configure_shared_crates()?;
        sdk::version::set_app_version(crate::SHARED_MODULE_RULES);
        let mut stores = MultiStore::new();
        stores.mount(STORE_KEY, Kind::Iavl)?;
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        let operator = [3; 20];
        let trigger = Trigger::BeforeSharesChange;
        let whole = DecCoins(vec![DecCoin::new("uatom", LegacyDec::new(4))]);
        let cap = DecCoins(vec![DecCoin::new(
            "uatom",
            LegacyDec::from_str_go("2.125").unwrap(),
        )]);
        store::set_outstanding(ctx, &operator, &cap)?;
        // A missing fee pool must stop the debit, even when the bank
        // cannot be used and all of the payment goes to the pool.
        assert!(pay_reward(ctx, &operator, trigger, &whole, &cap, None).is_err());
        assert_eq!(store::get_outstanding(ctx, &operator)?, cap);
        store::set_fee_pool(ctx, &DecCoins::new())?;
        let paid = pay_reward(ctx, &operator, trigger, &whole, &cap, None)?;
        assert_eq!(paid.to_string(), "2uatom");
        assert_eq!(store::get_fee_pool(ctx)?, cap);
        assert!(store::get_outstanding(ctx, &operator)?.is_empty());
        Ok(())
    }

    #[test]
    fn removal_resolves_blocked_destinations_even_for_fractional_commission() -> Result<()> {
        use sdk::dec_coins::DecCoin;

        crate::configure_shared_crates()?;
        sdk::version::set_app_version(crate::SHARED_MODULE_RULES);
        let operator = x_auth::module_address("bonded_tokens_pool");
        assert!(x_bank::is_blocked(&operator));
        let coins = |text| {
            DecCoins(vec![DecCoin::new(
                "uatom",
                LegacyDec::from_str_go(text).unwrap(),
            )])
        };
        for earned in ["0.25", "2.25"] {
            let mut stores = MultiStore::new();
            stores.mount(STORE_KEY, Kind::Iavl)?;
            let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
            store::set_fee_pool(ctx, &coins("0.75"))?;
            store::set_commission(ctx, &operator, &coins(earned))?;
            store::set_outstanding(ctx, &operator, &coins("3.25"))?;
            let err = strictly(ctx, &operator, |ctx, op| {
                Hooks.after_validator_removed(ctx, &[], op)
            })
            .unwrap_err();
            assert!(err.log.contains("is not allowed to receive funds"));
            assert_eq!(store::get_fee_pool(ctx)?, coins("0.75"));
            assert_eq!(store::get_commission(ctx, &operator)?, coins(earned));
            assert!(ctx.events.events().is_empty());

            Hooks.after_validator_removed(ctx, &[], &operator)?;
            assert_eq!(store::get_fee_pool(ctx)?, coins("4"));
            assert!(
                ctx.get(STORE_KEY, &store::commission_key(&operator))?
                    .is_none()
            );
            assert!(
                ctx.get(STORE_KEY, &store::outstanding_key(&operator))?
                    .is_none()
            );
            let events = ctx.events.events();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].r#type, "withdraw_addr_redirected");
            assert_eq!(events[0].attributes[1].key, "withdraw_address");
            assert_eq!(events[0].attributes[1].value, "community_pool");
        }
        Ok(())
    }

    #[test]
    fn validator_commission_checks_blocked_destinations_only_for_whole_coins() -> Result<()> {
        use sdk::dec_coins::DecCoin;

        crate::configure_shared_crates()?;
        sdk::version::set_app_version(crate::SHARED_MODULE_RULES);
        let mut stores = MultiStore::new();
        stores.mount(STORE_KEY, Kind::Iavl)?;
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        let operator = [4; 20];
        let to = x_auth::module_address("bonded_tokens_pool");
        assert!(x_bank::is_blocked(&to));
        store::set_withdraw_addr(ctx, &operator, &to)?;
        let msg = MsgWithdrawValidatorCommission {
            validator_address: x_staking::addr::val_to_string(&operator)?,
        };
        let coins = |text| {
            DecCoins(vec![DecCoin::new(
                "uatom",
                LegacyDec::from_str_go(text).unwrap(),
            )])
        };
        store::set_outstanding(ctx, &operator, &coins("3.25"))?;
        store::set_commission(ctx, &operator, &coins("0.25"))?;
        let empty = withdraw_validator_commission(ctx, &msg)?;
        assert!(empty.amount.is_empty());
        assert_eq!(store::get_commission(ctx, &operator)?, coins("0.25"));

        store::set_commission(ctx, &operator, &coins("2.25"))?;
        let err = withdraw_validator_commission(ctx, &msg).unwrap_err();
        assert!(err.log.contains("is not allowed to receive funds"));
        assert_eq!(store::get_commission(ctx, &operator)?, coins("0.25"));
        assert_eq!(store::get_outstanding(ctx, &operator)?, coins("1.25"));
        Ok(())
    }

    #[test]
    fn empty_reward_avoids_bank_and_community_pool_lookups() -> Result<()> {
        crate::configure_shared_crates()?;
        sdk::version::set_app_version(crate::SHARED_MODULE_RULES);
        let mut stores = MultiStore::new();
        stores.mount(STORE_KEY, Kind::Iavl)?;
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        let operator = [4; 20];
        let none = DecCoins::new();
        let paid = pay_reward(
            ctx,
            &operator,
            Trigger::Explicit,
            &none,
            &none,
            Some(&[2; 20]),
        )?;
        assert!(paid.is_empty());
        assert!(
            ctx.get(STORE_KEY, &store::outstanding_key(&operator))?
                .is_some()
        );
        assert!(store::get_fee_pool(ctx).is_err());
        Ok(())
    }

    #[test]
    fn reward_history_is_required_inside_the_gaia_keeper() -> Result<()> {
        crate::configure_shared_crates()?;
        sdk::version::set_app_version(crate::SHARED_MODULE_RULES);
        let mut stores = MultiStore::new();
        stores.mount(STORE_KEY, Kind::Iavl)?;
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        assert_eq!(ctx.sdk_version(), crate::SDK_VERSION);
        let val = [3; 20];

        // The public read is permissive. Only internal calculations
        // distinguish an absent key from an encoded empty record.
        let empty = store::get_historical(ctx, &val, 17)?;
        assert_eq!(empty.reference_count, 0);
        assert!(empty.cumulative_reward_ratio.is_empty());
        let missing = keeper::increment_reference_count(ctx, &val, 17).unwrap_err();
        assert_eq!(missing.codespace, "distribution");
        assert_eq!(missing.code, 6);
        assert!(missing.log.contains("cosmosvaloper1"));
        assert!(missing.log.contains("period 17"));
        assert!(
            ctx.get(STORE_KEY, &store::historical_key(&val, 17))?
                .is_none()
        );

        store::set_historical(ctx, &val, 17, &empty)?;
        keeper::increment_reference_count(ctx, &val, 17)?;
        assert_eq!(store::get_historical(ctx, &val, 17)?.reference_count, 1);
        keeper::decrement_reference_count(ctx, &val, 17)?;
        assert!(
            ctx.get(STORE_KEY, &store::historical_key(&val, 17))?
                .is_none()
        );
        let missing = keeper::decrement_reference_count(ctx, &val, 17).unwrap_err();
        assert_eq!(missing.code, 6);
        assert!(!missing.is_panic());
        Ok(())
    }

    #[test]
    fn gaia_checks_reference_count_after_increment() -> Result<()> {
        crate::configure_shared_crates()?;
        sdk::version::set_app_version(crate::SHARED_MODULE_RULES);
        let mut stores = MultiStore::new();
        stores.mount(STORE_KEY, Kind::Iavl)?;
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        let val = [3; 20];
        let mut record = store::get_historical(ctx, &val, 24)?;
        record.reference_count = 1;
        store::set_historical(ctx, &val, 24, &record)?;
        keeper::increment_reference_count(ctx, &val, 24)?;
        assert_eq!(store::get_historical(ctx, &val, 24)?.reference_count, 2);
        let failure = keeper::increment_reference_count(ctx, &val, 24).unwrap_err();
        assert!(failure.is_panic());
        assert!(
            failure
                .log
                .contains("reference count should never exceed 2")
        );
        assert_eq!(store::get_historical(ctx, &val, 24)?.reference_count, 2);

        // SDK v0.53.9 increments a uint32 before it checks the bound.
        record.reference_count = u32::MAX;
        store::set_historical(ctx, &val, 25, &record)?;
        keeper::increment_reference_count(ctx, &val, 25)?;
        assert!(
            ctx.get(STORE_KEY, &store::historical_key(&val, 25))?
                .is_some()
        );
        assert_eq!(store::get_historical(ctx, &val, 25)?.reference_count, 0);
        Ok(())
    }
}
