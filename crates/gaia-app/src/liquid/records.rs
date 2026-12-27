//! Tokenized delegations. Each has an account of its own, which delegates, and
//! an owner, who gets the rewards.

use prost::Message;
use protobuf_wkt::UInt64Value;
use sdk::address::acc_codec_to_bytes;
use sdk::error::sdk as errors;
use sdk::{Context, Result, codec};
use sha2::{Digest, Sha256};

use super::{STORE, address_key, error};

pub(super) const RECORD: u8 = 1;
const BY_OWNER: &[u8] = &[2];
const BY_DENOM: &[u8] = &[3];
const LAST_ID: &[u8] = &[4];

#[derive(Clone, PartialEq, Message)]
pub(super) struct TokenizeShareRecord {
    #[prost(uint64, tag = "1")]
    pub(super) id: u64,
    #[prost(string, tag = "2")]
    pub(super) owner: String,
    #[prost(string, tag = "3")]
    module_account: String,
    #[prost(string, tag = "4")]
    pub(super) validator: String,
}

impl TokenizeShareRecord {
    /// A record with the next number, which [`add`] stores.
    pub(super) fn next(ctx: &mut Context<'_>, owner: &str, validator: &str) -> Result<Self> {
        let id = last_id(ctx)?.wrapping_add(1);
        ctx.set(STORE, LAST_ID.to_vec(), id.to_be_bytes().to_vec())?;
        Ok(Self {
            id,
            owner: owner.into(),
            module_account: format!("tokenizeshare_{id}"),
            validator: validator.into(),
        })
    }

    /// `GetModuleAddress`: the account that delegates.
    pub(super) fn account(&self) -> Vec<u8> {
        // `address.Module("lsm", ...)`
        Sha256::new()
            .chain_update(Sha256::digest("module"))
            .chain_update(b"lsm\0")
            .chain_update(&self.module_account)
            .finalize()
            .to_vec()
    }

    /// `GetShareTokenDenom`.
    pub(super) fn denom(&self) -> String {
        format!("{}/{}", self.validator.to_lowercase(), self.id)
    }
}

pub(super) fn last_id(ctx: &mut Context<'_>) -> Result<u64> {
    let Some(bytes) = ctx.get(STORE, LAST_ID)? else {
        return Ok(0);
    };
    let bytes = bytes.try_into();
    let bytes = bytes.map_err(|_| errors::logic("liquid: last record number"))?;
    Ok(u64::from_be_bytes(bytes))
}

fn key(id: u64) -> Vec<u8> {
    codec::key(&[&[RECORD], &id.to_be_bytes()])
}

fn owner_key(owner: &[u8], id: u64) -> Vec<u8> {
    codec::key(&[&address_key(BY_OWNER, owner), &id.to_be_bytes()])
}

fn denom_key(denom: &str) -> Vec<u8> {
    codec::key(&[BY_DENOM, denom.as_bytes()])
}

fn id(value: &[u8]) -> Result<u64> {
    UInt64Value::decode(value)
        .map(|id| id.value)
        .map_err(|e| errors::logic(format!("liquid: {e}")))
}

fn id_value(value: u64) -> Vec<u8> {
    UInt64Value { value }.encode_to_vec()
}

pub(super) fn get(ctx: &mut Context<'_>, id: u64) -> Result<Option<TokenizeShareRecord>> {
    ctx.get(STORE, &key(id))?
        .map(|bytes| decode(&bytes))
        .transpose()
}

fn decode(record: &[u8]) -> Result<TokenizeShareRecord> {
    TokenizeShareRecord::decode(record).map_err(|e| errors::logic(format!("liquid: {e}")))
}

/// `GetAllTokenizeShareRecords`.
pub(super) fn all(ctx: &mut Context<'_>) -> Result<Vec<TokenizeShareRecord>> {
    let mut all = vec![];
    let mut stored = ctx.prefix_iter(STORE, &[RECORD])?;
    while let Some((_, record)) = stored.next(ctx)? {
        all.push(decode(&record)?);
    }
    Ok(all)
}

/// `GetTokenizeShareRecord`.
pub(super) fn must_get(ctx: &mut Context<'_>, id: u64) -> Result<TokenizeShareRecord> {
    get(ctx, id)?
        .ok_or_else(|| error::no_record().wrap(format!("tokenizeShareRecord {id} does not exist")))
}

pub(super) fn by_owner(ctx: &mut Context<'_>, owner: &[u8]) -> Result<Vec<TokenizeShareRecord>> {
    let mut records = vec![];
    let mut ids = ctx.prefix_iter(STORE, &address_key(BY_OWNER, owner))?;
    while let Some((_, value)) = ids.next(ctx)? {
        records.extend(get(ctx, id(&value)?)?);
    }
    Ok(records)
}

pub(super) fn by_denom(ctx: &mut Context<'_>, denom: &str) -> Result<TokenizeShareRecord> {
    let value = ctx.get(STORE, &denom_key(denom))?.ok_or_else(|| {
        sdk::address::undefined(format!(
            "tokenize share record not found from denom: {denom}"
        ))
    })?;
    must_get(ctx, id(&value)?)
}

/// `AddTokenizeShareRecord`.
pub(super) fn add(ctx: &mut Context<'_>, record: &TokenizeShareRecord) -> Result<()> {
    if ctx.has(STORE, &key(record.id))? {
        return Err(error::record_exists()
            .wrap(format!("TokenizeShareRecord already exists: {}", record.id)));
    }
    ctx.set(STORE, key(record.id), record.encode_to_vec())?;
    let owner = acc_codec_to_bytes(&record.owner)?;
    let value = id_value(record.id);
    ctx.set(STORE, owner_key(&owner, record.id), value.clone())?;
    ctx.set(STORE, denom_key(&record.denom()), value)
}

/// Gives the record to another owner.
pub(super) fn transfer(
    ctx: &mut Context<'_>,
    record: &mut TokenizeShareRecord,
    old: &[u8],
    new: &[u8],
    new_owner: &str,
) -> Result<()> {
    ctx.delete(STORE, &owner_key(old, record.id))?;
    new_owner.clone_into(&mut record.owner);
    ctx.set(STORE, key(record.id), record.encode_to_vec())?;
    ctx.set(STORE, owner_key(new, record.id), id_value(record.id))
}

/// `DeleteTokenizeShareRecord`.
pub(super) fn remove(ctx: &mut Context<'_>, id: u64) -> Result<()> {
    let record = must_get(ctx, id)?;
    let owner = acc_codec_to_bytes(&record.owner)?;
    ctx.delete(STORE, &key(id))?;
    ctx.delete(STORE, &owner_key(&owner, id))?;
    ctx.delete(STORE, &denom_key(&record.denom()))
}
