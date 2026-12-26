//! Messages that change stored codes and contracts, or that do several steps
//! at once. Most of them are only for governance.

use celestia_proto::Any;
use celestia_proto::cosmos::base::v1beta1::Coin;
use prost::Message;
use sdk::Context;
use sdk::error::sdk as errors;

use super::manage::{
    ANY_OF_ADDRESSES, AccessConfig, EVERYBODY, MsgInstantiateContract, MsgMigrateContract, NOBODY,
    Params, check_authority, dispatch_error, is_governance, modifiable_contract, set_contract,
    validate_addresses, validate_code, validate_label,
};
use super::messages::check_json;
use super::{
    CodeInfo, Result, STORE, charge, code_key, get_code, instance, parse_address, setup_cost,
    wasm_error,
};
use crate::router::Router;
use crate::unsupported;

/// `PinnedCodeIndexPrefix`.
const PINNED: u8 = 7;
/// `DefaultPinCodeCost` and `DefaultUnpinCodeCost`.
const PIN_COST: u64 = 500_000;
/// `maxCodeIDCount`.
const MAX_CODES: usize = 50;

#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgUpdateInstantiateConfig {
    #[prost(string, tag = "1")]
    pub(super) sender: String,
    #[prost(uint64, tag = "2")]
    pub(super) code_id: u64,
    #[prost(message, optional, tag = "3")]
    pub(super) new_instantiate_permission: Option<AccessConfig>,
}

#[derive(Clone, PartialEq, Message)]
struct MsgUpdateInstantiateConfigResponse {}

#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgUpdateContractLabel {
    #[prost(string, tag = "1")]
    pub(super) sender: String,
    #[prost(string, tag = "2")]
    pub(super) new_label: String,
    #[prost(string, tag = "3")]
    pub(super) contract: String,
}

#[derive(Clone, PartialEq, Message)]
struct MsgUpdateContractLabelResponse {}

/// Pinned codes cost less to call.
#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgPinCodes {
    #[prost(string, tag = "1")]
    pub(super) authority: String,
    #[prost(uint64, repeated, tag = "2")]
    pub(super) code_ids: Vec<u64>,
}

#[derive(Clone, PartialEq, Message)]
struct MsgPinCodesResponse {}

#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgUnpinCodes {
    #[prost(string, tag = "1")]
    pub(super) authority: String,
    #[prost(uint64, repeated, tag = "2")]
    pub(super) code_ids: Vec<u64>,
}

#[derive(Clone, PartialEq, Message)]
struct MsgUnpinCodesResponse {}

/// Calls a contract's entry point for its chain.
#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgSudoContract {
    #[prost(string, tag = "1")]
    pub(super) authority: String,
    #[prost(string, tag = "2")]
    pub(super) contract: String,
    #[prost(bytes = "vec", tag = "3")]
    pub(super) msg: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgSudoContractResponse {
    #[prost(bytes = "vec", tag = "1")]
    pub(super) data: Vec<u8>,
}

