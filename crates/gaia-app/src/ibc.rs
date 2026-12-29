//! ibc-go v10 core: client updates and packets.
//!
//! The shared `x/ibc` ports v8, which reads other keys and so uses another
//! amount of gas. Its light client, storage and proofs are the same.

/// Gaia's host rules apply to messages and queries, including nested client IDs.
pub(crate) const HOST: cosmos_sdk_ibc::IbcGo =
    cosmos_sdk_ibc::IbcGo::for_release(crate::MODULES.ibc).expect("Gaia v29 requires an IBC host");

pub(crate) mod clients;
pub(crate) mod light_clients;
#[cfg(test)]
mod proofs;
pub(crate) mod queries;
mod recover;
mod redundant;
mod upgrade;
mod validate;

pub(crate) use recover::{MsgRecoverClient, recover_client};
pub(crate) use redundant::check_redundant;
pub(crate) use upgrade::{MsgUpgradeClient, check_later, read_as, upgrade_client};
pub(crate) use validate::{as_in_v10, client_identifier, connection_counterparty, validate_basic};

use std::borrow::Cow;

use celestia_core_proto::abci::Event;
use celestia_proto::Any;
use celestia_proto::ibc::core::channel::v1::{
    Channel, Counterparty, MsgAcknowledgementResponse, MsgRecvPacketResponse,
    MsgTimeoutOnCloseResponse, MsgTimeoutResponse, Order, Packet, ResponseResultType, State,
};
pub(crate) use celestia_proto::ibc::core::channel::v1::{
    MsgAcknowledgement, MsgRecvPacket, MsgTimeout, MsgTimeoutOnClose,
};
use celestia_proto::ibc::core::client::v1::{
    Height, MsgSubmitMisbehaviourResponse, MsgUpdateClientResponse,
};
pub(crate) use celestia_proto::ibc::core::client::v1::{MsgSubmitMisbehaviour, MsgUpdateClient};
use celestia_proto::ibc::core::connection::v1::{ConnectionEnd, State as ConnectionState};
use celestia_proto::ibc::lightclients::tendermint::v1::ClientState as TendermintState;
use prost::Message;
use sdk::context::Checkpoint;
use sdk::error::go_panic;
use sdk::event::event;
use sdk::{Context, Result, SdkError};
use x_ibc::client::{ClientMessage, ClientState};
use x_ibc::errors::{
    channel as channel_errors, client as client_errors, connection as connection_errors,
};
use x_ibc::lightclients::tendermint as tm;
use x_ibc::{channel, client, commitment, connection, height, host};

use self::light_clients::LightClient;
use crate::handshake::{Module, module_of};
use crate::ibc_v2::go_bytes;
use crate::router::Router;
use crate::wasm::Contracts;
use crate::wasm::light_client::{self, WasmClient};
use crate::{interchain, ratelimit, transfer, unsupported};

const STORE: &str = x_ibc::STORE_KEY;
pub(crate) const TENDERMINT: &str = "07-tendermint";
const ACKNOWLEDGED: &str = "acknowledge_packet";
const TIMEOUT: (&str, &str) = (
    "timeout packet verification failed",
    "timeout packet callback failed",
);
const TIMEOUT_ON_CLOSE: (&str, &str) = (
    "timeout on close packet verification failed",
    "timeout on close callback failed",
);

/// `ClientKeeper.Route`, for a client of the type `expected`.
pub(crate) fn route_to(ctx: &mut Context<'_>, client_id: &str, expected: &str) -> Result<()> {
    let client_type = parse_identifier(client_id)
        .map_err(|e| e.wrap(format!("unable to parse client identifier {client_id}")))?;
    if !client::is_allowed_client(&client::get_params(ctx)?, client_type) {
        return Err(client_errors::invalid_client_type(format!(
            "client ({client_id}) type {client_type} is not in the allowed client list"
        )));
    }
    match client_type {
        _ if client_type == expected => Ok(()),
        TENDERMINT | light_client::CLIENT_TYPE | client::LOCALHOST_CLIENT_ID => {
            Err(unsupported(&format!("the light client {client_id}")))
        }
        _ => Err(SdkError::new(
            client_errors::CODESPACE,
            32,
            format!("{client_id}: light client module route not found"),
        )),
    }
}

pub(crate) fn route(ctx: &mut Context<'_>, client_id: &str) -> Result<()> {
    route_to(ctx, client_id, TENDERMINT)
}

/// The same for a client of any module that Gaia has.
fn route_any(ctx: &mut Context<'_>, client_id: &str) -> Result<()> {
    let known = [light_client::CLIENT_TYPE, client::LOCALHOST_CLIENT_ID];
    let expected = client_type(client_id).filter(|found| known.contains(found));
    route_to(ctx, client_id, expected.unwrap_or(TENDERMINT))
}

/// The Tendermint module's `getClientState`.
fn tendermint_state(ctx: &mut Context<'_>, client_id: &str) -> Result<Option<TendermintState>> {
    let Some(state) = client::get_client_state(ctx, client_id)? else {
        return Ok(None);
    };
    if light_client::is_state(&state) {
        // The other module's client, as a substitute for one of this module.
        let log = "cannot convert *types.ClientState into *tendermint.ClientState";
        return Err(go_panic(log));
    }
    match ClientState::from_any(&state).map_err(|e| go_panic(e.log))? {
        ClientState::Tendermint(state) => Ok(Some(*state)),
        _ => Err(unsupported(&format!("the light client {client_id}"))),
    }
}

pub(crate) fn client_state(ctx: &mut Context<'_>, client_id: &str) -> Result<TendermintState> {
    match tendermint_state(ctx, client_id)? {
        Some(state) => Ok(state),
        None => Err(client_errors::client_not_found(client_id)),
    }
}

/// The client's type, if the identifier is valid.
pub(crate) fn client_type(id: &str) -> Option<&str> {
    parse_identifier(id).ok()
}

/// `ParseClientIdentifier`: the client's type.
fn parse_identifier(id: &str) -> Result<&str> {
    if id == client::LOCALHOST_CLIENT_ID {
        return Ok(id);
    }
    let invalid = || {
        let log = format!(
            "invalid client identifier {id} is not in format: `{{client-type}}-{{N}}`: \
             invalid identifier"
        );
        SdkError::new("host", 2, log)
    };
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let (name, sequence) = id.rsplit_once('-').ok_or_else(invalid)?;
    let is_valid = name.starts_with(is_word)
        && name.ends_with(is_word)
        && name.chars().all(|c| is_word(c) || c == '-')
        && (1..=20).contains(&sequence.len())
        && sequence.bytes().all(|c| c.is_ascii_digit());
    if !is_valid {
        return Err(invalid());
    }
    if sequence.parse::<u64>().is_err() {
        return Err(x_ibc::errors::unregistered(format!(
            "failed to parse client identifier sequence: \
             strconv.ParseUint: parsing \"{sequence}\": value out of range"
        )));
    }
    Ok(name)
}

/// `exported.Status`. A client in `CosmWasm` can return any text, which ends up
/// in errors, and with them in the acknowledgements of forwarded packets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Status(Cow<'static, str>);

impl Status {
    pub(crate) const ACTIVE: Self = Self(Cow::Borrowed("Active"));
    pub(crate) const UNKNOWN: Self = Self(Cow::Borrowed("Unknown"));
    pub(crate) const UNAUTHORIZED: Self = Self(Cow::Borrowed("Unauthorized"));

