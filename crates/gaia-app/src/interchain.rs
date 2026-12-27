//! Interchain accounts (ICS-27) that accounts of this chain control on others.

pub(crate) mod accounts;
pub(crate) mod host;
mod json;
pub(crate) mod queries;

pub(crate) use json::registry;

pub(crate) use celestia_proto::ibc::applications::interchain_accounts::controller::v1::{
    MsgRegisterInterchainAccount, MsgRegisterInterchainAccountResponse, MsgSendTx,
    MsgSendTxResponse, MsgUpdateParams,
};
use celestia_proto::ibc::applications::interchain_accounts::controller::v1::{
    MsgUpdateParamsResponse, Params,
};
use celestia_proto::ibc::applications::interchain_accounts::v1::{
    InterchainAccountPacketData, Metadata,
};
use celestia_proto::ibc::core::channel::v1::{Channel, Counterparty, Order, Packet, State};
use celestia_proto::ibc::core::client::v1::Height;
use celestia_proto::ibc::core::connection::v1::ConnectionEnd;
use cosmwasm_std::Binary;
use prost::Message;
use sdk::error::{go_panic, sdk as errors};
use sdk::event::event;
use sdk::{Context, Result, SdkError};
use serde::{Deserialize, Serialize};
use x_ibc::errors::{
    channel as channel_errors, connection as connection_errors, ibc as ibc_errors,
};
use x_ibc::router::Acknowledgement;
use x_ibc::{channel, connection, host as identifiers};
use x_icahost::host::{metadata_from_version, metadata_json};

use crate::handshake::{self, Proposal};
use crate::router::Router;
use crate::transfer::callbacks::AccountPacket;
use crate::wasm::Contracts;
use crate::{ibc, params, unsupported, wasm};

const STORE: &str = "icacontroller";
const PARAMS: &[u8] = b"params";
const PORT_PREFIX: &str = "icacontroller-";
const HOST_PORT: &str = "icahost";
const VERSION: &str = "ics27-1";
const ENCODINGS: [&str; 2] = ["proto3", "proto3json"];
const TX_TYPE: &str = "sdk_multi_msg";
/// `EXECUTE_TX`, the only type of packet.
const EXECUTE: i32 = 1;
/// `MaxMemoCharLength`.
const MAX_MEMO: usize = 32_768;
/// `MaximumOwnerLength`.
const MAX_OWNER: usize = 2048;
/// `DefaultMaxAddrLength`.
const MAX_ADDRESS: usize = 128;
/// Whether an older kind of controller module gets the channel's callbacks.
/// Gaia has none.
const MIDDLEWARE_ENABLED: &[u8] = &[1];
const MIDDLEWARE_DISABLED: &[u8] = &[2];

fn error(code: u32, log: &str) -> SdkError {
    let description = match code {
        2 => "unknown data type",
        3 => "account already exist",
        5 => "invalid message sent to channel end",
        6 => "invalid outgoing data",
        8 => "interchain account not found",
        10 => "active channel already set for this owner",
        11 => "no active channel for this owner",
        12 => "invalid interchain accounts version",
        13 => "invalid account address",
        15 => "invalid controller port",
        16 => "invalid host port",
        17 => "timeout timestamp must be in the future",
        18 => "codec is not supported",
        19 => "invalid account reopening",
        _ => "interchain accounts",
    };
    SdkError::new("interchainaccounts", code, format!("{log}: {description}"))
}

/// A step of the handshake that this side of an interchain account does not take.
pub(crate) fn wrong_flow() -> SdkError {
    error(5, "channel handshake must be initiated by controller chain")
}

/// `MsgRegisterInterchainAccount.ValidateBasic`.
pub(crate) fn validate_register(msg: &MsgRegisterInterchainAccount) -> Result<()> {
    identifiers::connection_identifier_validator(&msg.connection_id)
        .map_err(|e| e.wrap("invalid connection ID"))?;
    if ![Order::Ordered as i32, Order::Unordered as i32].contains(&msg.ordering) {
        return Err(channel_errors::invalid_channel_ordering(
            channel::order_name(msg.ordering),
        ));
    }
    if msg.owner.trim().is_empty() {
        return Err(ibc_errors::invalid_address("owner address cannot be empty"));
    }
    if msg.owner.len() > MAX_OWNER {
        return Err(ibc_errors::invalid_address(format!(
            "owner address must not exceed {MAX_OWNER} bytes"
        )));
    }
    Ok(())
}