/// Its `unpin_code` is left out: Go ignores it.
#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgStoreAndInstantiateContract {
    #[prost(string, tag = "1")]
    pub(super) authority: String,
    #[prost(bytes = "vec", tag = "3")]
    pub(super) wasm_byte_code: Vec<u8>,
    #[prost(message, optional, tag = "4")]
    pub(super) instantiate_permission: Option<AccessConfig>,
    #[prost(string, tag = "6")]
    pub(super) admin: String,
    #[prost(string, tag = "7")]
    pub(super) label: String,
    #[prost(bytes = "vec", tag = "8")]
    pub(super) msg: Vec<u8>,
    #[prost(message, repeated, tag = "9")]
    pub(super) funds: Vec<Coin>,
    #[prost(string, tag = "10")]
    pub(super) source: String,
    #[prost(string, tag = "11")]
    pub(super) builder: String,
    #[prost(bytes = "vec", tag = "12")]
    pub(super) code_hash: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgStoreAndInstantiateContractResponse {
    #[prost(string, tag = "1")]
    pub(super) address: String,
    #[prost(bytes = "vec", tag = "2")]
    pub(super) data: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgStoreAndMigrateContract {
    #[prost(string, tag = "1")]
    pub(super) authority: String,
    #[prost(bytes = "vec", tag = "2")]
    pub(super) wasm_byte_code: Vec<u8>,
    #[prost(message, optional, tag = "3")]
    pub(super) instantiate_permission: Option<AccessConfig>,
    #[prost(string, tag = "4")]
    pub(super) contract: String,
    #[prost(bytes = "vec", tag = "5")]
    pub(super) msg: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgStoreAndMigrateContractResponse {
    #[prost(uint64, tag = "1")]
    pub(super) code_id: u64,
    #[prost(bytes = "vec", tag = "2")]
    pub(super) checksum: Vec<u8>,
    #[prost(bytes = "vec", tag = "3")]
    pub(super) data: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgAddCodeUploadParamsAddresses {
    #[prost(string, tag = "1")]
    pub(super) authority: String,
    #[prost(string, repeated, tag = "2")]
    pub(super) addresses: Vec<String>,
}

#[derive(Clone, PartialEq, Message)]
struct MsgAddCodeUploadParamsAddressesResponse {}

#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgRemoveCodeUploadParamsAddresses {
    #[prost(string, tag = "1")]
    pub(super) authority: String,
    #[prost(string, repeated, tag = "2")]
    pub(super) addresses: Vec<String>,
}

#[derive(Clone, PartialEq, Message)]
struct MsgRemoveCodeUploadParamsAddressesResponse {}

super::name!(
    MsgUpdateInstantiateConfig,
    MsgUpdateInstantiateConfigResponse,
    MsgUpdateContractLabel,
    MsgUpdateContractLabelResponse,
    MsgPinCodes,
    MsgPinCodesResponse,
    MsgUnpinCodes,
    MsgUnpinCodesResponse,
    MsgSudoContract,
    MsgSudoContractResponse,
    MsgStoreAndInstantiateContract,
    MsgStoreAndInstantiateContractResponse,
    MsgStoreAndMigrateContract,
    MsgStoreAndMigrateContractResponse,
    MsgAddCodeUploadParamsAddresses,
    MsgAddCodeUploadParamsAddressesResponse,
    MsgRemoveCodeUploadParamsAddresses,
    MsgRemoveCodeUploadParamsAddressesResponse,
);

impl MsgUpdateInstantiateConfig {
    pub(super) fn validate(&self) -> sdk::Result<()> {
        parse_address(&self.sender, "sender")?;
        if self.code_id == 0 {
            return Err(errors::invalid_request("code id is required"));
        }
        self.new_instantiate_permission
            .as_ref()
            .ok_or_else(|| errors::invalid_request("instantiate permission is required"))?
            .validate()
            .map_err(|e| e.wrap("instantiate permission"))
    }
}

impl MsgUpdateContractLabel {
    pub(super) fn validate(&self) -> sdk::Result<()> {
        parse_address(&self.sender, "sender")?;
        validate_label(&self.new_label).map_err(|e| e.wrap("label"))?;
        parse_address(&self.contract, "contract")?;
        Ok(())
    }
}

/// `validateCodeIDs`.
fn validate_code_ids(ids: &[u64]) -> sdk::Result<()> {
    if ids.is_empty() {
        return Err(errors::invalid_request("empty code ids"));
    }
    if ids.len() > MAX_CODES {
        return Err(errors::invalid_request(format!(
            "total number of code ids is greater than {MAX_CODES}"
        )));
    }
    if (1..ids.len()).any(|i| ids[..i].contains(&ids[i])) {
        return Err(errors::invalid_request("duplicate code ids"));
    }
    Ok(())
}

impl MsgPinCodes {
    pub(super) fn validate(&self) -> sdk::Result<()> {
        parse_address(&self.authority, "authority")?;
        validate_code_ids(&self.code_ids)
    }
}

impl MsgUnpinCodes {
    pub(super) fn validate(&self) -> sdk::Result<()> {
        parse_address(&self.authority, "authority")?;
        validate_code_ids(&self.code_ids)
    }
}

impl MsgSudoContract {
    pub(super) fn validate(&self) -> sdk::Result<()> {
        parse_address(&self.authority, "authority")?;
        parse_address(&self.contract, "contract")?;
        check_json(&self.msg).map_err(|e| e.wrap("payload msg"))
    }
}

impl MsgStoreAndInstantiateContract {
    pub(super) fn validate(&self) -> sdk::Result<()> {
        parse_address(&self.authority, "authority")?;
        validate_label(&self.label).map_err(|e| e.wrap("label"))?;
        sdk::coins::raw_coins_validate(&self.funds)?
            .map_err(|e| sdk::error::internal(format!("funds: {e}")))?;
        if !self.admin.is_empty() {
            parse_address(&self.admin, "admin")?;
        }
        if !(self.source.is_empty() && self.builder.is_empty() && self.code_hash.is_empty()) {
            // Go parses a URL and a reference to a Docker image.
            return Err(unsupported("information to verify a contract's code"));
        }
        check_json(&self.msg).map_err(|e| e.wrap("payload msg"))?;
        validate_code(&self.wasm_byte_code, self.instantiate_permission.as_ref())
    }
}

impl MsgStoreAndMigrateContract {
    pub(super) fn validate(&self) -> sdk::Result<()> {
        parse_address(&self.authority, "authority")?;
        parse_address(&self.contract, "contract")?;
        check_json(&self.msg).map_err(|e| e.wrap("payload msg"))?;
        validate_code(&self.wasm_byte_code, self.instantiate_permission.as_ref())
    }
}

impl MsgAddCodeUploadParamsAddresses {
    pub(super) fn validate(&self) -> sdk::Result<()> {
        parse_address(&self.authority, "authority")?;
        validate_addresses(&self.addresses)
    }
}

impl MsgRemoveCodeUploadParamsAddresses {
    pub(super) fn validate(&self) -> sdk::Result<()> {
        parse_address(&self.authority, "authority")?;
        validate_addresses(&self.addresses)
    }
}

/// `collectPinnedChecksums`. The VM keeps all codes in memory anyway, so this
/// only charges what Go does, and fails when Go does.
fn check_pinned(ctx: &mut Context<'_>, except: Option<u64>) -> Result<()> {
    let mut pinned = ctx.iterator(STORE, Some(&[PINNED]), Some(&[PINNED + 1]))?;
    while let Some((key, _)) = pinned.next(ctx)? {
        let id = (key[1..].try_into()).map_err(|_| sdk::error::go_panic("not a code's number"))?;
        let id = u64::from_be_bytes(id);
        if Some(id) != except {
            get_code(ctx, id)?;
        }
    }
    Ok(())
}

fn report_code(ctx: &mut Context<'_>, event: &str, code_id: u64) {
    let code_id = code_id.to_string();
    (ctx.events).emit(sdk::event::event(event, [("code_id", code_id.as_str())]));
}

/// Lets a function change the addresses that may upload code.
fn change_upload_addresses(
    ctx: &mut Context<'_>,
    change: impl FnOnce(&mut Vec<String>),
) -> Result<()> {
    let mut params = Params::load(ctx)?;
    match &mut params.code_upload_access {
        Some(access) if access.permission == ANY_OF_ADDRESSES => change(&mut access.addresses),
        _ => return Err(wasm_error(14, "permission").into()),
    }
    params.save(ctx)
}

impl Router<'_> {
    /// `setAccessConfig`.
    pub(super) fn update_instantiate_config(
        self,
        ctx: &mut Context<'_>,
        msg: &MsgUpdateInstantiateConfig,
    ) -> Result<Any> {
        msg.validate()?;
        let sender = x_auth::bech32(&parse_address(&msg.sender, "sender")?)?;
        let access = msg.new_instantiate_permission.clone().unwrap_or_default();

        let mut code: CodeInfo = get_code(ctx, msg.code_id)?;
        let default = Params::load(ctx)?.instantiate_default_permission;
        let is_subset = match default {
            // The addresses do not matter here.
            EVERYBODY | ANY_OF_ADDRESSES if access.permission != EVERYBODY => true,
            _ => access.permission == default,
        };
        if !is_governance(&msg.sender)? && !(code.creator == sender && is_subset) {
            return Err(errors::unauthorized("can not modify code access config").into());
        }

        let permission = match access.permission {
            NOBODY => "Nobody",
            EVERYBODY => "Everybody",
            _ => "AnyOfAddresses",
        };
        let code_id = msg.code_id.to_string();
        let addresses = access.addresses.join(",");
        let mut attributes = vec![("code_permission", permission), ("code_id", &code_id)];
        if access.permission == ANY_OF_ADDRESSES {
            attributes.push(("authorized_addresses", &addresses));
        }
        let event = sdk::event::event("update_code_access_config", attributes);
        code.instantiate_config = Some(access);
        set_code(ctx, msg.code_id, &code)?;
        ctx.events.emit(event);
        Ok(Any::pack(&MsgUpdateInstantiateConfigResponse {}))
    }

    /// `setContractLabel`.
    pub(super) fn update_contract_label(
        self,
        ctx: &mut Context<'_>,
        msg: &MsgUpdateContractLabel,
    ) -> Result<Any> {
        msg.validate()?;
        let sender = parse_address(&msg.sender, "sender")?;
        let contract = parse_address(&msg.contract, "contract")?;
        let governance = is_governance(&msg.sender)?;
        let refusal = "can not modify contract";
        let mut info = modifiable_contract(ctx, &contract, &sender, governance, refusal)?;
        info.label.clone_from(&msg.new_label);
        set_contract(ctx, &contract, &info)?;
        ctx.events.emit(sdk::event::event(
            "update_contract_label",
            [
                ("_contract_address", x_auth::bech32(&contract)?.as_str()),
                ("new_label", &msg.new_label),
            ],
        ));
        Ok(Any::pack(&MsgUpdateContractLabelResponse {}))
    }

    /// `pinCode`, for each.
    pub(super) fn pin_codes(self, ctx: &mut Context<'_>, msg: &MsgPinCodes) -> Result<Any> {
        msg.validate()?;
        check_authority(&msg.authority)?;
        for &id in &msg.code_ids {
            get_code(ctx, id)?;
            charge(ctx, PIN_COST, "Loading CosmWasm module: pin code")?;
            check_pinned(ctx, None)?;
            ctx.set(STORE, code_key(PINNED, id), vec![1])?;
            report_code(ctx, "pin_code", id);
        }
        Ok(Any::pack(&MsgPinCodesResponse {}))
    }

    /// `unpinCode`, for each.
    pub(super) fn unpin_codes(self, ctx: &mut Context<'_>, msg: &MsgUnpinCodes) -> Result<Any> {
        msg.validate()?;
        check_authority(&msg.authority)?;
        for &id in &msg.code_ids {
            get_code(ctx, id)?;
            charge(ctx, PIN_COST, "Loading CosmWasm module: unpin code")?;
            check_pinned(ctx, Some(id))?;
            ctx.delete(STORE, &code_key(PINNED, id))?;
            report_code(ctx, "unpin_code", id);
        }
        Ok(Any::pack(&MsgUnpinCodesResponse {}))
    }

    /// `Sudo`.
    pub(super) fn sudo_contract(self, ctx: &mut Context<'_>, msg: &MsgSudoContract) -> Result<Any> {
        msg.validate()?;
        check_authority(&msg.authority)?;
        let contract = parse_address(&msg.contract, "contract")?;
        let (info, code) = instance(ctx, &contract)?;
        let cost = setup_cost(ctx, info.code_id)?;
        charge(ctx, cost, "Loading CosmWasm module: sudo")?;
        let env = self.env(ctx, &contract)?;
        let response = self.call(ctx, &contract, &code, 5, |vm| {
            cosmwasm_vm::call_sudo_raw(vm, &env, &msg.msg)
        })?;
        ctx.events.emit(sdk::event::event(
            "sudo",
            [("_contract_address", x_auth::bech32(&contract)?.as_str())],
        ));
        let data = self
            .handle_response(ctx, &contract, &info.ibc_port_id, response)
            .map_err(|e| dispatch_error(ctx, e))?;
        Ok(Any::pack(&MsgSudoContractResponse {
            data: data.unwrap_or_default().to_vec(),
        }))
    }

    pub(super) fn store_and_instantiate(
        self,
        ctx: &mut Context<'_>,
        msg: &MsgStoreAndInstantiateContract,
    ) -> Result<Any> {
        msg.validate()?;
        let permission = msg.instantiate_permission.as_ref();
        let (code_id, _) = self.create(ctx, &msg.authority, &msg.wasm_byte_code, permission)?;
        let contract = MsgInstantiateContract {
            sender: msg.authority.clone(),
            admin: msg.admin.clone(),
            code_id,
            label: msg.label.clone(),
            msg: msg.msg.clone(),
            funds: msg.funds.clone(),
        };
        let (address, data) = self.instantiate_next(ctx, &contract)?;
        Ok(Any::pack(&MsgStoreAndInstantiateContractResponse {
            address,
            data,
        }))
    }

    pub(super) fn store_and_migrate(
        self,
        ctx: &mut Context<'_>,
        msg: &MsgStoreAndMigrateContract,
    ) -> Result<Any> {
        msg.validate()?;
        let permission = msg.instantiate_permission.as_ref();
        let (code_id, checksum) =
            self.create(ctx, &msg.authority, &msg.wasm_byte_code, permission)?;
        let migration = MsgMigrateContract {
            sender: msg.authority.clone(),
            contract: msg.contract.clone(),
            code_id,
            msg: msg.msg.clone(),
        };
        let data = self.migrate(ctx, &migration)?;
        Ok(Any::pack(&MsgStoreAndMigrateContractResponse {
            code_id,
            checksum,
            data,
        }))
    }

    pub(super) fn add_upload_addresses(
        self,
        ctx: &mut Context<'_>,
        msg: &MsgAddCodeUploadParamsAddresses,
    ) -> Result<Any> {
        msg.validate()?;
        check_authority(&msg.authority)?;
        change_upload_addresses(ctx, |addresses| {
            for new in &msg.addresses {
                if !addresses.contains(new) {
                    addresses.push(new.clone());
                }
            }
        })?;
        Ok(Any::pack(&MsgAddCodeUploadParamsAddressesResponse {}))
    }

    pub(super) fn remove_upload_addresses(
        self,
        ctx: &mut Context<'_>,
        msg: &MsgRemoveCodeUploadParamsAddresses,
    ) -> Result<Any> {
        msg.validate()?;
        check_authority(&msg.authority)?;
        change_upload_addresses(ctx, |addresses| {
            addresses.retain(|address| !msg.addresses.contains(address));
        })?;
        Ok(Any::pack(&MsgRemoveCodeUploadParamsAddressesResponse {}))
    }
}

fn set_code(ctx: &mut Context<'_>, id: u64, code: &CodeInfo) -> sdk::Result<()> {
    ctx.set(STORE, code_key(1, id), code.encode_to_vec())
}