    pub(crate) fn new(status: String) -> Self {
        Self(Cow::Owned(status))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// `GetClientStatus`, for a client of any type.
pub(crate) fn client_status(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    id: &str,
) -> Result<Status> {
    let Some(client_type) = client_type(id) else {
        return Ok(Status::UNAUTHORIZED);
    };
    if !client::is_allowed_client(&client::get_params(ctx)?, client_type) {
        return Ok(Status::UNAUTHORIZED);
    }
    match client_type {
        TENDERMINT => status(ctx, id),
        light_client::CLIENT_TYPE => WasmClient { contracts, id }.status(ctx),
        client::LOCALHOST_CLIENT_ID => Ok(Status::ACTIVE),
        _ => Ok(Status::UNAUTHORIZED),
    }
}

/// Finds a client and checks that its status is active, before `doing`
/// something with it.
fn active_client(ctx: &mut Context<'_>, doing: &str, client_id: &str) -> Result<()> {
    route(ctx, client_id)?;
    let status = status(ctx, client_id)?;
    check_active(doing, client_id, &status)
}

/// The same for connections and channels, which have other errors.
pub(crate) fn check_status(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    client_id: &str,
) -> Result<()> {
    let status = client_status(ctx, contracts, client_id)?;
    if status == Status::ACTIVE {
        return Ok(());
    }
    Err(client_errors::client_not_active(format!(
        "client ({client_id}) status is {}",
        status.as_str()
    )))
}

pub(crate) fn status(ctx: &mut Context<'_>, client_id: &str) -> Result<Status> {
    match tendermint_state(ctx, client_id)? {
        Some(state) => {
            let status = tm::status(ctx, client_id, &state)?;
            Ok(Status(Cow::Borrowed(status.as_str())))
        }
        None => Ok(Status::UNKNOWN),
    }
}

pub(crate) fn check_active(doing: &str, client_id: &str, status: &Status) -> Result<()> {
    if *status == Status::ACTIVE {
        return Ok(());
    }
    Err(client_errors::client_not_active(format!(
        "cannot {doing} client ({client_id}) with status {}",
        status.as_str()
    )))
}

/// `MsgUpdateClient.ValidateBasic` with a message for a client of 08-wasm.
/// `None` for messages for other clients.
pub(crate) fn validate_wasm_update(
    id: &str,
    message: Option<&Any>,
    signer: &str,
) -> Option<Result<()>> {
    let message = light_client::client_message(message).transpose()?;
    let signer = sdk::address::acc_from_bech32_go_v(signer).map_err(|e| {
        x_ibc::errors::ibc::invalid_address(format!("string could not be parsed as address: {e}"))
    });
    Some(signer.and(message).and_then(|_| client_identifier(id)))
}

pub(crate) fn update_client(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgUpdateClient,
) -> Result<MsgUpdateClientResponse> {
    check_relayer(ctx, &msg.client_id, &msg.signer)?;
    update(ctx, contracts, &msg.client_id, msg.client_message.as_ref())?;
    Ok(MsgUpdateClientResponse {})
}

/// Does the same as `update_client`, except that anyone may send it.
pub(crate) fn submit_misbehaviour(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgSubmitMisbehaviour,
) -> Result<MsgSubmitMisbehaviourResponse> {
    update(ctx, contracts, &msg.client_id, msg.misbehaviour.as_ref())?;
    Ok(MsgSubmitMisbehaviourResponse {})
}

/// The keeper's `UpdateClient`.
fn update(ctx: &mut Context<'_>, contracts: &Contracts, id: &str, any: Option<&Any>) -> Result<()> {
    let message = AnyClientMessage::unpack(any)?;
    route_any(ctx, id)?;
    let (client_type, heights) = match client_type(id) {
        Some(client::LOCALHOST_CLIENT_ID) => return Err(localhost_update()),
        Some(light_client::CLIENT_TYPE) => {
            let client = WasmClient { contracts, id };
            let status = client.status(ctx)?;
            check_active("update", id, &status)?;
            let message = message.for_contract(ctx, client)?;
            (light_client::CLIENT_TYPE, client.update(ctx, &message)?)
        }
        _ => (TENDERMINT, update_tendermint(ctx, id, &message)?),
    };
    let mut attributes = vec![
        ("client_id", id.to_owned()),
        ("client_type", client_type.to_owned()),
    ];
    let name = if let Some(heights) = heights {
        let heights: Vec<String> = heights.iter().map(height::to_string).collect();
        let first = heights.first().cloned().unwrap_or_default();
        attributes.push(("consensus_height", first));
        attributes.push(("consensus_heights", heights.join(",")));
        "update_client"
    } else {
        "client_misbehaviour"
    };
    ctx.events.emit_all([
        event(name, attributes),
        event("message", [("module", "ibc_client")]),
    ]);
    Ok(())
}

/// The configuration that IBC v2 has for a client.
#[derive(Clone, PartialEq, Message)]
pub(crate) struct Config {
    #[prost(string, repeated, tag = "1")]
    allowed_relayers: Vec<String>,
}

impl Config {
    fn key(client: &str) -> Vec<u8> {
        [host::client_store_prefix(client).as_bytes(), b"config"].concat()
    }

    /// `GetConfig`.
    pub(crate) fn load(ctx: &mut Context<'_>, client: &str) -> Result<Self> {
        let config = ctx.get(STORE, &Self::key(client))?.unwrap_or_default();
        Self::decode(config.as_slice()).map_err(|e| go_panic(e.to_string()))
    }
}

/// `Config.IsAllowedRelayer`: a client can have a list of who may update it.
pub(crate) fn check_relayer(ctx: &mut Context<'_>, id: &str, signer: &str) -> Result<()> {
    let config = Config::load(ctx, id)?;
    if config.allowed_relayers.is_empty() {
        return Ok(());
    }
    let parse =
        |address: &str| sdk::address::acc_from_bech32(address).map_err(|error| go_panic(error.log));
    let relayer = parse(signer)?;
    for allowed in &config.allowed_relayers {
        if parse(allowed)? == relayer {
            return Ok(());
        }
    }
    Err(x_ibc::errors::ibc::unauthorized(format!(
        "relayer {signer} is not authorized to update client {id}"
    )))
}

/// A message for a client, which may be of another type than the client.
enum AnyClientMessage {
    Contract(light_client::ClientMessage),
    Other(ClientMessage),
}

impl AnyClientMessage {
    /// `UnpackClientMessage`.
    fn unpack(any: Option<&Any>) -> Result<Self> {
        Ok(match light_client::client_message(any)? {
            Some(message) => Self::Contract(message),
            None => Self::Other(ClientMessage::from_any(any)?),
        })
    }

    /// The type of the message in Go.
    fn go_type(&self) -> &'static str {
        match self {
            Self::Contract(_) => "*types.ClientMessage",
            Self::Other(message) => message.go_type(),
        }
    }

    /// What `VerifyClientMessage` of 08-wasm does before it asks the contract.
    fn for_contract(
        self,
        ctx: &mut Context<'_>,
        client: WasmClient<'_>,
    ) -> Result<light_client::ClientMessage> {
        let got = self.go_type();
        if let Self::Contract(message) = self {
            return Ok(message);
        }
        client.state(ctx)?;
        Err(x_ibc::errors::ibc::invalid_type(format!(
            "expected type: *types.ClientMessage, got: {got}"
        )))
    }

    /// The message if it is for a Tendermint client.
    fn for_tendermint(&self) -> Option<&tm::ClientMessage> {
        match self {
            Self::Other(ClientMessage::Tendermint(message)) => Some(message),
            _ => None,
        }
    }
}

fn localhost_update() -> SdkError {
    client_errors::update_client_failed(
        "client message verification is unsupported by the localhost client",
    )
}

/// The new heights, or `None` if the message proves misbehaviour.
fn update_tendermint(
    ctx: &mut Context<'_>,
    id: &str,
    message: &AnyClientMessage,
) -> Result<Option<Vec<Height>>> {
    let status = status(ctx, id)?;
    check_active("update", id, &status)?;
    let state = client_state(ctx, id)?;
    let message = message
        .for_tendermint()
        .ok_or_else(|| client_errors::invalid_client_type(""))?;
    tm::verify_client_message(ctx, id, &state, message)?;
    // Go loads the state again for each step, which costs gas.
    client_state(ctx, id)?;
    let misbehaves = tm::check_for_misbehaviour(ctx, id, message)?;
    let state = client_state(ctx, id)?;
    if misbehaves {
        tm::update_state_on_misbehaviour(ctx, id, &state)?;
        return Ok(None);
    }
    tm::update_state(ctx, id, &state, message).map(Some)
}

/// What the other chain has at a key, or that it has nothing there.
#[derive(Clone, Copy)]
pub(crate) struct Claim<'a> {
    /// What it is about, for errors.
    pub(crate) what: &'static str,
    pub(crate) key: &'a [u8],
    pub(crate) value: Option<&'a [u8]>,
}