/// `RegisterInterchainAccount`: opens a channel for the account, which the
/// other chain creates when it answers.
pub(crate) fn register(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgRegisterInterchainAccount,
) -> Result<MsgRegisterInterchainAccountResponse> {
    let port = format!("{PORT_PREFIX}{}", msg.owner);
    let hop = msg.connection_id.as_str();
    let middleware = key("isMiddlewareEnabled", &port, hop);
    if ctx.get(STORE, &middleware)?.as_deref() == Some(MIDDLEWARE_ENABLED)
        && active_channel(ctx, &port, hop)?.is_none_or(|(_, state)| state != Some(State::Closed))
    {
        return Err(error(
            5,
            "channel is already active or a handshake is in flight",
        ));
    }
    ctx.set(STORE, middleware, MIDDLEWARE_DISABLED.to_vec())?;

    if let Some((id, Some(State::Open))) = active_channel(ctx, &port, hop)? {
        return Err(already_active(&id, &port));
    }
    ctx.set(STORE, format!("port/{port}").into_bytes(), vec![1])?;
    identifiers::port_identifier_validator(&port).map_err(|e| e.wrap("invalid port ID"))?;
    let channel = Channel {
        state: State::Init.into(),
        ordering: msg.ordering,
        counterparty: Some(Counterparty {
            port_id: HOST_PORT.into(),
            channel_id: String::new(),
        }),
        connection_hops: vec![hop.to_owned()],
        version: msg.version.clone(),
        upgrade_sequence: 0,
    };
    let opened = handshake::open_init(ctx, contracts, &port, &channel, open_init)?;
    Ok(MsgRegisterInterchainAccountResponse {
        channel_id: opened.channel_id,
        port_id: port,
    })
}

/// `InterchainAccountPacketData.ValidateBasic`.
fn validate_data(data: &InterchainAccountPacketData) -> Result<()> {
    let problem = if data.r#type == 0 {
        "packet data type cannot be unspecified"
    } else if data.data.is_empty() {
        "packet data cannot be empty"
    } else if data.memo.len() > MAX_MEMO {
        "packet data memo is too long"
    } else {
        return Ok(());
    };
    Err(error(6, problem).wrap("invalid interchain account packet data"))
}

/// `MsgSendTx.ValidateBasic`.
pub(crate) fn validate_send(msg: &MsgSendTx) -> Result<()> {
    identifiers::connection_identifier_validator(&msg.connection_id)
        .map_err(|e| e.wrap("invalid connection ID"))?;
    if msg.owner.trim().is_empty() {
        return Err(ibc_errors::invalid_address("owner address cannot be empty"));
    }
    if msg.owner.len() > MAX_OWNER {
        let log = format!("owner address must not exceed {MAX_OWNER} bytes");
        return Err(ibc_errors::invalid_address(log));
    }
    validate_data(&msg.packet_data.clone().unwrap_or_default())?;
    if msg.relative_timeout == 0 {
        return Err(ibc_errors::invalid_request(
            "relative timeout cannot be zero",
        ));
    }
    Ok(())
}

