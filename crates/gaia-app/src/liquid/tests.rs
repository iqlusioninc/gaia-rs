use celestia_proto::cosmos::bank::v1beta1::Params as BankParams;
use celestia_proto::cosmos::base::v1beta1::Coin as ProtoCoin;
use celestia_proto::cosmos::vesting::v1beta1::{BaseVestingAccount, ContinuousVestingAccount};
use math::Int;
use protobuf_wkt::Timestamp;
use sdk::coins::Coin;
use sdk::dec_coins::DecCoins;
use sdk::store::{Kind, MultiStore};
use sdk::{ExecMode, Header};
use x_auth::Account;
use x_staking::types::Params as StakingParams;

use super::messages::*;
use super::*;

const OWNER: [u8; 20] = [1; 20];
const OTHER: [u8; 20] = [2; 20];
const OPERATOR: [u8; 20] = [3; 20];

pub(crate) fn stores() -> MultiStore {
    crate::configure_shared_crates().unwrap();
    sdk::version::set_app_version(12);
    crate::install_staking_hooks();
    let mut stores = MultiStore::new();
    for store in [
        STORE,
        x_auth::STORE_KEY,
        x_bank::STORE_KEY,
        x_staking::STORE_KEY,
        x_distribution::STORE_KEY,
        x_slashing::STORE_KEY,
        x_gov::STORE_KEY,
    ] {
        stores.mount(store, Kind::Iavl).unwrap();
    }
    stores
}

pub(crate) fn context(stores: &mut MultiStore) -> Context<'_> {
    let header = Header {
        height: 10,
        time: time(100),
        ..Header::default()
    };
    Context::new(stores, header, ExecMode::Finalize)
}

fn time(seconds: i64) -> Timestamp {
    Timestamp { seconds, nanos: 0 }
}

fn bech32(address: &[u8]) -> String {
    x_auth::bech32(address).unwrap()
}

#[test]
fn removes_locks_that_expire_by_the_block_time() {
    let stores = &mut stores();
    let ctx = &mut context(stores);
    for seconds in [99, 100, 101] {
        let address = [u8::try_from(seconds).unwrap(); 20];
        lock::set(ctx, &address, &time(seconds)).unwrap();
        let pending = PendingAuthorizations {
            addresses: vec![bech32(&address)],
        };
        let queue = sdk::time::format_time_bytes(&time(seconds));
        let queue = codec::key(&[UNLOCK_QUEUE, &queue]);
        ctx.set(STORE, queue, pending.encode_to_vec()).unwrap();
    }
    begin_block(ctx).unwrap();
    let left = ctx
        .iterator(STORE, None, None)
        .unwrap()
        .into_items()
        .unwrap();
    assert_eq!(left.len(), 2);
    assert_eq!(left[0].0, address_key(LOCK, &[101; 20]));
}

#[test]
fn locks_and_unlocks_an_account() {
    let stores = &mut stores();
    let ctx = &mut context(stores);
    x_staking::store::set_params(ctx, &staking_params()).unwrap();
    let disable_owner = MsgDisableTokenizeShares {
        delegator_address: bech32(&OWNER),
    };
    let enable_owner = MsgEnableTokenizeShares {
        delegator_address: bech32(&OWNER),
    };
    assert_eq!(enable(ctx, &enable_owner).unwrap_err().code, 115);
    disable(ctx, &disable_owner).unwrap();
    assert_eq!(disable(ctx, &disable_owner).unwrap_err().code, 116);

    let expires = enable(ctx, &enable_owner).unwrap().completion_time.unwrap();
    assert_eq!(expires, time(100 + 50));
    assert_eq!(enable(ctx, &enable_owner).unwrap_err().code, 115);
    // Locked again, it does not expire any more.
    disable(ctx, &disable_owner).unwrap();
    ctx.header.time = expires;
    begin_block(ctx).unwrap();
    assert_eq!(lock::get(ctx, &OWNER).unwrap(), Lock::Locked);

    let expires = enable(ctx, &enable_owner).unwrap().completion_time.unwrap();
    ctx.header.time = expires;
    begin_block(ctx).unwrap();
    assert_eq!(lock::get(ctx, &OWNER).unwrap(), Lock::Unlocked);
}

fn staking_params() -> StakingParams {
    StakingParams {
        unbonding_time: protobuf_wkt::Duration {
            seconds: 50,
            nanos: 0,
        },
        bond_denom: "uatom".into(),
        max_entries: 7,
        ..StakingParams::default()
    }
}