/// Verifies a claim for a packet.
fn verify(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    connection: &ConnectionEnd,
    claim: Claim<'_>,
    proof: (&[u8], &Height),
) -> Result<()> {
    let block_time = connection::get_params(ctx)?.max_expected_time_per_block;
    let delay = connection.delay_period;
    let delays = (delay, block_delay(delay, block_time));
    verify_after(ctx, contracts, connection, delays, claim, proof)
}

/// `getBlockDelay`, which divides floating-point numbers.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "as in Go"
)]
fn block_delay(delay: u64, block_time: u64) -> u64 {
    const TOO_LARGE: f64 = 18_446_744_073_709_551_616.0;
    if block_time == 0 {
        return 0;
    }
    let blocks = (delay as f64 / block_time as f64).ceil();
    // What amd64 makes of it in Go.
    if blocks >= TOO_LARGE {
        return 1 << 63;
    }
    blocks as u64
}

/// `VerifyChannelState`: that the other chain has this channel.
pub(crate) fn verify_channel(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    connection: &ConnectionEnd,
    (port, id): (&str, &str),
    expected: &Channel,
    proof: (&[u8], &Height),
) -> Result<()> {
    let claim = Claim {
        what: "channel state",
        key: &host::channel_key(port, id),
        value: Some(&expected.encode_to_vec()),
    };
    verify_after(ctx, contracts, connection, (0, 0), claim, proof)
}

/// [`verify`] once a time and a number of blocks have passed since the client
/// got the proof's height.
pub(crate) fn verify_after(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    connection: &ConnectionEnd,
    delays: (u64, u64),
    claim: Claim<'_>,
    proof: (&[u8], &Height),
) -> Result<()> {
    let Claim { what, key, value } = claim;
    let counterparty = connection.counterparty.clone().unwrap_or_default();
    let prefix = commitment::apply_prefix(counterparty.prefix.as_ref(), &[])?.key_path;
    let mut path: Vec<Vec<u8>> = prefix
        .iter()
        .map(|name| gostr::to_go_bytes(name).into_owned())
        .collect();
    path.push(key.to_vec());
    let id = connection.client_id.as_str();
    LightClient { contracts, id }
        .verify(ctx, delays, proof, path, value)
        .map_err(|e| e.wrap(format!("failed {what} verification for client ({id})")))
}

/// What is done with a client that proves a value, or that there is none.
pub(crate) fn verifying(value: Option<&[u8]>) -> &'static str {
    match value {
        Some(_) => "call verify membership on",
        None => "call verify non membership on",
    }
}

/// The events of a packet, with its data unless it is acknowledged.
fn packet_event(name: &str, packet: &Packet, channel: &Channel, ack: Option<&[u8]>) -> [Event; 2] {
    let connection = channel.connection_hops.first().cloned().unwrap_or_default();
    let timeout_height = packet.timeout_height.unwrap_or_default();
    let mut attributes = vec![];
    if name != ACKNOWLEDGED {
        attributes.push(("packet_data_hex", hex::encode(&packet.data)));
    }
    attributes.extend([
        ("packet_timeout_height", height::to_string(&timeout_height)),
        (
            "packet_timeout_timestamp",
            packet.timeout_timestamp.to_string(),
        ),
        ("packet_sequence", packet.sequence.to_string()),
        ("packet_src_port", packet.source_port.clone()),
        ("packet_src_channel", packet.source_channel.clone()),
        ("packet_dst_port", packet.destination_port.clone()),
        ("packet_dst_channel", packet.destination_channel.clone()),
    ]);
    if let Some(ack) = ack {
        attributes.push(("packet_ack_hex", hex::encode(ack)));
    }
    let order = channel::order_name(channel.ordering).into_owned();
    attributes.push(("packet_channel_ordering", order));
    attributes.push(("packet_connection", connection.clone()));
    attributes.push(("connection_id", connection));
    [
        event(name, attributes),
        event("message", [("module", "ibc_channel")]),
    ]
}

fn open_channel(ctx: &mut Context<'_>, port: &str, id: &str) -> Result<Channel> {
    let channel = find_channel(ctx, port, id)?;
    check_open(&channel)?;
    Ok(channel)
}

fn find_channel(ctx: &mut Context<'_>, port: &str, id: &str) -> Result<Channel> {
    channel::get_channel(ctx, port, id)?.ok_or_else(|| channel_errors::channel_not_found(id))
}

pub(crate) fn connection_of(ctx: &mut Context<'_>, channel: &Channel) -> Result<ConnectionEnd> {
    let hop = channel.connection_hops.first().cloned().unwrap_or_default();
    connection::get_connection(ctx, &hop)?
        .ok_or_else(|| connection_errors::connection_not_found(&hop))
}

pub(crate) fn check_connected(connection: &ConnectionEnd) -> Result<()> {
    if connection.state != i32::from(ConnectionState::Open) {
        return Err(connection_errors::invalid_connection_state(format!(
            "connection state is not OPEN (got {})",
            connection.state().as_str_name()
        )));
    }
    Ok(())
}

pub(crate) fn open_connection(ctx: &mut Context<'_>, channel: &Channel) -> Result<ConnectionEnd> {
    let connection = connection_of(ctx, channel)?;
    check_connected(&connection)?;
    Ok(connection)
}

