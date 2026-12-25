//! Gaia `x/liquid`: tokenized shares and the liquid staking cap.

use math::{Int, LegacyDec};
use prost::Message;
use sdk::coins::math_err;
use sdk::error::sdk as errors;
use sdk::{Context, Result, codec};
use x_staking::StakingHooks;

use crate::mint::{dec, load};

const STORE: &str = "liquid";
const TOTAL_LIQUID_STAKED: &[u8] = &[5];
const LOCK: &[u8] = &[6];
const UNLOCK_QUEUE: &[u8] = &[7];
const LIQUID_VALIDATOR: &[u8] = &[8];

#[derive(Clone, PartialEq, Message)]
struct PendingAuthorizations {
    #[prost(string, repeated, tag = "1")]
    addresses: Vec<String>,
}

#[derive(Clone, PartialEq, Message)]
struct LiquidValidator {
    #[prost(string, tag = "1")]
    operator_address: String,
    #[prost(bytes = "vec", tag = "3")]
    liquid_shares: Vec<u8>,
}

fn address_key(prefix: &[u8], address: &[u8]) -> Vec<u8> {
    codec::key(&[prefix, &codec::length_prefixed(address)])
}

/// `RemoveExpiredTokenizeShareLocks`.
pub(crate) fn begin_block(ctx: &mut Context<'_>) -> Result<()> {
    // The queue's entries up to and including the block time.
    let mut end = codec::key(&[
        UNLOCK_QUEUE,
        &sdk::time::format_time_bytes(&ctx.header.time),
    ]);
    end.push(0);
    let expired = ctx
        .iterator(STORE, Some(UNLOCK_QUEUE), Some(&end))?
        .into_items()?;
    let mut addresses = Vec::new();
    for (key, value) in expired {
        let pending = PendingAuthorizations::decode(value.as_slice())
            .map_err(|e| errors::logic(e.to_string()))?;
        addresses.extend(pending.addresses);
        ctx.delete(STORE, &key)?;
    }
    for address in addresses {
        let address = sdk::address::acc_codec_to_bytes(&address)?;
        ctx.delete(STORE, &address_key(LOCK, &address))?;
    }
    Ok(())
}

/// The staking hooks that keep liquid shares in step with validators.
pub(crate) struct Hooks;

impl StakingHooks for Hooks {
    fn after_validator_created(&self, ctx: &mut Context<'_>, validator: &[u8]) -> Result<()> {
        let record = LiquidValidator {
            operator_address: x_staking::addr::val_to_string(validator)?,
            liquid_shares: LegacyDec::zero().marshal(),
        };
        let key = address_key(LIQUID_VALIDATOR, validator);
        ctx.set(STORE, key, record.encode_to_vec())
    }

    fn after_validator_removed(
        &self,
        ctx: &mut Context<'_>,
        _: &[u8],
        validator: &[u8],
    ) -> Result<()> {
        ctx.delete(STORE, &address_key(LIQUID_VALIDATOR, validator))
    }

    fn before_validator_slashed(
        &self,
        ctx: &mut Context<'_>,
        validator: &[u8],
        fraction: &LegacyDec,
    ) -> Result<()> {
        let staked = x_staking::store::get_validator(ctx, validator)?
            .ok_or_else(|| errors::logic("liquid: slashed validator not found"))?;
        let liquid: LiquidValidator = load(ctx, STORE, &address_key(LIQUID_VALIDATOR, validator))?;
        let tokens = staked.tokens_from_shares(&dec(&liquid.liquid_shares)?)?;
        let slashed = fraction
            .checked_mul(&tokens.truncate_int().to_legacy_dec())
            .map_err(math_err)?
            .truncate_int();
        let total = match ctx.get(STORE, TOTAL_LIQUID_STAKED)? {
            Some(bytes) => Int::unmarshal(&bytes).map_err(math_err)?,
            None => Int::zero(),
        };
        let total = total.checked_sub(&slashed).map_err(math_err)?;
        if total.is_negative() {
            // Go panics, which halts the chain.
            return Err(errors::logic("liquid: total liquid staked underflows"));
        }
        ctx.set(STORE, TOTAL_LIQUID_STAKED.to_vec(), total.marshal())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use protobuf_wkt::Timestamp;
    use sdk::store::{Kind, MultiStore};
    use sdk::{ExecMode, Header};

    use super::*;

    #[test]
    fn removes_locks_that_expire_by_the_block_time() {
        crate::configure_shared_crates().unwrap();
        let mut stores = MultiStore::new();
        stores.mount(STORE, Kind::Iavl).unwrap();
        let time = |seconds| Timestamp { seconds, nanos: 0 };
        let header = Header {
            time: time(100),
            ..Header::default()
        };
        let ctx = &mut Context::new(&mut stores, header, ExecMode::Finalize);
        for seconds in [99, 100, 101] {
            let address = [u8::try_from(seconds).unwrap(); 20];
            let lock = address_key(LOCK, &address);
            ctx.set(STORE, lock, vec![1]).unwrap();
            let text = sdk::address::to_bech32("cosmos", &address);
            let pending = PendingAuthorizations {
                addresses: vec![text],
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
}