fn coin(denom: &str, amount: u64) -> Option<ProtoCoin> {
    Some(Coin::new(denom, amount).to_proto())
}

fn balance(ctx: &mut Context<'_>, address: &[u8], denom: &str) -> Int {
    x_bank::get_balance(ctx, address, denom).unwrap().amount
}

fn delegated(ctx: &mut Context<'_>, delegator: &[u8]) -> Option<LegacyDec> {
    x_staking::store::get_delegation(ctx, delegator, &OPERATOR)
        .unwrap()
        .map(|delegation| delegation.shares)
}

fn create_validator(ctx: &mut Context<'_>, address: &[u8], seed: u8) -> String {
    let operator = x_staking::addr::val_to_string(address).unwrap();
    let rate = |percent: i64| LegacyDec::from_int_with_prec(&Int::from(percent), 2);
    let rate = |percent| String::from_utf8(rate(percent).unwrap().marshal()).unwrap();
    let key = celestia_proto::cosmos::crypto::ed25519::PubKey {
        key: vec![seed; 32],
    };
    let create = celestia_proto::cosmos::staking::v1beta1::MsgCreateValidator {
        description: Some(celestia_proto::cosmos::staking::v1beta1::Description {
            moniker: "validator".into(),
            ..Default::default()
        }),
        commission: Some(celestia_proto::cosmos::staking::v1beta1::CommissionRates {
            rate: rate(5),
            max_rate: rate(20),
            max_change_rate: rate(1),
        }),
        min_self_delegation: "1".into(),
        validator_address: operator.clone(),
        pubkey: Some(celestia_proto::Any {
            type_url: "/cosmos.crypto.ed25519.PubKey".into(),
            value: key.encode_to_vec(),
        }),
        value: coin("uatom", 1_000),
        ..Default::default()
    };
    x_staking::handle_create_validator(ctx, &create).unwrap();
    operator
}

/// SDK v0.53.9 completes immediately when the last self-delegation
/// removes an unbonded source validator.
#[test]
fn final_redelegation_needs_no_entry_after_validator_removal() {
    let stores = &mut stores();
    let ctx = &mut context(stores);
    let target = delegate(ctx);
    let source = create_validator(ctx, &OTHER, 8);
    let msg = celestia_proto::cosmos::staking::v1beta1::MsgBeginRedelegate {
        delegator_address: bech32(&OTHER),
        validator_src_address: source,
        validator_dst_address: target,
        amount: coin("uatom", 1_000),
    };
    let response = x_staking::handle_begin_redelegate(ctx, &msg).unwrap();
    assert_eq!(response.completion_time, Some(sdk::time::go_zero()));
    assert!(
        x_staking::store::get_validator(ctx, &OTHER)
            .unwrap()
            .is_none()
    );
    assert!(
        x_staking::store::get_red(ctx, &OTHER, &OTHER, &OPERATOR)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        delegated(ctx, &OTHER),
        Some(LegacyDec::from_int_with_prec(&Int::from(1_000u64), 0).unwrap())
    );
}

/// A validator, to which `OWNER` delegated 1000uatom.
pub(crate) fn delegate(ctx: &mut Context<'_>) -> String {
    let params = BankParams {
        default_send_enabled: true,
        ..BankParams::default()
    };
    x_bank::set_params(ctx, params).unwrap();
    x_staking::store::set_params(ctx, &staking_params()).unwrap();
    x_distribution::store::set_fee_pool(ctx, &DecCoins::default()).unwrap();
    for address in [&OWNER, &OTHER, &OPERATOR] {
        x_bank::set_balance(ctx, address, &Coin::new("uatom", 5_000)).unwrap();
        let account = x_auth::new_account_with_address(ctx, address).unwrap();
        x_auth::set_account(ctx, &account).unwrap();
    }
    // The liquid part of all stake is a part of this.
    let pool = x_auth::module_address(x_staking::BONDED_POOL);
    x_bank::set_balance(ctx, &pool, &Coin::new("uatom", 10_000)).unwrap();
    x_bank::set_supply(ctx, &Coin::new("uatom", 25_000)).unwrap();

    let operator = create_validator(ctx, &OPERATOR, 7);
    let delegate = celestia_proto::cosmos::staking::v1beta1::MsgDelegate {
        delegator_address: bech32(&OWNER),
        validator_address: operator.clone(),
        amount: coin("uatom", 1_000),
    };
    x_staking::handle_delegate(ctx, &delegate).unwrap();
    operator
}