/// `ChannelKeeper.SendPacket`. Completes the packet.
pub(crate) fn send_packet(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    mut packet: Packet,
) -> Result<Packet> {
    let (port, id) = (packet.source_port.clone(), packet.source_channel.clone());
    let channel = open_channel(ctx, &port, &id)?;
    let sequence = channel::get_next_sequence_send(ctx, &port, &id)?.ok_or_else(|| {
        channel_errors::sequence_send_not_found(format!(
            "source port: {port}, source channel: {id}"
        ))
    })?;
    let counterparty = channel.counterparty.clone().unwrap_or_default();
    packet.sequence = sequence;
    packet.destination_port = counterparty.port_id;
    packet.destination_channel = counterparty.channel_id;
    channel::validate_packet_for(HOST, &packet)
        .map_err(|e| e.wrap("constructed packet failed basic validation"))?;

    let client = connection_of(ctx, &channel)?.client_id;
    let light_client = LightClient {
        contracts,
        id: &client,
    };
    let status = light_client.status(ctx)?;
    check_active("send packet using", &client, &status)?;
    let latest = light_client.latest_height(ctx)?;
    if height::is_zero(&latest) {
        return Err(client_errors::invalid_height(format!(
            "cannot send packet using client ({client}) with zero height"
        )));
    }
    let latest_time = light_client.timestamp_at_height(ctx, &latest)?;
    let timeout_height = packet.timeout_height.unwrap_or_default();
    if height::timeout_elapsed(
        &timeout_height,
        packet.timeout_timestamp,
        &latest,
        latest_time,
    ) {
        let error = elapsed_error(
            &timeout_height,
            packet.timeout_timestamp,
            &latest,
            latest_time,
        );
        return Err(error.wrap("invalid packet timeout"));
    }

    channel::set_next_sequence_send(ctx, &port, &id, sequence.wrapping_add(1))?;
    let commitment = channel::commit_packet(&packet);
    channel::set_packet_commitment(ctx, &port, &id, sequence, &commitment)?;
    ctx.events
        .emit_all(packet_event("send_packet", &packet, &channel, None));
    Ok(packet)
}

fn check_version(channel: &Channel) -> Result<()> {
    let version = &channel.version;
    if version == transfer::VERSION {
        return Ok(());
    }
    Err(unsupported(&format!("the channel version {version}")))
}

/// A timeout and where the other chain is, by height or by time.
fn timeout_text(
    by_height: bool,
    (timeout, current): (&Height, &Height),
    (timeout_time, now): (u64, u64),
) -> String {
    if by_height {
        let [current, timeout] = [current, timeout].map(height::to_string);
        return format!("current height: {current}, timeout height {timeout}");
    }
    format!("current timestamp: {now}, timeout timestamp {timeout_time}")
}

/// `ErrTimeoutElapsed`.
fn elapsed_error(timeout: &Height, timeout_time: u64, current: &Height, now: u64) -> SdkError {
    let by_height = height::timeout_elapsed(timeout, 0, current, 0);
    let log = timeout_text(by_height, (timeout, current), (timeout_time, now));
    channel_errors::timeout_elapsed(log)
}

/// Fails for a packet that is not the next one of an ordered channel. `what` is
/// done with it.
fn check_order(what: &str, sequence: u64, next: u64) -> Result<()> {
    if sequence != next {
        return Err(channel_errors::packet_sequence_out_of_order(format!(
            "packet sequence ≠ next {what} sequence ({sequence} ≠ {next})"
        )));
    }
    Ok(())
}

/// Fails for a packet whose `side`, a port and a channel, is not the other end
/// of our channel.
fn check_side(side: &str, (port, id): (&str, &str), channel: &Channel) -> Result<()> {
    let counterparty = channel.counterparty.clone().unwrap_or_default();
    for (what, given, expected) in [
        ("port", port, &counterparty.port_id),
        ("channel", id, &counterparty.channel_id),
    ] {
        if given != expected {
            return Err(channel_errors::invalid_packet(format!(
                "packet {side} {what} doesn't match the counterparty's {what} \
                 ({given} ≠ {expected})"
            )));
        }
    }
    Ok(())
}

/// The channel that a packet was sent through.
fn source_channel(ctx: &mut Context<'_>, packet: &Packet) -> Result<Channel> {
    let (port, id) = (&packet.source_port, &packet.source_channel);
    channel::get_channel(ctx, port, id)?.ok_or_else(|| {
        channel_errors::channel_not_found(format!("port ID ({port}) channel ID ({id})"))
    })
}

fn check_open(channel: &Channel) -> Result<()> {
    if channel.state != i32::from(State::Open) {
        return Err(channel_errors::invalid_channel_state(format!(
            "channel is not OPEN (got {})",
            channel::state_name(channel.state)
        )));
    }
    Ok(())
}

/// `ChannelKeeper.AcknowledgePacket`: whether the packet was still pending.
fn settle(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    packet: &Packet,
    msg: &MsgAcknowledgement,
) -> Result<bool> {
    let (port, id) = (&packet.source_port, &packet.source_channel);
    let channel = source_channel(ctx, packet)?;
    check_open(&channel)?;
    let destination = (&*packet.destination_port, &*packet.destination_channel);
    check_side("destination", destination, &channel)?;
    let connection = open_connection(ctx, &channel)?;
    let commitment = channel::get_packet_commitment(ctx, port, id, packet.sequence)?;
    if commitment.is_empty() {
        return Ok(false);
    }
    if channel::ack_marshalling_mismatch(&msg.acknowledgement) {
        return Err(channel_errors::invalid_acknowledgement(
            "acknowledgement marshalling error",
        ));
    }
    let ours = channel::commit_packet(packet);
    if commitment != ours {
        let [ours, commitment] = [&ours, &commitment].map(|bytes| go_bytes(bytes));
        return Err(channel_errors::invalid_packet(format!(
            "commitment bytes are not equal: got ({ours}), expected ({commitment})"
        )));
    }
    let key = host::packet_acknowledgement_key(
        &packet.destination_port,
        &packet.destination_channel,
        packet.sequence,
    );
    let value = channel::commit_acknowledgement(&msg.acknowledgement);
    let proof_height = msg.proof_height.unwrap_or_default();
    let claim = Claim {
        what: "packet acknowledgement",
        key: &key,
        value: Some(&value),
    };
    let proof = (&*msg.proof_acked, &proof_height);
    verify(ctx, contracts, &connection, claim, proof)?;
    if channel.ordering() == Order::Ordered {
        let next = channel::get_next_sequence_ack(ctx, port, id)?.ok_or_else(|| {
            channel_errors::sequence_ack_not_found(format!(
                "source port: {port}, source channel: {id}"
            ))
        })?;
        check_order("ack", packet.sequence, next)?;
        channel::set_next_sequence_ack(ctx, port, id, next.wrapping_add(1))?;
    }
    ctx.delete(
        STORE,
        &host::packet_commitment_key(port, id, packet.sequence),
    )?;
    ctx.events
        .emit_all(packet_event(ACKNOWLEDGED, packet, &channel, None));
    Ok(true)
}