/// The message server's `SendTx`: sends messages for an account to run.
pub(crate) fn send(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgSendTx,
) -> Result<MsgSendTxResponse> {
    let port = format!("{PORT_PREFIX}{}", msg.owner);
    let now = u64::try_from(x_ibc::lightclients::tendermint::block_time(ctx))
        .map_err(|e| go_panic(e.to_string()))?;
    let timeout_timestamp = now.wrapping_add(msg.relative_timeout);
    check_enabled(ctx)?;
    let Some((id, Some(State::Open))) = active_channel(ctx, &port, &msg.connection_id)? else {
        let log = format!(
            "failed to retrieve active channel on connection {} for port {port}",
            msg.connection_id
        );
        return Err(error(11, &log));
    };
    if now >= timeout_timestamp {
        return Err(error(17, "the timeout overflows"));
    }
    let data = msg.packet_data.clone().unwrap_or_default();
    validate_data(&data)?;
    let packet = Packet {
        source_port: port,
        source_channel: id,
        data: encode_data(&data)?,
        timeout_height: Some(Height::default()),
        timeout_timestamp,
        ..Packet::default()
    };
    let packet = ibc::send_packet(ctx, contracts, packet)?;
    with_packet(ctx, &packet, |ctx, packet| packet.send(ctx))?;
    Ok(MsgSendTxResponse {
        sequence: packet.sequence,
    })
}

/// `InterchainAccountPacketData.GetBytes`. Go sends types that it does not know
/// as numbers.
fn encode_data(data: &InterchainAccountPacketData) -> Result<Vec<u8>> {
    #[derive(Serialize)]
    struct Data<'a> {
        r#type: serde_json::Value,
        data: Binary,
        memo: &'a str,
    }
    let kind = data.r#type;
    wasm::go_json(&Data {
        r#type: if kind == EXECUTE {
            "TYPE_EXECUTE_TX".into()
        } else {
            kind.into()
        },
        data: Binary::from(&*data.data),
        memo: &data.memo,
    })
    .map_err(|failure| failure.error)
}

/// The controller's `OnRecvPacket`: only the other chain runs messages.
pub(crate) fn refuse_packet(ctx: &mut Context<'_>, packet: &Packet) -> Acknowledgement {
    let error = error(5, "cannot receive packet on controller chain");
    ctx.events.emit(event(
        "ics27_packet",
        [
            ("module", "interchainaccounts".to_owned()),
            ("controller_channel_id", packet.destination_channel.clone()),
            ("success", "false".to_owned()),
            ("error", error.log.clone()),
        ],
    ));
    Acknowledgement::error(&error)
}

/// Does something with a packet as the callbacks middleware has it. That reads
/// the channel's version first, and ignores a packet without a channel.
fn with_packet(
    ctx: &mut Context<'_>,
    packet: &Packet,
    then: impl FnOnce(&mut Context<'_>, AccountPacket<'_>) -> Result<()>,
) -> Result<()> {
    #[derive(Deserialize)]
    struct Data {
        memo: String,
    }
    let (port, id) = (&packet.source_port, &packet.source_channel);
    let Some(channel) = channel::get_channel(ctx, port, id)? else {
        return Ok(());
    };
    let data: Data = serde_json::from_slice(&packet.data)
        .map_err(|e| unsupported(&format!("the data of an interchain account's packet ({e})")))?;
    let packet = AccountPacket {
        packet,
        memo: &data.memo,
        owner: port.strip_prefix(PORT_PREFIX).unwrap_or_default(),
        version: &channel.version,
    };
    then(ctx, packet)
}

/// The controller's `OnAcknowledgementPacket` with an acknowledgement, and
/// `OnTimeoutPacket` without one. They only tell a contract that asked for it.
pub(crate) fn settle_packet(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    packet: &Packet,
    acknowledgement: Option<&[u8]>,
    relayer: &str,
) -> Result<()> {
    check_enabled(ctx)?;
    hop_of(ctx, &packet.source_port, &packet.source_channel)?;
    with_packet(ctx, packet, |ctx, packet| {
        packet.settle(ctx, router, acknowledgement, relayer)
    })
}

fn key(prefix: &str, port: &str, connection: &str) -> Vec<u8> {
    format!("{prefix}/{port}/{connection}").into_bytes()
}

fn active_channel_id(
    ctx: &mut Context<'_>,
    port: &str,
    connection: &str,
) -> Result<Option<String>> {
    let id = ctx
        .get(STORE, &key("activeChannel", port, connection))?
        .unwrap_or_default();
    if id.is_empty() {
        return Ok(None);
    }
    String::from_utf8(id)
        .map(Some)
        .map_err(|e| errors::logic(e.to_string()))
}