fn tokenize_message(operator: &str, amount: u64) -> MsgTokenizeShares {
    MsgTokenizeShares {
        delegator_address: bech32(&OWNER),
        validator_address: operator.into(),
        amount: coin("uatom", amount),
        tokenized_share_owner: bech32(&OWNER),
    }
}

#[test]
fn tokenizes_and_redeems_a_delegation() {
    let stores = &mut stores();
    let ctx = &mut context(stores);
    let operator = delegate(ctx);
    let denom = format!("{operator}/1");

    let response = tokenize(ctx, &tokenize_message(&operator, 600)).unwrap();
    assert_eq!(response.amount, coin(&denom, 600));
    let record = records::must_get(ctx, 1).unwrap();
    let account = record.account();
    assert_eq!(balance(ctx, &OWNER, &denom), int(600));
    assert_eq!(delegated(ctx, &OWNER), Some(int(400).to_legacy_dec()));
    assert_eq!(delegated(ctx, &account), Some(int(600).to_legacy_dec()));
    assert_eq!(cap::total(ctx).unwrap(), int(600));

    // The rewards go to the record's owner, the shares to who has the tokens.
    let transfer = MsgTransferTokenizeShareRecord {
        tokenize_share_record_id: 1,
        sender: bech32(&OWNER),
        new_owner: bech32(&OTHER),
    };
    transfer_record(ctx, &transfer).unwrap();
    assert_eq!(transfer_record(ctx, &transfer).unwrap_err().code, 104);
    assert_eq!(records::by_owner(ctx, &OWNER).unwrap(), []);
    x_bank::set_balance(ctx, &account, &Coin::new("uatom", 9)).unwrap();
    let withdrawal = |owner: &[u8]| MsgWithdrawTokenizeShareRecordReward {
        owner_address: bech32(owner),
        record_id: 1,
    };
    assert_eq!(withdraw(ctx, &withdrawal(&OWNER)).unwrap_err().code, 104);
    withdraw(ctx, &withdrawal(&OTHER)).unwrap();
    assert_eq!(balance(ctx, &OTHER, "uatom"), int(5_009));
    x_bank::set_balance(ctx, &account, &Coin::new("uatom", 9)).unwrap();
    withdraw_all(
        ctx,
        &MsgWithdrawAllTokenizeShareRecordReward {
            owner_address: bech32(&OTHER),
        },
    )
    .unwrap();
    assert_eq!(balance(ctx, &OTHER, "uatom"), int(5_018));

    let redemption = |amount| MsgRedeemTokensForShares {
        delegator_address: bech32(&OWNER),
        amount: coin(&denom, amount),
    };
    assert_eq!(redeem(ctx, &redemption(601)).unwrap_err().code, 101);
    redeem(ctx, &redemption(100)).unwrap();
    assert_eq!(cap::total(ctx).unwrap(), int(500));
    assert_eq!(records::by_owner(ctx, &OTHER).unwrap().len(), 1);

    // The last of them takes the record with it, and pays what it still has.
    x_bank::set_balance(ctx, &account, &Coin::new("uatom", 9)).unwrap();
    redeem(ctx, &redemption(500)).unwrap();
    assert_eq!(balance(ctx, &OTHER, "uatom"), int(5_027));
    assert_eq!(delegated(ctx, &OWNER), Some(int(1_000).to_legacy_dec()));
    assert_eq!(delegated(ctx, &account), None);
    assert_eq!(cap::total(ctx).unwrap(), Int::zero());
    assert_eq!(x_bank::get_supply(ctx, &denom).unwrap().amount, Int::zero());
    assert_eq!(records::get(ctx, 1).unwrap(), None);
    assert_eq!(records::by_owner(ctx, &OTHER).unwrap(), []);
    assert!(records::by_denom(ctx, &denom).is_err());
}