pub(crate) fn acknowledge(
    ctx: &mut Context<'_>,
    router: &Router<'_>,
    msg: &MsgAcknowledgement,
) -> Result<MsgAcknowledgementResponse> {
    let relayer = x_transfer::relay::acc_address(&msg.signer)
        .map_err(|e| e.wrap("Invalid address for msg Signer"))?;
    let packet = msg.packet.clone().unwrap_or_default();
    let module = module_of(&packet.source_port)?;
    let branch = ctx.branch();
    let was_pending = settle(ctx, router.contracts, &packet, msg)
        .map_err(|e| e.wrap("acknowledge packet verification failed"))?;
    if !was_pending {
        ctx.discard(branch);
        return Ok(MsgAcknowledgementResponse {
            result: ResponseResultType::Noop.into(),
        });
    }
    ctx.write(branch);
    let ack = &msg.acknowledgement;
    let relayer = x_auth::bech32(&relayer)?;
    match module {
        Module::Contracts => router.acknowledge_packet(ctx, &packet, ack, &relayer),
        Module::Controller => interchain::settle_packet(ctx, *router, &packet, Some(ack), &relayer),
        Module::Host => Err(interchain::host::sends_nothing()),
        Module::Transfer => {
            transfer::send::acknowledge_packet(ctx, *router, &packet, ack, &relayer)
        }
    }
    .map_err(|e| e.wrap("acknowledge packet callback failed"))?;
    Ok(MsgAcknowledgementResponse {
        result: ResponseResultType::Success.into(),
    })
}

/// The events of a packet that timed out.
fn timeout_event(packet: &Packet, channel: &Channel) -> [Event; 2] {
    let timeout_height = packet.timeout_height.unwrap_or_default();
    let attributes = [
        ("packet_timeout_height", height::to_string(&timeout_height)),
        (
            "packet_timeout_timestamp",
            packet.timeout_timestamp.to_string(),
        ),
        ("packet_sequence", packet.sequence.to_string()),
        ("packet_src_port", packet.source_port.clone()),
        ("packet_src_channel", packet.source_channel.clone()),
        ("packet_dst_port", packet.destination_port.clone()),
        ("packet_dst_channel", packet.destination_channel.clone()),
        (
            "connection_id",
            channel.connection_hops.first().cloned().unwrap_or_default(),
        ),
        (
            "packet_channel_ordering",
            channel::order_name(channel.ordering).into_owned(),
        ),
    ];
    [
        event("timeout_packet", attributes),
        event("message", [("module", "ibc_channel")]),
    ]
}

/// The events of an ordered channel that closes as a packet timed out.
fn closed_event(packet: &Packet, channel: &Channel) -> [Event; 2] {
    let counterparty = channel.counterparty.clone().unwrap_or_default();
    let attributes = [
        ("port_id", packet.source_port.clone()),
        ("channel_id", packet.source_channel.clone()),
        ("counterparty_port_id", counterparty.port_id),
        ("counterparty_channel_id", counterparty.channel_id),
        (
            "connection_id",
            channel.connection_hops.first().cloned().unwrap_or_default(),
        ),
        (
            "packet_channel_ordering",
            channel::order_name(channel.ordering).into_owned(),
        ),
    ];
    [
        event("channel_close", attributes),
        event("message", [("module", "ibc_channel")]),
    ]
}

/// The channel that a packet was sent through, and its connection.
fn source_of(ctx: &mut Context<'_>, packet: &Packet) -> Result<(Channel, ConnectionEnd)> {
    let channel = source_channel(ctx, packet)?;
    let destination = (&*packet.destination_port, &*packet.destination_channel);
    check_side("destination", destination, &channel)?;
    let connection = connection_of(ctx, &channel)?;
    Ok((channel, connection))
}

/// Whether a packet that was sent is still pending.
fn is_pending(ctx: &mut Context<'_>, packet: &Packet) -> Result<bool> {
    let (port, id) = (&packet.source_port, &packet.source_channel);
    let commitment = channel::get_packet_commitment(ctx, port, id, packet.sequence)?;
    if commitment.is_empty() {
        return Ok(false);
    }
    let ours = channel::commit_packet(packet);
    if commitment != ours {
        let [ours, commitment] = [&ours, &commitment].map(|bytes| go_bytes(bytes));
        return Err(channel_errors::invalid_packet(format!(
            "packet commitment bytes are not equal: got ({commitment}), expected ({ours})"
        )));
    }
    Ok(true)
}

/// Verifies that the other chain, whose next packet is `next` if the channel is
/// ordered, did not receive a packet.
fn verify_unreceived(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    packet: &Packet,
    (channel, connection): (&Channel, &ConnectionEnd),
    next: u64,
    proof: (&[u8], &Height),
) -> Result<()> {
    let (port, id) = (&packet.destination_port, &packet.destination_channel);
    if channel.ordering() == Order::Ordered {
        let claim = Claim {
            what: "next sequence receive",
            key: &host::next_sequence_recv_key(port, id),
            value: Some(&next.to_be_bytes()),
        };
        return verify(ctx, contracts, connection, claim, proof);
    }
    let claim = Claim {
        what: "packet receipt absence",
        key: &host::packet_receipt_key(port, id, packet.sequence),
        value: None,
    };
    verify(ctx, contracts, connection, claim, proof)
}

/// Whether the other chain claims to have received a packet of an ordered
/// channel.
fn was_received(packet: &Packet, channel: &Channel, next: u64) -> bool {
    channel.ordering() == Order::Ordered && next > packet.sequence
}

/// `timeoutExecuted`: forgets a packet, and closes its channel if it is ordered.
fn give_up(ctx: &mut Context<'_>, packet: &Packet, channel: &mut Channel) -> Result<()> {
    let (port, id) = (&packet.source_port, &packet.source_channel);
    ctx.delete(
        STORE,
        &host::packet_commitment_key(port, id, packet.sequence),
    )?;
    if channel.ordering() == Order::Ordered {
        channel.set_state(State::Closed);
        channel::set_channel(ctx, port, id, channel)?;
        ctx.events.emit_all(closed_event(packet, channel));
    }
    ctx.events.emit_all(timeout_event(packet, channel));
    Ok(())
}

/// `ChannelKeeper.TimeoutPacket`: whether the packet was still pending.
fn expire(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    packet: &Packet,
    msg: &MsgTimeout,
) -> Result<bool> {
    let (mut channel, connection) = source_of(ctx, packet)?;
    let id = connection.client_id.as_str();
    let proof_height = msg.proof_height.unwrap_or_default();
    let client = LightClient { contracts, id };
    let proof_time = client.timestamp_at_height(ctx, &proof_height)?;
    let timeout_height = packet.timeout_height.unwrap_or_default();
    let timeout_time = packet.timeout_timestamp;
    if !height::timeout_elapsed(&timeout_height, timeout_time, &proof_height, proof_time) {
        // It names the height if there is one, as it was not reached either.
        let by_height = !height::is_zero(&timeout_height);
        let heights = (&timeout_height, &proof_height);
        let log = timeout_text(by_height, heights, (timeout_time, proof_time));
        let error = channel_errors::timeout_not_reached(log);
        return Err(error.wrap("packet timeout not reached"));
    }
    if !is_pending(ctx, packet)? {
        return Ok(false);
    }
    let next = msg.next_sequence_recv;
    if was_received(packet, &channel, next) {
        return Err(channel_errors::packet_received(format!(
            "packet already received, next sequence receive > packet sequence ({next} > {})",
            packet.sequence
        )));
    }
    let source = (&channel, &connection);
    let proof = (&*msg.proof_unreceived, &proof_height);
    verify_unreceived(ctx, contracts, packet, source, next, proof)?;
    give_up(ctx, packet, &mut channel)?;
    Ok(true)
}

