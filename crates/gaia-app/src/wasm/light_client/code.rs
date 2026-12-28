//! Stores and removes the code of light clients, and moves clients to other
//! code. Only governance may do so.

pub(crate) use celestia_proto::ibc::lightclients::wasm::v1::{
    MsgMigrateContract, MsgRemoveChecksum, MsgStoreCode,
};
use celestia_proto::ibc::lightclients::wasm::v1::{
    MsgMigrateContractResponse, MsgRemoveChecksumResponse, MsgStoreCodeResponse,
};
use sdk::event::event;
use sha2::{Digest, Sha256};
use x_ibc::errors::ibc as ibc_errors;

use super::super::{COMPILE_COST, consume_vm_gas, gzip};
use super::*;

/// `MaxWasmSize`.
const MAX_SIZE: usize = 3 * 1024 * 1024;

/// An error without more about it.
fn bare(code: u32) -> SdkError {
    SdkError::new(CLIENT_TYPE, code, description(code).to_owned())
}

/// `ValidateWasmCode`.
fn check_size(code: &[u8]) -> Result<()> {
    match code.len() {
        0 => Err(bare(7)),
        len if len > MAX_SIZE => Err(bare(8)),
        _ => Ok(()),
    }
}

fn validate_signer(signer: &str) -> Result<()> {
    sdk::address::acc_from_bech32(signer)
        .map(|_| ())
        .map_err(|e| {
            let log = format!("string could not be parsed as address: {}", e.log);
            ibc_errors::invalid_address(log)
        })
}

/// `ValidateWasmChecksum`.
pub(super) fn validate_checksum(checksum: &[u8]) -> Result<()> {
    match checksum.len() {
        0 => Err(error(4, "checksum cannot be empty")),
        32 => Ok(()),
        len => Err(error(4, &format!("expected length of 32 bytes, got {len}"))),
    }
}

pub(crate) fn validate_store(msg: &MsgStoreCode) -> Result<()> {
    check_size(&msg.wasm_byte_code)?;
    validate_signer(&msg.signer)
}

pub(crate) fn validate_remove(msg: &MsgRemoveChecksum) -> Result<()> {
    validate_signer(&msg.signer)?;
    validate_checksum(&msg.checksum)
}

pub(crate) fn validate_migrate(msg: &MsgMigrateContract) -> Result<()> {
    validate_signer(&msg.signer)?;
    validate_checksum(&msg.checksum)?;
    let id = &msg.client_id;
    let invalid = |log| {
        Err(SdkError::new(
            "host",
            2,
            format!("{log}: invalid identifier"),
        ))
    };
    if !crate::transfer::is_client_id(id) {
        return invalid(format!("invalid client identifier {id}"));
    }
    if !id.starts_with(CLIENT_TYPE) {
        return invalid(format!(
            "client identifier {id} does not contain {CLIENT_TYPE} prefix"
        ));
    }
    if msg.msg.is_empty() {
        return Err(ibc_errors::invalid_request(
            "migrate message cannot be empty",
        ));
    }
    Ok(())
}

fn check_authority(signer: &str) -> Result<()> {
    let governance = x_staking::msgs::gov_authority()?;
    if signer == governance {
        return Ok(());
    }
    let log = format!("expected {governance}, got {signer}");
    Err(ibc_errors::unauthorized(log))
}

fn checksum_key(checksum: &[u8]) -> Vec<u8> {
    [&[0], checksum].concat()
}

/// `HasChecksum`: whether clients may use the code.
pub(super) fn is_stored(ctx: &mut Context<'_>, checksum: &[u8]) -> Result<bool> {
    ctx.has(STORE, &checksum_key(checksum))
}

pub(crate) fn store(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgStoreCode,
) -> Result<MsgStoreCodeResponse> {
    check_authority(&msg.signer)?;
    let checksum = store_code(ctx, contracts, &msg.wasm_byte_code)
        .map_err(|e| e.wrap("failed to store wasm bytecode"))?;
    ctx.events.emit_all([
        event(
            "store_wasm_code",
            [("wasm_checksum", hex::encode(&checksum))],
        ),
        event("message", [("module", CLIENT_TYPE)]),
    ]);
    Ok(MsgStoreCodeResponse { checksum })
}