#[test]
fn limits_what_can_be_tokenized() {
    let stores = &mut stores();
    let ctx = &mut context(stores);
    let operator = delegate(ctx);
    let code = |ctx: &mut Context<'_>, amount| {
        let error = tokenize(ctx, &tokenize_message(&operator, amount)).unwrap_err();
        (error.codespace, error.code)
    };
    assert_eq!(code(ctx, 0), ("sdk", 18));
    // More than is delegated.
    assert_eq!(code(ctx, 1_001), ("sdk", 18));

    let percent = |percent: i64| {
        let part = LegacyDec::from_int_with_prec(&Int::from(percent), 2);
        part.unwrap().marshal()
    };
    let set_caps = |ctx: &mut Context<'_>, global, validator| {
        let params = cap::Params {
            global_liquid_staking_cap: percent(global),
            validator_liquid_staking_cap: percent(validator),
        };
        ctx.set(STORE, vec![0x51], params.encode_to_vec()).unwrap();
    };
    // 500 are 5% of all stake and 25% of the validator's.
    set_caps(ctx, 4, 100);
    assert_eq!(code(ctx, 500), (STORE, 111));
    set_caps(ctx, 5, 24);
    assert_eq!(code(ctx, 500), (STORE, 112));

    set_caps(ctx, 5, 25);
    lock::set(ctx, &OWNER, &sdk::time::go_zero()).unwrap();
    assert_eq!(code(ctx, 500), (STORE, 113));
    ctx.delete(STORE, &address_key(LOCK, &OWNER)).unwrap();
    // The failures above, without a transaction to undo them, may have counted.
    cap::set_total(ctx, &Int::zero()).unwrap();
    tokenize(ctx, &tokenize_message(&operator, 500)).unwrap();
}

/// The validator has lost a quarter of its stake. The owner's 1,000
/// shares now represent 750 tokens. The record takes over exactly those shares.
#[test]
fn tokenization_redeems_at_the_current_validator_rate() {
    let stores = &mut stores();
    let ctx = &mut context(stores);
    let operator = delegate(ctx);
    let mut validator = x_staking::store::get_validator(ctx, &OPERATOR)
        .unwrap()
        .unwrap();
    validator.tokens = int(1_500);
    x_staking::store::set_validator(ctx, &validator).unwrap();

    let err = tokenize(ctx, &tokenize_message(&operator, 751)).unwrap_err();
    assert_eq!((err.codespace, err.code), ("sdk", 18));
    assert_eq!(delegated(ctx, &OWNER), Some(int(1_000).to_legacy_dec()));
    let result = tokenize(ctx, &tokenize_message(&operator, 750)).unwrap();
    let record = records::must_get(ctx, 1).unwrap();
    assert_eq!(result.amount, coin(&record.denom(), 1_000));
    assert_eq!(delegated(ctx, &OWNER), None);
    assert_eq!(
        delegated(ctx, &record.account()),
        Some(int(1_000).to_legacy_dec())
    );
    assert_eq!(cap::total(ctx).unwrap(), int(750));
}

/// Half of the 1000uatom has vested. Of the 800uatom that were delegated while
/// vesting, 300 are therefore free, besides the 100 that were free before.
#[test]
fn tokenizes_only_what_has_vested() {
    let stores = &mut stores();
    let ctx = &mut context(stores);
    let operator = delegate(ctx);
    let account = x_auth::get_account(ctx, &OWNER).unwrap().unwrap();
    let base = account.base().unwrap().clone();
    let coins = |amount| vec![Coin::new("uatom", amount).to_proto()];
    let account = ContinuousVestingAccount {
        base_vesting_account: Some(BaseVestingAccount {
            base_account: Some(base),
            original_vesting: coins(1_000),
            delegated_free: coins(100),
            delegated_vesting: coins(800),
            end_time: 150,
        }),
        start_time: 50,
    };
    // A distribution reward does not extend a Gaia vesting schedule.
    assert_eq!(ctx.sdk_version(), crate::SDK_VERSION);
    let mut account = Account::ContinuousVesting(account);
    x_auth::vesting::update_schedule_for(
        ctx.sdk_version(),
        &mut account,
        &ctx.header.time,
        &sdk::coins::Coins(vec![Coin::new("uatom", 200)]),
    )
    .unwrap();
    x_auth::set_account(ctx, &account).unwrap();
    let error = tokenize(ctx, &tokenize_message(&operator, 401)).unwrap_err();
    assert_eq!((error.codespace, error.code), (STORE, 105));
    tokenize(ctx, &tokenize_message(&operator, 400)).unwrap();
}