/// `ChannelKeeper.TimeoutOnClose`: whether the packet was still pending.
fn expire_closed(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    packet: &Packet,
    msg: &MsgTimeoutOnClose,
) -> Result<bool> {
    let (mut channel, connection) = source_of(ctx, packet)?;
    if !is_pending(ctx, packet)? {
        return Ok(false);
    }
    let proof_height = msg.proof_height.unwrap_or_default();
    let expected = Channel {
        state: State::Closed.into(),
        ordering: channel.ordering,
        counterparty: Some(Counterparty {
            port_id: packet.source_port.clone(),
            channel_id: packet.source_channel.clone(),
        }),
        connection_hops: vec![counterparty_connection(&connection)],
        version: channel.version.clone(),
        upgrade_sequence: 0,
    };
    let destination = (&*packet.destination_port, &*packet.destination_channel);
    let proof = (&*msg.proof_close, &proof_height);
    verify_channel(ctx, contracts, &connection, destination, &expected, proof)?;
    let next = msg.next_sequence_recv;
    if was_received(packet, &channel, next) {
        // Go leaves out the last parenthesis.
        return Err(channel_errors::invalid_packet(format!(
            "packet already received, next sequence receive > packet sequence ({next} > {}",
            packet.sequence
        )));
    }
    let source = (&channel, &connection);
    let proof = (&*msg.proof_unreceived, &proof_height);
    verify_unreceived(ctx, contracts, packet, source, next, proof)?;
    give_up(ctx, packet, &mut channel)?;
    Ok(true)
}

/// The identifier that the other chain has for a connection.
pub(crate) fn counterparty_connection(connection: &ConnectionEnd) -> String {
    let counterparty = connection.counterparty.as_ref();
    counterparty.map_or_else(String::new, |other| other.connection_id.clone())
}

/// The message server's `Timeout`: a packet that can no longer be received.
pub(crate) fn time_out(
    ctx: &mut Context<'_>,
    router: &Router<'_>,
    msg: &MsgTimeout,
) -> Result<MsgTimeoutResponse> {
    let packet = msg.packet.clone().unwrap_or_default();
    let result = return_packet(ctx, router, &packet, &msg.signer, TIMEOUT, |ctx| {
        expire(ctx, router.contracts, &packet, msg)
    })?;
    Ok(MsgTimeoutResponse { result })
}

/// The message server's `TimeoutOnClose`: a packet that cannot be received
/// because the other chain closed its channel.
pub(crate) fn time_out_on_close(
    ctx: &mut Context<'_>,
    router: &Router<'_>,
    msg: &MsgTimeoutOnClose,
) -> Result<MsgTimeoutOnCloseResponse> {
    let packet = msg.packet.clone().unwrap_or_default();
    let result = return_packet(ctx, router, &packet, &msg.signer, TIMEOUT_ON_CLOSE, |ctx| {
        expire_closed(ctx, router.contracts, &packet, msg)
    })?;
    Ok(MsgTimeoutOnCloseResponse { result })
}

