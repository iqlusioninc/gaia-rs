//! Messages about clients that ibc-go v10 added: a client's creator connects it
//! to one on the other chain for IBC v2, and chooses who may relay its packets.
//! Also upgrades of this chain that its clients elsewhere can follow.

use celestia_proto::Any;
pub(crate) use celestia_proto::ibc::core::client::v1::MsgIbcSoftwareUpgrade;
use celestia_proto::ibc::core::client::v1::MsgIbcSoftwareUpgradeResponse;
use celestia_proto::ibc::lightclients::tendermint::v1::ConsensusState;
use prost::{Message, Name};
use sdk::error::go_panic;
use sdk::event::event;
use sdk::{Context, Result, SdkError};
use x_ibc::client::ClientState;
use x_ibc::errors::{client as client_errors, ibc as ibc_errors};
use x_ibc::host;
use x_ibc::lightclients::tendermint as tm;

use super::{Config, STORE, client_identifier, parse_identifier};
use crate::ibc_v2::CounterpartyInfo;
use crate::params::{check_signer, validate_signer};

/// `MaxAllowedRelayersLength`.
const MAX_RELAYERS: usize = 20;

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgRegisterCounterparty {
    #[prost(string, tag = "1")]
    client_id: String,
    #[prost(bytes = "vec", repeated, tag = "2")]
    counterparty_merkle_prefix: Vec<Vec<u8>>,
    #[prost(string, tag = "3")]
    counterparty_client_id: String,
    #[prost(string, tag = "4")]
    signer: String,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgRegisterCounterpartyResponse {}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgUpdateClientConfig {
    #[prost(string, tag = "1")]
    client_id: String,
    #[prost(message, optional, tag = "2")]
    config: Option<Config>,
    #[prost(string, tag = "3")]
    signer: String,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgUpdateClientConfigResponse {}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgDeleteClientCreator {
    #[prost(string, tag = "1")]
    client_id: String,
    #[prost(string, tag = "2")]
    signer: String,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgDeleteClientCreatorResponse {}

macro_rules! names {
    ($package:literal: $($name:ident)*) => {
        $(impl Name for $name {
            const PACKAGE: &'static str = $package;
            const NAME: &'static str = stringify!($name);

            fn type_url() -> String {
                format!("/{}", Self::full_name())
            }
        })*
    };
}

names!("ibc.core.client.v2":
    MsgRegisterCounterparty MsgRegisterCounterpartyResponse
    MsgUpdateClientConfig MsgUpdateClientConfigResponse
);
names!("ibc.core.client.v1": MsgDeleteClientCreator MsgDeleteClientCreatorResponse);

fn invalid_id(log: String) -> SdkError {
    SdkError::new("host", 2, format!("{log}: invalid identifier"))
}

fn check_client(signer: &str, id: &str) -> Result<()> {
    validate_signer(signer)?;
    client_identifier(id)?;
    parse_identifier(id).map(|_| ()).map_err(|_| {
        invalid_id(format!(
            "client ID {id} must be in valid format: {{string}}-{{number}}"
        ))
    })
}

pub(crate) fn validate_register(msg: &MsgRegisterCounterparty) -> Result<()> {
    let (id, counterparty) = (&msg.client_id, &msg.counterparty_client_id);
    validate_signer(&msg.signer)?;
    if msg.counterparty_merkle_prefix.is_empty() {
        let log = "counterparty messaging key cannot be empty";
        return Err(crate::ibc_v2::client_error(34, log));
    }
    client_identifier(id)?;
    client_identifier(counterparty)?;
    if parse_identifier(id).is_err() || parse_identifier(counterparty).is_err() {
        return Err(invalid_id(format!(
            "{id} and {counterparty} must be in valid format: {{string}}-{{number}}"
        )));
    }
    Ok(())
}

pub(crate) fn validate_config(msg: &MsgUpdateClientConfig) -> Result<()> {
    check_client(&msg.signer, &msg.client_id)?;
    let relayers = msg.config.as_ref().map(|c| c.allowed_relayers.as_slice());
    let relayers = relayers.unwrap_or_default();
    if relayers.len() > MAX_RELAYERS {
        return Err(sdk::error::internal(format!(
            "allowed relayers length must not exceed {MAX_RELAYERS} items"
        )));
    }
    for relayer in relayers {
        if sdk::address::acc_from_bech32(relayer).is_err() {
            let log = format!("invalid relayer address: {relayer}");
            return Err(sdk::error::internal(log));
        }
    }
    Ok(())
}

pub(crate) fn validate_delete_creator(msg: &MsgDeleteClientCreator) -> Result<()> {
    check_client(&msg.signer, &msg.client_id)
}

fn creator_key(id: &str) -> Vec<u8> {
    [host::client_store_prefix(id).as_bytes(), b"creator"].concat()
}

/// `GetClientCreator`: the address, which is empty for clients from before v10.
pub(super) fn creator(ctx: &mut Context<'_>, id: &str) -> Result<Vec<u8>> {
    Ok(ctx.get(STORE, &creator_key(id))?.unwrap_or_default())
}

fn address(signer: &str) -> Result<Vec<u8>> {
    sdk::address::acc_from_bech32(signer).map_err(|e| go_panic(e.log))
}

/// Go's `String` of an address.
pub(super) fn text(address: &[u8]) -> Result<String> {
    if address.is_empty() {
        return Ok(String::new());
    }
    x_auth::bech32(address)
}

pub(crate) fn register_counterparty(
    ctx: &mut Context<'_>,
    msg: &MsgRegisterCounterparty,
) -> Result<MsgRegisterCounterpartyResponse> {
    let id = &msg.client_id;
    let creator = creator(ctx, id)?;
    if creator != address(&msg.signer)? {
        return Err(ibc_errors::unauthorized(format!(
            "expected same signer as createClient submittor {}, got {}",
            text(&creator)?,
            msg.signer
        )));
    }
    let key = CounterpartyInfo::key(id);
    if ctx.get(STORE, &key)?.is_some_and(|bytes| !bytes.is_empty()) {
        return Err(ibc_errors::invalid_request(
            "cannot register counterparty once it is already set",
        ));
    }
    let counterparty = CounterpartyInfo {
        merkle_prefix: msg.counterparty_merkle_prefix.clone(),
        client_id: msg.counterparty_client_id.clone(),
    };
    ctx.set(STORE, key, counterparty.encode_to_vec())?;
    let next_sequence = format!("nextSequenceSend/{id}").into_bytes();
    ctx.set(STORE, next_sequence, 1u64.to_be_bytes().to_vec())?;
    Ok(MsgRegisterCounterpartyResponse {})
}

/// Fails unless governance or the client's creator sent the message.
fn check_creator(creator: &[u8], signer: &str, what: &str, id: &str) -> Result<()> {
    let governance = x_staking::msgs::gov_authority()?;
    if governance == signer || creator == address(signer)? {
        return Ok(());
    }
    Err(ibc_errors::unauthorized(format!(
        "authority {governance} or client creator {} is authorized to {what} for {id}, got {signer}",
        text(creator)?
    )))
}

pub(crate) fn update_config(
    ctx: &mut Context<'_>,
    msg: &MsgUpdateClientConfig,
) -> Result<MsgUpdateClientConfigResponse> {
    let id = &msg.client_id;
    let creator = creator(ctx, id)?;
    check_creator(&creator, &msg.signer, "update params", id)?;
    let config = msg.config.clone().unwrap_or_default();
    ctx.set(STORE, Config::key(id), config.encode_to_vec())?;
    Ok(MsgUpdateClientConfigResponse {})
}

pub(crate) fn delete_creator(
    ctx: &mut Context<'_>,
    msg: &MsgDeleteClientCreator,
) -> Result<MsgDeleteClientCreatorResponse> {
    let id = &msg.client_id;
    let creator = creator(ctx, id)?;
    if creator.is_empty() {
        let log = format!("creator for client {id} not found");
        return Err(ibc_errors::not_found(log));
    }
    check_creator(&creator, &msg.signer, "delete creator", id)?;
    ctx.delete(STORE, &creator_key(id))?;
    Ok(MsgDeleteClientCreatorResponse {})
}

fn unpack(any: Option<&Any>) -> Result<ClientState> {
    let any = any.ok_or_else(|| ibc_errors::unpack_any("protobuf Any message cannot be nil"))?;
    ClientState::from_any(any)
}

pub(crate) fn validate_software_upgrade(msg: &MsgIbcSoftwareUpgrade) -> Result<()> {
    validate_signer(&msg.signer)?;
    let is_wasm = |any: &Any| any.type_url == "/ibc.lightclients.wasm.v1.ClientState";
    let any = msg.upgraded_client_state.as_ref();
    if any.is_some_and(is_wasm) || !matches!(unpack(any)?, ClientState::Tendermint(_)) {
        return Err(client_errors::invalid_upgrade_client(
            "upgraded client state must be a Tendermint client",
        ));
    }
    x_upgrade::validate_plan(&msg.plan.clone().unwrap_or_default())
}

/// `IBCSoftwareUpgrade`: schedules an upgrade, with the light client that the
/// chain will have afterwards.
pub(crate) fn software_upgrade(
    ctx: &mut Context<'_>,
    msg: &MsgIbcSoftwareUpgrade,
) -> Result<MsgIbcSoftwareUpgradeResponse> {
    check_signer(&msg.signer)?;
    let plan = msg.plan.clone().unwrap_or_default();
    let ClientState::Tendermint(client) = unpack(msg.upgraded_client_state.as_ref())? else {
        return Err(go_panic("not a client that ValidateBasic allows"));
    };
    let client = tm::client_state_any(&tm::zero_custom_fields(&client));
    x_upgrade::schedule_upgrade(ctx, &plan).map_err(|e| e.wrap("failed to schedule upgrade"))?;
    let key = x_upgrade::upgraded_client_key(plan.height);
    ctx.set(x_upgrade::STORE_KEY, key, client.encode_to_vec())?;
    ctx.events.emit_all([
        event(
            "schedule_ibc_software_upgrade",
            [
                ("title", plan.name),
                ("upgrade_plan_height", plan.height.to_string()),
            ],
        ),
        event("message", [("module", "ibc_client")]),
    ]);
    Ok(MsgIbcSoftwareUpgradeResponse {})
}

/// The begin blocker of 02-client: the block before an upgrade stores what
/// clients on other chains need to verify the first one after it.
pub(crate) fn begin_block(ctx: &mut Context<'_>) -> Result<()> {
    let Some(plan) = x_upgrade::get_upgrade_plan(ctx)? else {
        return Ok(());
    };
    let client = x_upgrade::upgraded_client_key(plan.height);
    if ctx.get(x_upgrade::STORE_KEY, &client)?.is_none() || ctx.height() != plan.height - 1 {
        return Ok(());
    }
    let state = tm::consensus_state_any(&ConsensusState {
        timestamp: Some(ctx.header.time),
        root: None,
        next_validators_hash: ctx.header.next_validators_hash.clone(),
    });
    let key = x_upgrade::upgraded_cons_state_key(plan.height);
    ctx.set(x_upgrade::STORE_KEY, key, state.encode_to_vec())?;
    ctx.events.emit_all([
        event(
            "upgrade_chain",
            [
                ("upgrade_plan_height", plan.height.to_string()),
                ("upgrade_store", x_upgrade::STORE_KEY.to_owned()),
            ],
        ),
        event("message", [("module", "ibc_client")]),
    ]);
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn does_what_go_does_with_client_messages() {
        let fixtures = include_str!("../../testdata/client_messages.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }
}