/// From mainnet, at height 34396055.
#[test]
fn derives_a_record_s_account_and_denom() {
    let stores = &mut stores();
    let ctx = &mut context(stores);
    ctx.set(STORE, vec![4], 158_742_u64.to_be_bytes().to_vec())
        .unwrap();
    let validator = "cosmosvaloper1n229vhepft6wnkt5tjpwmxdmcnfz55jv3vp77d";
    let record = records::TokenizeShareRecord::next(ctx, "", validator).unwrap();
    assert_eq!(record.denom(), format!("{validator}/158743"));
    assert_eq!(
        bech32(&record.account()),
        "cosmos1anxmrm24u5m5hhs4ak0wxy4pynmyw96kx3jecdzuvjtt2kyfjh2qwyv37c"
    );
}

fn int(value: i64) -> Int {
    Int::from(value)
}

// Unbonding the owner's remaining shares must leave the tokenized
// delegation and its liquid cap intact, even after a partial cancellation.
#[test]
fn same_block_unbondings_leave_liquid_shares_intact() {
    use celestia_proto::cosmos::staking::v1beta1::{MsgCancelUnbondingDelegation, MsgUndelegate};
    use x_staking::{STORE_KEY, keys, store};
    let stores = &mut stores();
    let ctx = &mut context(stores);
    let operator = delegate(ctx);
    tokenize(ctx, &tokenize_message(&operator, 600)).unwrap();
    let record = records::must_get(ctx, 1).unwrap();
    let liquid = record.account();
    for amount in [150, 250] {
        let msg = MsgUndelegate {
            delegator_address: bech32(&OWNER),
            validator_address: operator.clone(),
            amount: coin("uatom", amount),
        };
        if amount == 250 {
            // The limit applies before a possible merge. A rejected call
            // must leave the counter and share balance untouched.
            let limited = StakingParams {
                max_entries: 1,
                ..staking_params()
            };
            store::set_params(ctx, &limited).unwrap();
            let error =
                crate::distribution::strictly(ctx, &msg, x_staking::handle_undelegate).unwrap_err();
            assert_eq!((error.codespace, error.code), ("staking", 27));
            assert_eq!(delegated(ctx, &OWNER), Some(int(250).to_legacy_dec()));
            store::set_params(ctx, &staking_params()).unwrap();
        }
        let result =
            crate::distribution::strictly(ctx, &msg, x_staking::handle_undelegate).unwrap();
        assert_eq!(result.completion_time, Some(time(150)));
        assert_eq!(result.amount, msg.amount);
    }
    let ubd = store::get_ubd(ctx, &OWNER, &OPERATOR).unwrap().unwrap();
    assert_eq!(ubd.entries.len(), 1);
    assert_eq!(ubd.entries[0].balance, int(400));
    assert_eq!(ubd.entries[0].unbonding_id, 1);
    assert_eq!(delegated(ctx, &OWNER), None);
    let queued = store::get_ubd_queue_time_slice(ctx, &time(150)).unwrap();
    assert_eq!(queued.len(), 2);
    assert_eq!(queued[0], queued[1]);
    assert_eq!(
        ctx.get(STORE_KEY, keys::UNBONDING_ID).unwrap().unwrap(),
        2u64.to_be_bytes()
    );
    let index = ctx.get(STORE_KEY, &keys::unbonding_index(1)).unwrap();
    assert_eq!(index, Some(keys::ubd(&OWNER, &OPERATOR)));
    assert!(
        ctx.get(STORE_KEY, &keys::unbonding_index(2))
            .unwrap()
            .is_none()
    );

    let cancel = MsgCancelUnbondingDelegation {
        delegator_address: bech32(&OWNER),
        validator_address: operator,
        amount: coin("uatom", 125),
        creation_height: ctx.header.height,
    };
    crate::distribution::strictly(ctx, &cancel, x_staking::handle_cancel_unbonding_delegation)
        .unwrap();
    let ubd = store::get_ubd(ctx, &OWNER, &OPERATOR).unwrap().unwrap();
    assert_eq!(ubd.entries[0].initial_balance, int(275));
    assert_eq!(ubd.entries[0].balance, int(275));
    assert_eq!(delegated(ctx, &OWNER), Some(int(125).to_legacy_dec()));
    assert_eq!(delegated(ctx, &liquid), Some(int(600).to_legacy_dec()));
    assert_eq!(cap::total(ctx).unwrap(), int(600));
}