/// Tells the sender of a packet that it was not received. `expire` verifies it
/// and tells whether the packet was still pending. The errors of both steps are
/// given.
fn return_packet(
    ctx: &mut Context<'_>,
    router: &Router<'_>,
    packet: &Packet,
    signer: &str,
    (failed, callback_failed): (&str, &str),
    expire: impl FnOnce(&mut Context<'_>) -> Result<bool>,
) -> Result<i32> {
    let relayer = x_transfer::relay::acc_address(signer)
        .map_err(|e| e.wrap("Invalid address for msg Signer"))?;
    let module = module_of(&packet.source_port)?;
    let branch = ctx.branch();
    let was_pending = expire(ctx).map_err(|e| e.wrap(failed))?;
    if !was_pending {
        ctx.discard(branch);
        return Ok(ResponseResultType::Noop.into());
    }
    ctx.write(branch);
    let relayer = x_auth::bech32(&relayer)?;
    match module {
        Module::Contracts => router.time_out_packet(ctx, packet, &relayer),
        Module::Controller => interchain::settle_packet(ctx, *router, packet, None, &relayer),
        Module::Host => Err(interchain::host::sends_nothing()),
        Module::Transfer => transfer::send::time_out_packet(ctx, *router, packet, &relayer),
    }
    .map_err(|e| e.wrap(callback_failed))?;
    Ok(ResponseResultType::Success.into())
}

/// Fails for a packet from before an upgrade of the channel.
fn check_start_sequence(ctx: &mut Context<'_>, packet: &Packet) -> Result<()> {
    let (port, id) = (&packet.destination_port, &packet.destination_channel);
    if packet.sequence < channel::get_recv_start_sequence(ctx, port, id)?.unwrap_or(0) {
        return Err(channel_errors::packet_received(
            "packet already processed in previous channel upgrade",
        ));
    }
    Ok(())
}

/// `ChannelKeeper.RecvPacket`: verifies a packet and marks it as received.
/// `None` if it was received before.
fn receive(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    packet: &Packet,
    msg: &MsgRecvPacket,
) -> Result<Option<Channel>> {
    let (port, id) = (&packet.destination_port, &packet.destination_channel);
    let channel = open_channel(ctx, port, id)?;
    let source = (&*packet.source_port, &*packet.source_channel);
    check_side("source", source, &channel)?;
    let connection = open_connection(ctx, &channel)?;
    let now = u64::try_from(tm::block_time(ctx)).map_err(|e| go_panic(e.to_string()))?;
    let own_height = client::get_self_height(ctx)?;
    let timeout_height = packet.timeout_height.unwrap_or_default();
    if height::timeout_elapsed(&timeout_height, packet.timeout_timestamp, &own_height, now) {
        let error = elapsed_error(&timeout_height, packet.timeout_timestamp, &own_height, now);
        return Err(error.wrap("packet timeout elapsed"));
    }
    let proof_height = msg.proof_height.unwrap_or_default();
    let key =
        host::packet_commitment_key(&packet.source_port, &packet.source_channel, packet.sequence);
    let commitment = channel::commit_packet(packet);
    let claim = Claim {
        what: "packet commitment",
        key: &key,
        value: Some(&commitment),
    };
    let proof = (&*msg.proof_commitment, &proof_height);
    verify(ctx, contracts, &connection, claim, proof)
        .map_err(|e| e.wrap("couldn't verify counterparty packet commitment"))?;

    let is_new = mark_received(ctx, packet, &channel)?;
    if is_new {
        ctx.events
            .emit_all(packet_event("recv_packet", packet, &channel, None));
    }
    Ok(is_new.then_some(channel))
}

/// The v10 application owns the receive event cache. Only dispatch a
/// packet whose receipt or next sequence was accepted by the keeper.
fn mark_received(ctx: &mut Context<'_>, packet: &Packet, channel: &Channel) -> Result<bool> {
    Ok(channel::mark_received(ctx, packet, channel)? == channel::Outcome::Done)
}

pub(crate) fn recv_packet(
    ctx: &mut Context<'_>,
    router: &Router<'_>,
    msg: &MsgRecvPacket,
) -> Result<MsgRecvPacketResponse> {
    let relayer = x_transfer::relay::acc_address(&msg.signer)
        .map_err(|e| e.wrap("Invalid address for msg Signer"))?;
    let packet = msg.packet.clone().unwrap_or_default();
    let module = module_of(&packet.destination_port)?;

    let branch = ctx.branch();
    let channel = receive(ctx, router.contracts, &packet, msg)
        .map_err(|e| e.wrap("receive packet verification failed"))?;
    let Some(channel) = channel else {
        ctx.discard(branch);
        return Ok(MsgRecvPacketResponse {
            result: ResponseResultType::Noop.into(),
        });
    };
    ctx.write(branch);
    if module == Module::Transfer {
        check_version(&channel)?;
    }

    let branch = ctx.branch();
    let before = ctx.events.len();
    let ack = match module {
        Module::Contracts => router.receive_packet(ctx, &packet, &x_auth::bech32(&relayer)?)?,
        Module::Host => Some(interchain::host::receive_packet(ctx, *router, &packet)?),
        Module::Transfer => ratelimit::receive_packet(ctx, *router, &packet)?,
        Module::Controller => Some(interchain::refuse_packet(ctx, &packet)),
    };
    if ack.as_ref().is_none_or(|ack| ack.success) {
        ctx.write(branch);
    } else {
        discard_received(ctx, branch, before);
    }
    // Otherwise it is written once the forwarded packet is acknowledged.
    if let Some(ack) = ack {
        write_acknowledgement(ctx, &packet, &ack.bytes)?;
    }
    Ok(MsgRecvPacketResponse {
        result: ResponseResultType::Success.into(),
    })
}

/// Undoes what the module of a packet did, other than its events after the
/// first `before`, which are kept as errors: `ConvertToErrorEvents`.
pub(crate) fn discard_received(ctx: &mut Context<'_>, branch: Checkpoint, before: usize) {
    let events = ctx.events.events().get(before..);
    let mut events = events.unwrap_or_default().to_vec();
    ctx.discard(branch);
    for event in &mut events {
        event.r#type.insert_str(0, "ibccallbackerror-");
        for attribute in &mut event.attributes {
            attribute.key.insert_str(0, "ibccallbackerror-");
        }
    }
    ctx.events.emit_all(events);
}

/// `ChannelKeeper.WriteAcknowledgement`.
pub(crate) fn write_acknowledgement(
    ctx: &mut Context<'_>,
    packet: &Packet,
    ack: &[u8],
) -> Result<()> {
    let (port, id) = (&packet.destination_port, &packet.destination_channel);
    let channel = open_channel(ctx, port, id)?;
    check_start_sequence(ctx, packet)?;
    if channel::has_packet_acknowledgement(ctx, port, id, packet.sequence)? {
        return Err(channel_errors::acknowledgement_exists(""));
    }
    if ack.is_empty() {
        return Err(channel_errors::invalid_acknowledgement(
            "acknowledgement cannot be empty",
        ));
    }
    let commitment = channel::commit_acknowledgement(ack);
    channel::set_packet_acknowledgement(ctx, port, id, packet.sequence, &commitment)?;
    let events = packet_event("write_acknowledgement", packet, &channel, Some(ack));
    ctx.events.emit_all(events);
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

    use sdk::store::{Kind, MultiStore};
    use sdk::{ExecMode, Header};

    use super::*;

    fn transfer_packet(size: usize) -> Packet {
        Packet {
            source_port: "transfer".into(),
            source_channel: "channel-0".into(),
            destination_port: "transfer".into(),
            destination_channel: "channel-8".into(),
            sequence: 1,
            timeout_timestamp: 1,
            data: vec![0; size],
            ..Packet::default()
        }
    }

    #[test]
    fn v10_packet_limit_applies_to_received_messages() {
        crate::configure_shared_crates().unwrap();
        let receive = |size| {
            Any::pack(&MsgRecvPacket {
                packet: Some(transfer_packet(size)),
                proof_commitment: vec![1],
                signer: x_auth::bech32(&[7; 20]).unwrap(),
                ..MsgRecvPacket::default()
            })
        };
        validate_basic(&receive(262_144)).unwrap();
        let error = validate_basic(&receive(262_145)).unwrap_err();
        assert_eq!(error.code, 13);
        assert_eq!(
            error.log,
            "packet data bytes cannot exceed 262144 bytes: invalid packet"
        );
    }

    #[test]
    fn v10_packet_limit_precedes_connection_lookup_on_send() {
        let mut stores = MultiStore::new();
        stores.mount(STORE, Kind::Iavl).unwrap();
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        let contracts = Contracts::new(std::path::PathBuf::new());
        let packet = transfer_packet(262_145);
        let channel = Channel {
            state: State::Open.into(),
            ordering: Order::Unordered.into(),
            counterparty: Some(Counterparty {
                port_id: packet.destination_port.clone(),
                channel_id: packet.destination_channel.clone(),
            }),
            connection_hops: vec!["connection-2".into()],
            ..Channel::default()
        };
        channel::set_channel(ctx, "transfer", "channel-0", &channel).unwrap();
        channel::set_next_sequence_send(ctx, "transfer", "channel-0", 1).unwrap();
        let error = send_packet(ctx, &contracts, packet).unwrap_err();
        assert_eq!(error.code, 13);
        assert!(error.log.starts_with(
            "constructed packet failed basic validation: packet data bytes cannot exceed"
        ));
        assert_eq!(
            channel::get_next_sequence_send(ctx, "transfer", "channel-0").unwrap(),
            Some(1)
        );
        assert!(ctx.events.take().is_empty());
    }

    #[test]
    fn packet_replay_uses_pending_receipts_and_leaves_events_to_the_router() {
        let mut stores = MultiStore::new();
        stores.mount(STORE, Kind::Iavl).unwrap();
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        let packet = transfer_packet(1);
        let mut channel = Channel {
            ordering: Order::Unordered.into(),
            ..Channel::default()
        };
        assert!(mark_received(ctx, &packet, &channel).unwrap());
        assert!(!mark_received(ctx, &packet, &channel).unwrap());
        let key = host::recv_start_sequence_key("transfer", "channel-8");
        ctx.set(STORE, key, 2_u64.to_be_bytes().to_vec()).unwrap();
        assert_eq!(mark_received(ctx, &packet, &channel).unwrap_err().code, 19);
        channel.ordering = Order::Ordered.into();
        assert_eq!(mark_received(ctx, &packet, &channel).unwrap_err().code, 19);
        assert!(ctx.events.take().is_empty());
    }

    #[test]
    fn a_client_can_have_a_list_of_relayers() {
        crate::configure_shared_crates().unwrap();
        let [listed, other] = [[1; 20], [2; 20]].map(|a| sdk::address::to_bech32("cosmos", &a));
        let mut stores = MultiStore::new();
        stores.mount(STORE, Kind::Iavl).unwrap();
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        check_relayer(ctx, "08-wasm-7", &other).unwrap();

        let config = Config {
            allowed_relayers: vec![listed.clone()],
        };
        let key = b"clients/08-wasm-7/config".to_vec();
        ctx.set(STORE, key, config.encode_to_vec()).unwrap();
        check_relayer(ctx, "08-wasm-7", &listed).unwrap();
        check_relayer(ctx, "08-wasm-8", &other).unwrap();
        let error = check_relayer(ctx, "08-wasm-7", &other).unwrap_err();
        assert_eq!((error.codespace, error.code), ("ibc", 2));
    }

    // Exercise the post-verification keeper calls on the same store Gaia
    // uses for v10. The signed-header verifier runs earlier in update_tendermint.
    #[test]
    fn inserting_a_consensus_state_keeps_the_newer_client_tip() {
        use celestia_core_proto::tendermint::types as core;
        use celestia_proto::ibc::lightclients::tendermint::v1::Header as IbcHeader;
        use protobuf_wkt::{Duration, Timestamp};

        crate::configure_shared_crates().unwrap();
        let mut stores = MultiStore::new();
        stores.mount(STORE, Kind::Iavl).unwrap();
        let time = |nanos| Timestamp { seconds: 0, nanos };
        let height = |revision_height| Height {
            revision_number: 5,
            revision_height,
        };
        let header = Header {
            chain_id: "host-9".into(),
            height: 64,
            time: time(555),
            ..Header::default()
        };
        let ctx = &mut Context::new(&mut stores, header, ExecMode::Finalize);
        let id = "07-tendermint-1";
        let mut state = TendermintState {
            chain_id: "remote-5".into(),
            trusting_period: Some(Duration {
                seconds: 3600,
                nanos: 0,
            }),
            latest_height: Some(height(10)),
            ..Default::default()
        };
        let candidate = |h, nanos| {
            tm::ClientMessage::Header(Box::new(IbcHeader {
                signed_header: Some(core::SignedHeader {
                    header: Some(core::Header {
                        chain_id: "remote-5".into(),
                        height: h,
                        time: Some(time(nanos)),
                        app_hash: vec![1; 32],
                        next_validators_hash: vec![2; 32],
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }))
        };
        for (h, nanos) in [(10, 100), (30, 300)] {
            tm::update_state(ctx, id, &state, &candidate(h, nanos)).unwrap();
            state = client_state(ctx, id).unwrap();
        }
        for nanos in [100, 300] {
            assert!(tm::check_for_misbehaviour(ctx, id, &candidate(20, nanos)).unwrap());
        }
        let gap = candidate(20, 200);
        assert!(!tm::check_for_misbehaviour(ctx, id, &gap).unwrap());
        let written = tm::update_state(ctx, id, &state, &gap).unwrap();
        assert_eq!(written, vec![height(20)]);
        assert_eq!(
            client_state(ctx, id).unwrap().latest_height,
            Some(height(30))
        );
        assert_eq!(
            tm::get_processed_time(ctx, id, &height(20)).unwrap(),
            Some(555)
        );
        let processed = Height {
            revision_number: 9,
            revision_height: 64,
        };
        assert_eq!(
            tm::get_processed_height(ctx, id, &height(20)).unwrap(),
            Some(processed)
        );
        ctx.header.time = time(777);
        assert!(!tm::check_for_misbehaviour(ctx, id, &gap).unwrap());
        tm::update_state(ctx, id, &state, &gap).unwrap();
        assert_eq!(
            tm::get_processed_time(ctx, id, &height(20)).unwrap(),
            Some(555)
        );
        assert!(tm::check_for_misbehaviour(ctx, id, &candidate(20, 201)).unwrap());
    }

    #[test]
    fn governance_recovers_an_expired_client() {
        use celestia_proto::ibc::core::client::v1::Params;
        use celestia_proto::ibc::lightclients::tendermint::v1::ConsensusState;
        use protobuf_wkt::{Duration, Timestamp};

        crate::configure_shared_crates().unwrap();
        let mut stores = MultiStore::new();
        stores.mount(STORE, Kind::Iavl).unwrap();
        let at = |seconds| Timestamp { seconds, nanos: 0 };
        let header = Header {
            height: 10,
            time: at(1000),
            ..Header::default()
        };
        let ctx = &mut Context::new(&mut stores, header, ExecMode::Finalize);
        let params = Params {
            allowed_clients: vec![TENDERMINT.into()],
        };
        client::set_params(ctx, &params).unwrap();
        let [old, new] = ["07-tendermint-1", "07-tendermint-2"];
        for (id, revision_height, seconds) in [(old, 5, 100), (new, 9, 990)] {
            let height = Height {
                revision_number: 0,
                revision_height,
            };
            let state = TendermintState {
                chain_id: "other".into(),
                trusting_period: Some(Duration {
                    seconds: 50,
                    nanos: 0,
                }),
                latest_height: Some(height),
                frozen_height: Some(Height::default()),
                ..TendermintState::default()
            };
            let consensus = ConsensusState {
                timestamp: Some(at(seconds)),
                ..ConsensusState::default()
            };
            tm::set_client_state(ctx, id, &state).unwrap();
            tm::set_consensus_state(ctx, id, &consensus, &height).unwrap();
            tm::set_consensus_metadata(ctx, id, &height).unwrap();
        }
        let contracts = &Contracts::new(std::path::PathBuf::new());
        let message = |subject: &str, substitute: &str| MsgRecoverClient {
            subject_client_id: subject.into(),
            substitute_client_id: substitute.into(),
            signer: x_staking::msgs::gov_authority().unwrap(),
        };
        let error = recover_client(ctx, contracts, &message(new, old)).unwrap_err();
        assert_eq!(
            error.log,
            "client recovery failed: cannot recover subject client (07-tendermint-2) with status \
             Active: invalid recovery client"
        );
        let error = recover_client(ctx, contracts, &message(old, "07-tendermint-3")).unwrap_err();
        assert_eq!(
            error.log,
            "client recovery failed: cannot recover client using substitute client \
             (07-tendermint-3) with status Unknown: client state is not active"
        );
        assert_eq!(status(ctx, old).unwrap().as_str(), "Expired");
        ctx.events.take();
        recover_client(ctx, contracts, &message(old, new)).unwrap();
        assert_eq!(status(ctx, old).unwrap(), Status::ACTIVE);
        let events = ctx.events.take();
        assert_eq!(events[0].r#type, "recover_client");
        assert_eq!(events[0].attributes[0].value, old);
    }

    #[test]
    fn an_ordered_channel_closes_when_a_packet_times_out() {
        let mut stores = MultiStore::new();
        stores.mount(STORE, Kind::Iavl).unwrap();
        let header = sdk::Header::default();
        let ctx = &mut Context::new(&mut stores, header, sdk::ExecMode::Finalize);
        let packet = Packet {
            sequence: 3,
            source_port: "icacontroller-a".into(),
            source_channel: "channel-1".into(),
            ..Packet::default()
        };
        let mut channel = Channel {
            state: State::Open.into(),
            ordering: Order::Ordered.into(),
            connection_hops: vec!["connection-2".into()],
            ..Channel::default()
        };
        assert!(!was_received(&packet, &channel, 3));
        assert!(was_received(&packet, &channel, 4));
        check_order("ack", 3, 3).unwrap();
        assert_eq!(check_order("ack", 3, 4).unwrap_err().code, 21);

        give_up(ctx, &packet, &mut channel).unwrap();
        let types: Vec<_> = ctx.events.take().into_iter().map(|e| e.r#type).collect();
        assert_eq!(
            types,
            ["channel_close", "message", "timeout_packet", "message"]
        );
        let stored = channel::get_channel(ctx, "icacontroller-a", "channel-1").unwrap();
        assert_eq!(stored.unwrap().state(), State::Closed);

        channel.set_ordering(Order::Unordered);
        assert!(!was_received(&packet, &channel, 4));
        give_up(ctx, &packet, &mut channel).unwrap();
        assert_eq!(ctx.events.take().len(), 2);
    }
}
