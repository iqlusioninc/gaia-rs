//! Gaia `x/liquid`: tokenized shares and the liquid staking cap.

mod cap;
mod error;
mod lock;
pub(crate) mod messages;
pub(crate) mod queries;
mod records;
mod rewards;

use math::LegacyDec;
use prost::Message;
use sdk::coins::math_err;
use sdk::error::sdk as errors;
use sdk::{Context, Result, codec};
use x_staking::StakingHooks;

use self::lock::Lock;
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
            operator_address: x_staking::store::validator(ctx, validator)?.operator_address,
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
        let total = cap::total(ctx)?.checked_sub(&slashed).map_err(math_err)?;
        if total.is_negative() {
            // Go panics, which halts the chain.
            return Err(errors::logic("liquid: total liquid staked underflows"));
        }
        cap::set_total(ctx, &total)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
pub(crate) mod tests;