/// `storeWasmCode`.
fn store_code(ctx: &mut Context<'_>, contracts: &Contracts, code: &[u8]) -> Result<Vec<u8>> {
    let failed = "failed to store contract";
    let unpacked;
    let mut code = code;
    if gzip::is_packed(code) {
        charge(ctx, gzip::cost(code), gzip::REASON)?;
        unpacked = gzip::unpack(code, MAX_SIZE).map_err(|failure| {
            let error = match failure {
                gzip::Failure::TooLarge => bare(8),
                gzip::Failure::Reader(log) => sdk::error::internal(&log),
            };
            error.wrap(failed)
        })?;
        code = &unpacked;
    }
    check_size(code).map_err(|e| e.wrap("wasm bytecode validation failed"))?;
    // `CreateChecksum`
    if code.len() < 4 || !code.starts_with(b"\0asm") {
        let log = if code.len() < 4 {
            "Wasm bytes shorter than 4 bytes"
        } else {
            "Wasm bytes do not start with Wasm magic number"
        };
        return Err(sdk::error::internal(log).wrap("wasm bytecode checksum failed"));
    }
    let checksum = Sha256::digest(code).to_vec();
    if is_stored(ctx, &checksum)? {
        return Err(bare(9));
    }
    consume_vm_gas(ctx, COMPILE_COST * code.len() as u64)?;
    contracts
        .store(STORE, code, ctx.mode)?
        .map_err(|e| sdk::error::internal(e).wrap(failed))?;
    ctx.set(STORE, checksum_key(&checksum), vec![])?;
    Ok(checksum)
}

/// The file with the code stays, as blocks before this one may need it.
pub(crate) fn remove(
    ctx: &mut Context<'_>,
    msg: &MsgRemoveChecksum,
) -> Result<MsgRemoveChecksumResponse> {
    check_authority(&msg.signer)?;
    if !is_stored(ctx, &msg.checksum)? {
        return Err(bare(10));
    }
    ctx.delete(STORE, &checksum_key(&msg.checksum))?;
    Ok(MsgRemoveChecksumResponse {})
}

pub(crate) fn migrate(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgMigrateContract,
) -> Result<MsgMigrateContractResponse> {
    check_authority(&msg.signer)?;
    let id = msg.client_id.as_str();
    WasmClient { contracts, id }
        .migrate(ctx, &msg.checksum, &msg.msg)
        .map_err(|e| e.wrap("failed to migrate contract"))?;
    Ok(MsgMigrateContractResponse {})
}

impl WasmClient<'_> {
    /// `migrateContractCode`.
    fn migrate(self, ctx: &mut Context<'_>, checksum: &[u8], message: &[u8]) -> Result<()> {
        const REASON: &str = "Loading CosmWasm module: migrate";
        let mut state = self.state(ctx)?;
        if !is_stored(ctx, checksum)? {
            return Err(bare(10));
        }
        let new = hex::encode(checksum);
        let old = hex::encode(&state.checksum);
        if new == old {
            let log = format!("new checksum ({new}) is the same as current checksum ({old})");
            return Err(error(9, &log));
        }
        state.checksum = checksum.to_vec();
        let result = self.call_raw(
            ctx,
            &state,
            message,
            (REASON, Entry::Migrate),
            response::read,
        )??;
        check_response(result, &state)?;
        self.state_after_call(ctx)?;

        // The contract may have changed it.
        let state = self.state(ctx)?;
        let state = ClientState {
            checksum: checksum.to_vec(),
            // Go always writes it.
            latest_height: Some(state.latest_height.unwrap_or_default()),
            ..state
        };
        client::set_client_state(ctx, self.id, &Any::pack(&state))?;
        ctx.events.emit_all([
            event(
                "migrate_contract",
                [
                    ("client_id", self.id.to_owned()),
                    ("wasm_checksum", old),
                    ("new_checksum", new),
                ],
            ),
            event("message", [("module", CLIENT_TYPE)]),
        ]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

    use super::*;

    /// How messages end that Gaia v29.2.1 ran in a test: with code that it
    /// takes or refuses, and contracts that do what they may not.
    #[test]
    fn does_what_gaia_does_with_code() {
        crate::go_cases::repeat(
            include_str!("../../../testdata/client_code.json"),
            1_700_000_000,
        );
    }

    #[test]
    fn limits_the_size_of_code() {
        crate::configure_shared_crates().unwrap();
        let validate = |len| {
            let msg = MsgStoreCode {
                signer: x_staking::msgs::gov_authority().unwrap(),
                wasm_byte_code: vec![0; len],
            };
            validate_store(&msg).map_err(|e| (e.code, e.log))
        };
        assert_eq!(validate(MAX_SIZE), Ok(()));
        let error = Err((8, "wasm code too large".to_owned()));
        assert_eq!(validate(MAX_SIZE + 1), error);
    }
}
