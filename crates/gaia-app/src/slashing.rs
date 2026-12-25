//! `x/slashing`'s begin blocker. Celestia moved the bitmap of missed blocks to
//! another key, so the shared one does not find Gaia's.

use sdk::error::sdk as errors;
use sdk::event::event;
use sdk::{Context, Result};
use x_slashing::STORE_KEY;
use x_staking::addr::cons_to_string;

const MISSED_BLOCKS: u8 = 2;
/// Bits in a chunk of the bitmap.
const CHUNK_BITS: i64 = 1024;
/// A chunk is stored as its number of bits, then big-endian words of 64 bits.
const CHUNK_HEADER: usize = 8;
const CHUNK_LEN: usize = CHUNK_HEADER + 1024 / 8;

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
    let index = info
        .index_offset
        .checked_rem(window)
        .ok_or_else(|| errors::logic("the window of signed blocks is empty"))?;
    info.index_offset += 1;
    if set_missed(ctx, address, index, missed)? {
        info.missed_blocks_counter += if missed { 1 } else { -1 };
    }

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

    let max_missed = window - params.min_signed_per_window_blocks()?;
    if height > info.start_height + window && info.missed_blocks_counter > max_missed {
        // The stake that signed the last block is that of the block before.
        let fraction = &params.slash_fraction_downtime;
        let burned = x_staking::slash(ctx, address, height - 2, power, fraction)?;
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
        info.jailed_until =
            sdk::time::add_duration(&ctx.header.time, &params.downtime_jail_duration);
        info.missed_blocks_counter = 0;
        info.index_offset = 0;
        let mut chunks = ctx.prefix_iter(STORE_KEY, &bitmap_key(address))?;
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
fn bitmap_key(address: &[u8]) -> Vec<u8> {
    [&[MISSED_BLOCKS], &*sdk::codec::length_prefixed(address)].concat()
}

/// Records whether a validator missed the block at `index` of the window.
/// Returns whether that differs from what was recorded there.
fn set_missed(ctx: &mut Context<'_>, address: &[u8], index: i64, missed: bool) -> Result<bool> {
    let mut key = bitmap_key(address);
    key.extend((index / CHUNK_BITS).to_le_bytes());
    let mut chunk = ctx.get(STORE_KEY, &key)?.unwrap_or_else(|| {
        let mut chunk = vec![0; CHUNK_LEN];
        chunk[..CHUNK_HEADER].copy_from_slice(&CHUNK_BITS.to_be_bytes());
        chunk
    });
    let bit = usize::try_from(index % CHUNK_BITS).map_err(|e| errors::logic(e.to_string()))?;
    // The bytes of a word are in reverse order.
    let byte = CHUNK_HEADER + ((bit / 8) ^ 7);
    let mask = 1 << (bit % 8);
    if chunk.len() != CHUNK_LEN {
        return Err(errors::logic("failed to decode bitmap chunk"));
    }
    if (chunk[byte] & mask != 0) == missed {
        return Ok(false);
    }
    chunk[byte] ^= mask;
    ctx.set(STORE_KEY, key, chunk)?;
    Ok(true)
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
        let mut chunks = ctx.prefix_iter(STORE_KEY, &bitmap_key(address)).unwrap();
        let mut found = vec![];
        while let Some(chunk) = chunks.next(ctx).unwrap() {
            found.push(chunk);
        }
        found
    }

    #[test]
    fn stores_missed_blocks_as_go_does() {
        let stores = &mut stores();
        let ctx = &mut context(stores);
        let address = [9; 20];
        assert!(!set_missed(ctx, &address, 1024 + 65, false).unwrap());
        assert!(missed_chunks(ctx, &address).is_empty());

        assert!(set_missed(ctx, &address, 1024 + 65, true).unwrap());
        assert!(!set_missed(ctx, &address, 1024 + 65, true).unwrap());
        // `[0x02, length, address, chunk 1]`, with bit 1 of the second word.
        let key = [&[2, 20], &address[..], &[1, 0, 0, 0, 0, 0, 0, 0]].concat();
        let mut chunk = vec![0; 136];
        chunk[6] = 4;
        chunk[8 + 15] = 2;
        assert_eq!(missed_chunks(ctx, &address), [(key.clone(), chunk.clone())]);

        // A cleared chunk is not deleted.
        assert!(set_missed(ctx, &address, 1024 + 65, false).unwrap());
        chunk[8 + 15] = 0;
        assert_eq!(missed_chunks(ctx, &address), [(key, chunk)]);
    }

    #[test]
    fn jails_a_validator_that_misses_too_many_blocks() {
        let stores = &mut stores();
        let ctx = &mut context(stores);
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
            signed_blocks_window: 4,
            min_signed_per_window: percent(50),
            downtime_jail_duration: Duration {
                seconds: 600,
                nanos: 0,
            },
            slash_fraction_double_sign: percent(5),
            slash_fraction_downtime: percent(1),
        };
        x_slashing::set_params(ctx, &params).unwrap();

        // Bonded at height 10, with a window of 4 blocks of which 2 may be missed.
        let mut vote = |height, block_id_flag| {
            ctx.header.height = height;
            ctx.vote_infos = vec![VoteInfo {
                validator: Some(Validator {
                    address: address.to_vec(),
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
