//! Gaia's x/slashing begin blocker. The shared SDK supplies the window
//! cursor, key layout and bitmap codec. Gaia owns the events and penalties.

use cosmos_sdk_slashing::{Chunk, MissedBlocks, SigningWindow, VoteUpdate};
use sdk::error::sdk as errors;
use sdk::event::event;
use sdk::{Context, Result};
use x_slashing::STORE_KEY;
use x_staking::addr::cons_to_string;

const MISSED: MissedBlocks = MissedBlocks::for_sdk(crate::SDK_VERSION);

pub(crate) fn begin_block(ctx: &mut Context<'_>) -> Result<()> {
    for vote in ctx.vote_infos.clone() {
        let validator = vote.validator.unwrap_or_default();
        let missed = vote.block_id_flag == x_slashing::BLOCK_ID_FLAG_ABSENT;
        handle_signature(ctx, &validator.address, validator.power, missed)?;
    }
    Ok(())
}

/// `HandleValidatorSignature`.
fn handle_signature(ctx: &mut Context<'_>, address: &[u8], power: i64, missed: bool) -> Result<()> {
    if is_jailed(ctx, address)? {
        return Ok(());
    }
    let mut info = x_slashing::get_signing_info(ctx, address)?
        .ok_or_else(x_slashing::errors::no_signing_info_found)?;
    let params = x_slashing::get_params(ctx)?;
    let window = params.signed_blocks_window;
    let vote = MISSED
        .position(
            window,
            ctx.header.height,
            info.start_height,
            info.index_offset,
        )
        .ok_or_else(|| errors::logic("the window of signed blocks is empty"))?;
    let update = set_missed(ctx, address, vote.index, info.missed_blocks_counter, missed)?;
    info.record_vote(vote, update);

    let name = cons_to_string(address)?;
    let height = ctx.header.height;
    if missed {
        ctx.events.emit(event(
            "liveness",
            [
                ("address", name.clone()),
                ("missed_blocks", info.missed_blocks_counter.to_string()),
                ("height", height.to_string()),
            ],
        ));
    }

    let signing = SigningWindow {
        start_height: info.start_height,
        size: window,
        min_signed: params.min_signed_per_window_blocks()?,
    };
    if let Some(distribution_height) =
        signing.distribution_height(height, info.missed_blocks_counter)
    {
        let fraction = &params.slash_fraction_downtime;
        let burned = x_staking::slash(ctx, address, distribution_height, power, fraction)?;
        ctx.events.emit(event(
            "slash",
            [
                ("address", name.clone()),
                ("power", power.to_string()),
                ("reason", "missing_signature".to_owned()),
                ("jailed", name),
                ("burned_coins", burned.to_string()),
            ],
        ));
        x_staking::jail(ctx, address)?;
        let until = sdk::time::add_duration(&ctx.header.time, &params.downtime_jail_duration);
        info.after_downtime(MISSED, until);
        let mut chunks = ctx.prefix_iter(STORE_KEY, &bitmap_key(address)?)?;
        while let Some((key, _)) = chunks.next(ctx)? {
            ctx.delete(STORE_KEY, &key)?;
        }
    }
    x_slashing::set_signing_info(ctx, address, &info)
}

fn is_jailed(ctx: &mut Context<'_>, address: &[u8]) -> Result<bool> {
    x_staking::store::get_validator_by_cons_addr(ctx, address)?
        .map(|validator| validator.jailed)
        .ok_or_else(x_staking::errors::no_validator_found)
}

/// `ValidatorMissedBlockBitmapPrefixKey`.
fn bitmap_key(address: &[u8]) -> Result<Vec<u8>> {
    MISSED
        .validator_prefix(address)
        .map_err(|e| errors::logic(e.to_string()))
}