/// The channel that the owner's account had last, and its state if it exists.
fn active_channel(
    ctx: &mut Context<'_>,
    port: &str,
    connection: &str,
) -> Result<Option<(String, Option<State>)>> {
    let Some(id) = active_channel_id(ctx, port, connection)? else {
        return Ok(None);
    };
    let state = channel::get_channel(ctx, port, &id)?.map(|channel| channel.state());
    Ok(Some((id, state)))
}

fn already_active(id: &str, port: &str) -> SdkError {
    error(
        10,
        &format!("existing active channel {id} for portID {port}"),
    )
}

fn get_connection(ctx: &mut Context<'_>, id: &str) -> Result<ConnectionEnd> {
    connection::get_connection(ctx, id)?.ok_or_else(|| connection_errors::connection_not_found(id))
}

pub(crate) fn update_params(
    ctx: &mut Context<'_>,
    msg: &MsgUpdateParams,
) -> Result<MsgUpdateParamsResponse> {
    params::check_signer(&msg.signer)?;
    let params = msg.params.unwrap_or_default();
    ctx.set(STORE, PARAMS.to_vec(), params.encode_to_vec())?;
    Ok(MsgUpdateParamsResponse {})
}

/// `GetParams`.
fn params(ctx: &mut Context<'_>) -> Result<Params> {
    let params = ctx
        .get(STORE, PARAMS)?
        .ok_or_else(|| go_panic("ica/controller params are not set in store"))?;
    Params::decode(params.as_slice()).map_err(|e| go_panic(e.to_string()))
}

fn check_enabled(ctx: &mut Context<'_>) -> Result<()> {
    if !params(ctx)?.controller_enabled {
        let log = "controller submodule is disabled";
        return Err(SdkError::new(STORE, 2, log.to_owned()));
    }
    Ok(())
}

fn check_port(port: &str) -> Result<()> {
    if !port.starts_with(PORT_PREFIX) {
        let log = format!("expected {PORT_PREFIX}{{owner-account-address}}, got {port}");
        return Err(error(15, &log));
    }
    Ok(())
}

fn default_metadata(controller_connection_id: String, host_connection_id: String) -> Metadata {
    Metadata {
        version: VERSION.into(),
        controller_connection_id,
        host_connection_id,
        address: String::new(),
        encoding: ENCODINGS[0].into(),
        tx_type: TX_TYPE.into(),
    }
}

/// The controller's `OnChanOpenInit`, which gives the channel's version.
pub(crate) fn open_init(ctx: &mut Context<'_>, proposal: &Proposal<'_>) -> Result<String> {
    check_enabled(ctx)?;
    let (port, hop) = (proposal.port, proposal.hop);
    check_port(port)?;
    let counterparty = &proposal.counterparty.port_id;
    if counterparty != HOST_PORT {
        let log = format!("expected {HOST_PORT}, got {counterparty}");
        return Err(error(16, &log));
    }
    let metadata = if proposal.version.trim().is_empty() {
        default_metadata(hop.into(), other_connection(ctx, hop)?)
    } else {
        metadata_from_version(proposal.version)?
    };
    validate_controller(ctx, hop, &metadata)?;

    if let Some(id) = active_channel_id(ctx, port, hop)? {
        reopen(ctx, port, &id, proposal.ordering, &metadata)?;
    }
    Ok(metadata_json(&metadata))
}

/// The controller's `OnChanOpenAck`: the other chain created the account.
pub(crate) fn open_ack(ctx: &mut Context<'_>, port: &str, id: &str, version: &str) -> Result<()> {
    check_enabled(ctx)?;
    check_port(port)?;
    let metadata = metadata_from_version(version)?;
    let controller = metadata.controller_connection_id.as_str();
    if let Some((id, Some(State::Open))) = active_channel(ctx, port, controller)? {
        return Err(already_active(&id, port));
    }
    let hop = hop_of(ctx, port, id)?;
    validate_controller(ctx, &hop, &metadata)?;
    if metadata.address.trim().is_empty() {
        return Err(error(13, "interchain account address cannot be empty"));
    }
    let address = metadata.address.clone().into_bytes();
    let active = key("activeChannel", port, controller);
    ctx.set(STORE, active, id.as_bytes().to_vec())?;
    ctx.set(STORE, key("owner", port, controller), address)?;
    // For the older kind of controller module.
    hop_of(ctx, port, id)?;
    Ok(())
}

