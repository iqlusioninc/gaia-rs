//! Accounts that do not allow to tokenize their delegations.

use prost::Message;
use protobuf_wkt::Timestamp;
use sdk::error::sdk as errors;
use sdk::{Context, Result, codec};

use super::{LOCK, PendingAuthorizations, STORE, UNLOCK_QUEUE, address_key};

/// `TokenizeShareLockStatus`.
#[derive(Debug, PartialEq)]
pub(super) enum Lock {
    Unlocked,
    Locked,
    Expiring(Timestamp),
}

pub(super) fn get(ctx: &mut Context<'_>, address: &[u8]) -> Result<Lock> {
    let time = ctx.get(STORE, &address_key(LOCK, address))?;
    let Some(time) = time.filter(|time| !time.is_empty()) else {
        return Ok(Lock::Unlocked);
    };
    let time = sdk::time::parse_time_bytes(&time)
        .ok_or_else(|| sdk::error::go_panic("liquid: the time of a lock"))?;
    Ok(if time == sdk::time::go_zero() {
        Lock::Locked
    } else {
        Lock::Expiring(time)
    })
}

/// Locks the account until `time`, or for good if that is Go's zero time.
pub(super) fn set(ctx: &mut Context<'_>, address: &[u8], time: &Timestamp) -> Result<()> {
    let time = sdk::time::format_time_bytes(time);
    ctx.set(STORE, address_key(LOCK, address), time)
}

fn queue_key(time: &Timestamp) -> Vec<u8> {
    codec::key(&[UNLOCK_QUEUE, &sdk::time::format_time_bytes(time)])
}

fn pending(ctx: &mut Context<'_>, time: &Timestamp) -> Result<PendingAuthorizations> {
    let bytes = ctx.get(STORE, &queue_key(time))?.unwrap_or_default();
    PendingAuthorizations::decode(bytes.as_slice())
        .map_err(|e| errors::logic(format!("liquid: {e}")))
}

/// `QueueTokenizeSharesAuthorization`: when the lock expires.
pub(super) fn expire(ctx: &mut Context<'_>, address: &[u8]) -> Result<Timestamp> {
    let wait = x_staking::store::unbonding_time(ctx)?;
    let time = sdk::time::add_duration(&ctx.header.time, &wait);
    let mut pending = pending(ctx, &time)?;
    pending.addresses.push(x_auth::bech32(address)?);
    ctx.set(STORE, queue_key(&time), pending.encode_to_vec())?;
    set(ctx, address, &time)?;
    Ok(time)
}

/// `CancelTokenizeShareLockExpiration`. The queue's entry stays, even if empty.
pub(super) fn cancel_expiration(
    ctx: &mut Context<'_>,
    address: &[u8],
    time: &Timestamp,
) -> Result<()> {
    let address = x_auth::bech32(address)?;
    let mut pending = pending(ctx, time)?;
    pending.addresses.retain(|other| *other != address);
    ctx.set(STORE, queue_key(time), pending.encode_to_vec())
}