/// Record the vote, writing only when it differs from the previous window.
fn set_missed(
    ctx: &mut Context<'_>,
    address: &[u8],
    index: i64,
    counter: i64,
    missed: bool,
) -> Result<VoteUpdate> {
    let key = MISSED
        .key(address, index)
        .map_err(|e| errors::logic(e.to_string()))?;
    let stored = ctx.get(STORE_KEY, &key)?;
    let mut chunk = stored
        .as_deref()
        .map(Chunk::from_fixed)
        .transpose()
        .map_err(|e| errors::logic(e.to_string()))?
        .unwrap_or_default();
    let update = MISSED
        .record_bitmap(&mut chunk, index, counter, missed)
        .map_err(|e| errors::logic(e.to_string()))?;
    if update.write_vote {
        ctx.set(STORE_KEY, key, chunk.encode())?;
    }
    Ok(update)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use celestia_core_proto::abci::{Validator, VoteInfo};
    use celestia_proto::cosmos::staking::v1beta1::MsgDelegate;
    use math::LegacyDec;
    use protobuf_wkt::Duration;
    use sdk::coins::Coin;

    use super::*;
    use crate::liquid::tests::{context, delegate, stores};

    const SIGNED: i32 = 2;
    const DELEGATOR: [u8; 20] = [1; 20];

    fn missed_chunks(ctx: &mut Context<'_>, address: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut chunks = ctx
            .prefix_iter(STORE_KEY, &bitmap_key(address).unwrap())
            .unwrap();
        let mut found = vec![];
        while let Some(chunk) = chunks.next(ctx).unwrap() {
            found.push(chunk);
        }
        found
    }

    /// Gaia's own begin blocker and the shared keeper hooks see the same
    /// keys on all workers, independent of the app version in the header.
    #[test]
    fn keeper_hooks_use_the_upstream_layout() {
        crate::configure_shared_crates().unwrap();
        let address = [9; 20];
        assert_eq!(sdk::version::sdk_version(1), crate::SDK_VERSION);
        assert_eq!(
            x_slashing::missed_bitmap_key(&address, 1),
            MISSED.key(&address, 1025).unwrap()
        );
        let worker = std::thread::spawn(|| sdk::version::sdk_version(9));
        assert_eq!(worker.join().unwrap(), crate::SDK_VERSION);
    }

    #[test]
    fn stores_missed_blocks_as_go_does() {
        let stores = &mut stores();
        let ctx = &mut context(stores);
        let address = [9; 20];
        let at = 1024 + 65;
        let signed = set_missed(ctx, &address, at, 0, false).unwrap();
        assert!(!signed.write_vote);
        assert!(signed.write_signing_info);
        assert_eq!(signed.counter, 0);
        assert!(missed_chunks(ctx, &address).is_empty());

        let missed = set_missed(ctx, &address, at, signed.counter, true).unwrap();
        assert!(missed.write_vote);
        assert_eq!(missed.counter, 1);
        let repeated = set_missed(ctx, &address, at, missed.counter, true).unwrap();
        assert!(!repeated.write_vote);
        assert_eq!(repeated.counter, 1);
        // `[0x02, length, address, chunk 1]`, with bit 1 of the second word.
        let key = [&[2, 20], &address[..], &[1, 0, 0, 0, 0, 0, 0, 0]].concat();
        let mut chunk = vec![0; 136];
        chunk[6] = 4;
        chunk[8 + 15] = 2;
        assert_eq!(missed_chunks(ctx, &address), [(key.clone(), chunk.clone())]);

        // A cleared chunk is not deleted.
        let cleared = set_missed(ctx, &address, at, repeated.counter, false).unwrap();
        assert!(cleared.write_vote);
        assert_eq!(cleared.counter, 0);
        chunk[8 + 15] = 0;
        assert_eq!(missed_chunks(ctx, &address), [(key, chunk)]);
    }

    fn bonded_validator(ctx: &mut Context<'_>, window: i64, required_percent: i64) -> Vec<u8> {
        // Enough for a voting power of 1.
        let stake = 1_000_000;
        let operator = delegate(ctx);
        x_bank::set_balance(ctx, &DELEGATOR, &Coin::new("uatom", stake)).unwrap();
        let message = MsgDelegate {
            delegator_address: x_auth::bech32(&DELEGATOR).unwrap(),
            validator_address: operator,
            amount: Some(Coin::new("uatom", stake).to_proto()),
        };
        x_staking::handle_delegate(ctx, &message).unwrap();
        let mut staking = x_staking::store::get_params(ctx).unwrap();
        staking.max_validators = 1;
        x_staking::store::set_params(ctx, &staking).unwrap();
        x_staking::end_block(ctx).unwrap();
        let key = x_staking::addr::PubKey::Ed25519(vec![7; 32]);
        let address = key.address().unwrap();
        let percent = |n: i64| LegacyDec::from_int_with_prec(&n.into(), 2).unwrap();
        let params = x_slashing::Params {
            signed_blocks_window: window,
            min_signed_per_window: percent(required_percent),
            downtime_jail_duration: Duration {
                seconds: 600,
                nanos: 0,
            },
            slash_fraction_double_sign: percent(5),
            slash_fraction_downtime: percent(1),
        };
        x_slashing::set_params(ctx, &params).unwrap();

        address.to_vec()
    }

    #[test]
    fn downtime_uses_go_height_arithmetic() {
        let stores = &mut stores();
        let ctx = &mut context(stores);
        let address = bonded_validator(ctx, i64::MAX, 100);
        // Go's int64 minimum height wraps. The first miss exceeds the
        // allowance for a validator required to sign every block.
        ctx.header.height = 11;
        handle_signature(ctx, &address, 1, true).unwrap();
        assert!(is_jailed(ctx, &address).unwrap());
        assert!(missed_chunks(ctx, &address).is_empty());
    }

    /// The v0.53 keeper compares the decoded integer before emitting an update.
    #[test]
    fn last_power_uses_the_numeric_value() {
        let stores = &mut stores();
        let ctx = &mut context(stores);
        let address = bonded_validator(ctx, 4, 50);
        let validator = x_staking::store::get_validator_by_cons_addr(ctx, &address)
            .unwrap()
            .unwrap();
        let key = x_staking::keys::last_validator_power(&validator.operator().unwrap());
        let store = x_staking::STORE_KEY;
        let mut previous = ctx.get(store, &key).unwrap().unwrap();
        assert_eq!(previous, [8, 1]);
        previous.extend([0x10, 1]);
        ctx.set(store, key.clone(), previous.clone()).unwrap();

        ctx.header.height += 1;
        assert_eq!(ctx.sdk_version(), crate::SDK_VERSION);
        assert!(x_staking::end_block(ctx).unwrap().is_empty());
        assert_eq!(ctx.get(store, &key).unwrap(), Some(previous));
    }

    // BeginBlock advances the same cursor after the staking hook updates
    // the bond height. Existing misses and the bitmap survive the hook.
    #[test]
    fn rebond_keeps_the_vote_cursor_and_bitmap() {
        use x_staking::StakingHooks as _;

        let stores = &mut stores();
        let ctx = &mut context(stores);
        let address = bonded_validator(ctx, 4, 50);
        ctx.header.height = 11;
        handle_signature(ctx, &address, 1, true).unwrap();
        let chunks = missed_chunks(ctx, &address);
        assert_eq!(chunks.len(), 1);
        let mut info = x_slashing::get_signing_info(ctx, &address)
            .unwrap()
            .unwrap();
        assert_eq!(info.index_offset, 1);
        assert_eq!(info.missed_blocks_counter, 1);

        ctx.header.height = 25;
        let val = x_staking::store::get_validator_by_cons_addr(ctx, &address)
            .unwrap()
            .unwrap();
        x_slashing::Hooks
            .after_validator_bonded(ctx, &address, &val.operator().unwrap())
            .unwrap();
        info.start_height = 25;
        assert_eq!(
            x_slashing::get_signing_info(ctx, &address)
                .unwrap()
                .unwrap(),
            info
        );
        ctx.header.height = 26;
        handle_signature(ctx, &address, 1, false).unwrap();
        info.index_offset = 2;
        assert_eq!(
            x_slashing::get_signing_info(ctx, &address)
                .unwrap()
                .unwrap(),
            info
        );
        assert_eq!(missed_chunks(ctx, &address), chunks);
    }

    // A 50% threshold requires two signatures out of five and four out
    // of seven. Both windows allow exactly three misses. The jail time
    // also crosses the second boundary by adding one nanosecond.
    #[test]
    fn odd_windows_jail_on_the_fourth_miss() {
        for window in [5, 7] {
            let stores = &mut stores();
            let ctx = &mut context(stores);
            let address = bonded_validator(ctx, window, 50);
            let mut params = x_slashing::get_params(ctx).unwrap();
            params.downtime_jail_duration.nanos = 1;
            x_slashing::set_params(ctx, &params).unwrap();
            ctx.header.time.nanos = 999_999_999;
            for vote in 1..=window + 2 {
                ctx.header.height = 10 + vote;
                let absent = (window - 2..=window).contains(&vote) || vote == window + 2;
                handle_signature(ctx, &address, 1, absent).unwrap();
                assert_eq!(is_jailed(ctx, &address).unwrap(), vote == window + 2);
            }
            let info = x_slashing::get_signing_info(ctx, &address)
                .unwrap()
                .unwrap();
            assert_eq!(info.jailed_until.seconds, 701);
            assert_eq!(info.jailed_until.nanos, 0);
            assert_eq!(info.missed_blocks_counter, 0);
            assert_eq!(info.index_offset, 0);
            assert!(missed_chunks(ctx, &address).is_empty());
        }
    }

    #[test]
    fn jails_a_validator_that_misses_too_many_blocks() {
        let stores = &mut stores();
        let ctx = &mut context(stores);
        let address = bonded_validator(ctx, 4, 50);
        // Bonded at height 10, with a window of 4 blocks of which 2 may be missed.
        let mut vote = |height, block_id_flag| {
            ctx.header.height = height;
            ctx.vote_infos = vec![VoteInfo {
                validator: Some(Validator {
                    address: address.clone(),
                    power: 1,
                }),
                block_id_flag,
            }];
            begin_block(ctx).unwrap();
            let info = x_slashing::get_signing_info(ctx, &address)
                .unwrap()
                .unwrap();
            let jailed = is_jailed(ctx, &address).unwrap();
            (info.missed_blocks_counter, info.index_offset, jailed)
        };
        let absent = x_slashing::BLOCK_ID_FLAG_ABSENT;
        assert_eq!(vote(11, absent), (1, 1, false));
        assert_eq!(vote(12, absent), (2, 2, false));
        assert_eq!(vote(13, SIGNED), (2, 3, false));
        assert_eq!(vote(14, SIGNED), (2, 4, false));
        // Signing where a miss was recorded clears it.
        assert_eq!(vote(15, SIGNED), (1, 5, false));
        assert_eq!(vote(16, absent), (1, 6, false));
        assert_eq!(vote(17, absent), (2, 7, false));
        assert_eq!(vote(18, absent), (0, 0, true));
        assert!(missed_chunks(ctx, &address).is_empty());
        let info = x_slashing::get_signing_info(ctx, &address)
            .unwrap()
            .unwrap();
        assert_eq!(info.jailed_until.seconds, 100 + 600);
        let events = ctx.events.take();
        assert_eq!(events.iter().filter(|e| e.r#type == "slash").count(), 1);
    }
}