/// The controller's `OnChanCloseConfirm`, which only looks for an older kind of
/// controller module.
pub(crate) fn close_confirm(ctx: &mut Context<'_>, port: &str, id: &str) -> Result<()> {
    hop_of(ctx, port, id).map(|_| ())
}

/// The connection of a channel.
fn hop_of(ctx: &mut Context<'_>, port: &str, id: &str) -> Result<String> {
    let channel = channel::get_channel(ctx, port, id)?.ok_or_else(|| {
        channel_errors::channel_not_found(format!("port ID ({port}) channel ID ({id})"))
    })?;
    Ok(channel
        .connection_hops
        .into_iter()
        .next()
        .unwrap_or_default())
}

/// The connection's identifier on the other chain.
fn other_connection(ctx: &mut Context<'_>, id: &str) -> Result<String> {
    let connection = get_connection(ctx, id)?;
    Ok(connection.counterparty.unwrap_or_default().connection_id)
}

/// `ValidateControllerMetadata`.
fn validate_controller(ctx: &mut Context<'_>, hop: &str, metadata: &Metadata) -> Result<()> {
    validate(ctx, hop, metadata, |other| (hop.to_owned(), other))
}

/// Validates what the two chains agree on. `connections` orders this chain's
/// connection and the other one, which it is given: the controller's is first.
fn validate(
    ctx: &mut Context<'_>,
    hop: &str,
    metadata: &Metadata,
    connections: impl FnOnce(String) -> (String, String),
) -> Result<()> {
    let Metadata {
        version,
        controller_connection_id: controller,
        host_connection_id: host,
        address,
        encoding,
        tx_type,
    } = metadata;
    if !ENCODINGS.contains(&encoding.as_str()) {
        let log = format!("unsupported encoding format {encoding}");
        return Err(error(18, &log));
    }
    if tx_type != TX_TYPE {
        let log = format!("unsupported transaction type {tx_type}");
        return Err(error(2, &log));
    }
    let expected = connections(other_connection(ctx, hop)?);
    for (expected, got) in [(expected.0, controller), (expected.1, host)] {
        if *got != expected {
            return Err(connection_errors::invalid_connection(format!(
                "expected {expected}, got {got}"
            )));
        }
    }
    if address.len() > MAX_ADDRESS || !address.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(error(13, "address must be alphanumeric and not too long"));
    }
    if version != VERSION {
        let log = format!("expected {VERSION}, got {version}");
        return Err(error(12, &log));
    }
    Ok(())
}

/// Checks that a new channel for an account is like the closed one before it.
fn reopen(
    ctx: &mut Context<'_>,
    port: &str,
    id: &str,
    ordering: i32,
    metadata: &Metadata,
) -> Result<()> {
    let missing = || go_panic(format!("active channel {id} does not exist"));
    let previous = channel::get_channel(ctx, port, id)?.ok_or_else(missing)?;
    if previous.state() != State::Closed {
        return Err(already_active(id, port));
    }
    if previous.ordering != ordering {
        return Err(channel_errors::invalid_channel_ordering(
            "order cannot change when reopening a channel",
        ));
    }
    // `GetAppVersion` reads it again.
    let version = channel::get_channel(ctx, port, id)?
        .ok_or_else(missing)?
        .version;
    let before = metadata_from_version(&version).map(|before| Metadata {
        address: metadata.address.clone(),
        ..before
    });
    if before.as_ref() != Ok(metadata) {
        return Err(error(
            12,
            "previous active channel metadata does not match provided version",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod json_tests;
#[cfg(test)]
mod packet_tests;
#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

    use celestia_proto::Any;
    use celestia_proto::ibc::core::client::v1::{Height, Params as ClientParams};
    use celestia_proto::ibc::core::connection::v1::{Counterparty as Peer, Version};
    use celestia_proto::ibc::lightclients::tendermint::v1::{ClientState, ConsensusState};
    use protobuf_wkt::{Duration, Timestamp};
    use sdk::store::{Kind, MultiStore};
    use sdk::{ExecMode, Header};
    use x_ibc::client;

    use super::*;

    const CLIENT: &str = "07-tendermint-7";
    const HOP: &str = "connection-1103";
    /// Of block 34470636.
    const OWNER: &str = "cosmos1mxxekeeeln5ptl604tq6rr6v60lk5c0uq4c83t";
    const AGREED: &str = concat!(
        r#"{"version":"ics27-1","controller_connection_id":"connection-1103","#,
        r#""host_connection_id":"connection-0","address":"","encoding":"proto3","#,
        r#""tx_type":"sdk_multi_msg"}"#
    );

    fn at(seconds: i64) -> Timestamp {
        Timestamp { seconds, nanos: 0 }
    }

    /// A chain with a connection, whose next channel is `channel-1949`.
    fn with_connection(check: impl FnOnce(&mut Context<'_>)) {
        crate::configure_shared_crates().unwrap();
        let mut stores = MultiStore::new();
        for store in [STORE, x_ibc::STORE_KEY] {
            stores.mount(store, Kind::Iavl).unwrap();
        }
        let header = Header {
            height: 10,
            time: at(100),
            ..Header::default()
        };
        let ctx = &mut Context::new(&mut stores, header, ExecMode::Finalize);
        let height = Height {
            revision_number: 0,
            revision_height: 5,
        };
        let period = |seconds| Some(Duration { seconds, nanos: 0 });
        let state = ClientState {
            chain_id: "other".into(),
            trusting_period: period(50),
            unbonding_period: period(60),
            max_clock_drift: period(1),
            frozen_height: Some(Height::default()),
            latest_height: Some(height),
            ..ClientState::default()
        };
        let consensus = ConsensusState {
            timestamp: Some(at(90)),
            ..ConsensusState::default()
        };
        let allowed = ClientParams {
            allowed_clients: vec!["07-tendermint".into()],
        };
        client::set_params(ctx, &allowed).unwrap();
        client::set_client_state(ctx, CLIENT, &Any::pack(&state)).unwrap();
        client::set_client_consensus_state(ctx, CLIENT, &height, &Any::pack(&consensus)).unwrap();
        let connection = ConnectionEnd {
            client_id: CLIENT.into(),
            versions: vec![Version {
                identifier: "1".into(),
                features: vec!["ORDER_ORDERED".into(), "ORDER_UNORDERED".into()],
            }],
            counterparty: Some(Peer {
                connection_id: "connection-0".into(),
                ..Peer::default()
            }),
            ..ConnectionEnd::default()
        };
        connection::set_connection(ctx, HOP, &connection).unwrap();
        channel::set_next_channel_sequence(ctx, 1949).unwrap();
        set_enabled(ctx, true);
        ctx.events.take();
        check(ctx);
    }

    fn set_enabled(ctx: &mut Context<'_>, controller_enabled: bool) {
        let params = Params { controller_enabled };
        ctx.set(STORE, PARAMS.to_vec(), params.encode_to_vec())
            .unwrap();
    }

    fn message(version: &str) -> MsgRegisterInterchainAccount {
        MsgRegisterInterchainAccount {
            owner: OWNER.into(),
            connection_id: HOP.into(),
            version: version.into(),
            ordering: Order::Unordered as i32,
        }
    }

    /// None, as the client is one of Tendermint.
    fn contracts() -> Contracts {
        Contracts::new(std::path::PathBuf::new())
    }

    /// The closed or open channel that an owner had before.
    fn set_previous(ctx: &mut Context<'_>, state: State) {
        let port = format!("{PORT_PREFIX}{OWNER}");
        register(ctx, &contracts(), &message("")).unwrap();
        let mut previous = channel::get_channel(ctx, &port, "channel-1949")
            .unwrap()
            .unwrap();
        previous.set_state(state);
        previous.version = AGREED.replace(r#""address":"""#, r#""address":"other1abc""#);
        channel::set_channel(ctx, &port, "channel-1949", &previous).unwrap();
        ctx.set(
            STORE,
            key("activeChannel", &port, HOP),
            b"channel-1949".to_vec(),
        )
        .unwrap();
    }

    #[test]
    fn opens_a_channel_as_mainnet_did() {
        with_connection(|ctx| {
            let response = register(ctx, &contracts(), &message("")).unwrap();
            let port = format!("{PORT_PREFIX}{OWNER}");
            assert_eq!(response.channel_id, "channel-1949");
            assert_eq!(response.port_id, port);
            let events = ctx.events.take();
            let attributes: Vec<_> = events[0]
                .attributes
                .iter()
                .map(|a| (a.key.as_str(), a.value.as_str()))
                .collect();
            assert_eq!(events[0].r#type, "channel_open_init");
            assert_eq!(
                attributes,
                [
                    ("port_id", port.as_str()),
                    ("channel_id", "channel-1949"),
                    ("counterparty_port_id", "icahost"),
                    ("connection_id", HOP),
                    ("version", AGREED),
                ]
            );
            assert_eq!(events[1].r#type, "message");
            assert_eq!(events.len(), 2);
            let opened = channel::get_channel(ctx, &port, "channel-1949").unwrap();
            assert_eq!(opened.unwrap().state(), State::Init);
            let next = register(ctx, &contracts(), &message(AGREED)).unwrap();
            assert_eq!(next.channel_id, "channel-1950");
        });
    }

    #[test]
    fn rejects_versions_that_do_not_fit() {
        for (from, to, codespace, code) in [
            ("ics27-1", "ics27-2", "interchainaccounts", 12),
            (r#""proto3""#, r#""amino""#, "interchainaccounts", 18),
            ("sdk_multi_msg", "other", "interchainaccounts", 2),
            (
                r#""address":"""#,
                r#""address":"a b""#,
                "interchainaccounts",
                13,
            ),
            ("connection-0", "connection-1", "connection", 8),
        ] {
            with_connection(|ctx| {
                let version = AGREED.replace(from, to);
                let error = register(ctx, &contracts(), &message(&version)).unwrap_err();
                assert_eq!((error.codespace, error.code), (codespace, code), "{to}");
            });
        }
        with_connection(|ctx| {
            set_enabled(ctx, false);
            let error = register(ctx, &contracts(), &message("")).unwrap_err();
            assert_eq!((error.codespace, error.code), ("icacontroller", 2));
        });
    }

    #[test]
    fn only_a_closed_channel_can_be_replaced() {
        with_connection(|ctx| {
            set_previous(ctx, State::Closed);
            let response = register(ctx, &contracts(), &message("")).unwrap();
            assert_eq!(response.channel_id, "channel-1950");
            let mut ordered = message("");
            ordered.set_ordering(Order::Ordered);
            let error = register(ctx, &contracts(), &ordered).unwrap_err();
            assert_eq!((error.codespace, error.code), ("channel", 6));
            let encoding = AGREED.replace(r#""proto3""#, r#""proto3json""#);
            let error = register(ctx, &contracts(), &message(&encoding)).unwrap_err();
            assert_eq!((error.codespace, error.code), ("interchainaccounts", 12));
        });
        for state in [State::Open, State::Init] {
            with_connection(|ctx| {
                set_previous(ctx, state);
                let error = register(ctx, &contracts(), &message("")).unwrap_err();
                assert_eq!((error.codespace, error.code), ("interchainaccounts", 10));
            });
        }
    }

    #[test]
    fn checks_the_message() {
        validate_register(&message("")).unwrap();
        let mut unordered = message("");
        unordered.ordering = 0;
        assert_eq!(validate_register(&unordered).unwrap_err().code, 6);
        let mut owner = message("");
        owner.owner = " ".into();
        assert_eq!(validate_register(&owner).unwrap_err().code, 5);
        let mut connection = message("");
        connection.connection_id = "a/b".into();
        assert!(validate_register(&connection).is_err());
    }
}
