//! ibc-go v10 core: new clients, connections and channels, and closing
//! channels.
//!
//! The shared `x/ibc` ports v8, which has capabilities and reads other keys.

use celestia_proto::Any;
use celestia_proto::ibc::core::channel::v1::{
    Channel, Counterparty, MsgChannelCloseConfirmResponse, MsgChannelCloseInitResponse,
    MsgChannelOpenAckResponse, MsgChannelOpenConfirmResponse, MsgChannelOpenInitResponse,
    MsgChannelOpenTryResponse, State,
};
pub(crate) use celestia_proto::ibc::core::channel::v1::{
    MsgChannelCloseConfirm, MsgChannelCloseInit, MsgChannelOpenAck, MsgChannelOpenConfirm,
    MsgChannelOpenInit, MsgChannelOpenTry,
};
use celestia_proto::ibc::core::client::v1::Height;
pub(crate) use celestia_proto::ibc::core::client::v1::MsgCreateClient;
use celestia_proto::ibc::core::connection::v1::{
    ConnectionEnd, Counterparty as ConnectionCounterparty, MsgConnectionOpenAckResponse,
    MsgConnectionOpenConfirmResponse, MsgConnectionOpenInitResponse, MsgConnectionOpenTryResponse,
    State as ConnectionState, Version,
};
pub(crate) use celestia_proto::ibc::core::connection::v1::{
    MsgConnectionOpenAck, MsgConnectionOpenConfirm, MsgConnectionOpenInit, MsgConnectionOpenTry,
};
use prost::{Message, Name};
use sdk::error::go_panic;
use sdk::event::event;
use sdk::{Context, Result, SdkError};
use x_ibc::client::ClientState;
use x_ibc::errors::{
    channel as channel_errors, client as client_errors, commitment as commitment_errors,
    connection as connection_errors, ibc as ibc_errors, port as port_errors,
};
use x_ibc::lightclients::tendermint as tm;
use x_ibc::{channel, client, connection, height, host};

use crate::ibc::{self, Claim, counterparty_connection, verify_after, verify_channel};
use crate::router::Router;
use crate::wasm::Contracts;
use crate::wasm::light_client::{self, WasmClient};
use crate::{interchain, transfer, unsupported};

const STORE: &str = x_ibc::STORE_KEY;
/// `MaxCounterpartyVersionsLength` and `MaxFeaturesLength`.
const MAX_VERSIONS: usize = 100;

/// v8's has no fields.
#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgCreateClientResponse {
    #[prost(string, tag = "1")]
    client_id: String,
}

impl Name for MsgCreateClientResponse {
    const PACKAGE: &'static str = "ibc.core.client.v1";
    const NAME: &'static str = "MsgCreateClientResponse";
}

/// `ValidateVersion`.
fn validate_version(version: Option<&Version>) -> Result<()> {
    if let Some(version) = version
        && !version.identifier.trim().is_empty()
        && version.features.len() > MAX_VERSIONS
    {
        return Err(connection_errors::invalid_version(format!(
            "features length must not exceed {MAX_VERSIONS} items"
        )));
    }
    connection::validate_version(version)
}

fn validate_signer(signer: &str) -> Result<()> {
    sdk::address::acc_from_bech32_go_v(signer)
        .map(|_| ())
        .map_err(|e| {
            ibc_errors::invalid_address(format!("string could not be parsed as address: {e}"))
        })
}

fn validate_client_id(id: &str) -> Result<()> {
    if id == client::LOCALHOST_CLIENT_ID {
        let log = "localhost connection handshakes are disallowed";
        return Err(client_errors::invalid_client_type(log));
    }
    ibc::client_identifier(id).map_err(|e| e.wrap("invalid client ID"))
}

fn validate_counterparty_connection(id: &str) -> Result<()> {
    host::connection_identifier_validator(id)
        .map_err(|e| e.wrap("invalid counterparty connection ID"))
}

/// `MsgConnectionOpenInit.ValidateBasic`.
pub(crate) fn validate_open_init(msg: &MsgConnectionOpenInit) -> Result<()> {
    validate_client_id(&msg.client_id)?;
    let empty = ConnectionCounterparty::default();
    let counterparty = msg.counterparty.as_ref().unwrap_or(&empty);
    if !counterparty.connection_id.is_empty() {
        let log = "counterparty connection identifier must be empty";
        return Err(connection_errors::invalid_counterparty(log));
    }
    if msg.version.is_some() {
        validate_version(msg.version.as_ref())
            .map_err(|e| e.wrap("basic validation of the provided version failed"))?;
    }
    validate_signer(&msg.signer)?;
    ibc::connection_counterparty(counterparty)
}

/// `MsgConnectionOpenTry.ValidateBasic`. Unlike v8's, it ignores the deprecated
/// `previous_connection_id`.
pub(crate) fn validate_open_try(msg: &MsgConnectionOpenTry) -> Result<()> {
    validate_client_id(&msg.client_id)?;
    let empty = ConnectionCounterparty::default();
    let counterparty = msg.counterparty.as_ref().unwrap_or(&empty);
    validate_counterparty_connection(&counterparty.connection_id)?;
    let versions = &msg.counterparty_versions;
    if versions.is_empty() {
        return Err(ibc_errors::invalid_version("empty counterparty versions"));
    }
    if versions.len() > MAX_VERSIONS {
        return Err(ibc_errors::invalid_version(format!(
            "counterparty versions must not exceed {MAX_VERSIONS} items"
        )));
    }
    for (i, version) in versions.iter().enumerate() {
        validate_version(Some(version))
            .map_err(|e| e.wrap(format!("basic validation failed on version with index {i}")))?;
    }
    if msg.proof_init.is_empty() {
        let log = "cannot submit an empty proof init";
        return Err(commitment_errors::invalid_proof(log));
    }
    validate_signer(&msg.signer)?;
    ibc::connection_counterparty(counterparty)
}

/// `MsgConnectionOpenAck.ValidateBasic`.
pub(crate) fn validate_open_ack(msg: &MsgConnectionOpenAck) -> Result<()> {
    if !connection::is_valid_connection_id(&msg.connection_id) {
        return Err(connection_errors::invalid_connection_identifier(""));
    }
    validate_counterparty_connection(&msg.counterparty_connection_id)?;
    validate_version(msg.version.as_ref())?;
    if msg.proof_try.is_empty() {
        let log = "cannot submit an empty proof try";
        return Err(commitment_errors::invalid_proof(log));
    }
    validate_signer(&msg.signer)
}

/// The type of a client that has this state, as `UnpackClientState` and
/// `UnpackConsensusState` find it. `what` is Go's type.
fn kind_of(state: Option<&Any>, what: &str) -> Result<&'static str> {
    let Some(state) = state else {
        let log = "protobuf Any message cannot be nil";
        return Err(ibc_errors::unpack_any(log));
    };
    if state.type_url.is_empty() {
        let log = format!("cannot unpack Any into {what} *types.Any");
        return Err(ibc_errors::unpack_any(log));
    }
    for (kind, package) in [
        (ibc::TENDERMINT, "tendermint"),
        (light_client::CLIENT_TYPE, "wasm"),
    ] {
        if state.type_url == format!("/ibc.lightclients.{package}.v1.{what}") {
            return Ok(kind);
        }
    }
    let kind = &state.type_url;
    Err(unsupported(&format!(
        "a light client with a state of the type {kind}"
    )))
}

/// `MsgCreateClient.ValidateBasic`.
pub(crate) fn validate_create(msg: &MsgCreateClient) -> Result<()> {
    sdk::address::acc_from_bech32_go_v(&msg.signer).map_err(|e| {
        ibc_errors::invalid_address(format!("string could not be parsed as address: {e}"))
    })?;
    let (state, consensus) = (msg.client_state.as_ref(), msg.consensus_state.as_ref());
    let kind = kind_of(state, "ClientState")?;
    let state = state.cloned().unwrap_or_default();
    if kind == ibc::TENDERMINT {
        let validated = ClientState::from_any(&state)?.validate();
        validated.map_err(ibc::as_in_v10)?;
    } else {
        light_client::validate_state(&state)?;
    }
    if kind != kind_of(consensus, "ConsensusState")? {
        return Err(client_errors::invalid_client_type(
            "client type for client state and consensus state do not match",
        ));
    }
    if kind == ibc::TENDERMINT {
        return client::validate_create_client(Some(&state), consensus).map_err(ibc::as_in_v10);
    }
    light_client::validate_consensus(&consensus.cloned().unwrap_or_default())
}

/// `MsgUpgradeClient.ValidateBasic`.
pub(crate) fn validate_upgrade(msg: &ibc::MsgUpgradeClient) -> Result<()> {
    let state = kind_of(msg.client_state.as_ref(), "ClientState")?;
    let consensus = kind_of(msg.consensus_state.as_ref(), "ConsensusState")?;
    let invalid = |log: &str| Err(client_errors::invalid_upgrade_client(log));
    if state != consensus {
        return invalid(&format!(
            "consensus state's client-type does not match client. expected: {state}, \
             got: {consensus}"
        ));
    }
    if msg.proof_upgrade_client.is_empty() {
        return invalid("proof of upgrade client cannot be empty");
    }
    if msg.proof_upgrade_consensus_state.is_empty() {
        return invalid("proof of upgrade consensus state cannot be empty");
    }
    sdk::address::acc_from_bech32_go_v(&msg.signer).map_err(|e| {
        ibc_errors::invalid_address(format!("string could not be parsed as address: {e}"))
    })?;
    ibc::client_identifier(&msg.client_id)
}

/// The message server's `CreateClient`.
pub(crate) fn create_client(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgCreateClient,
) -> Result<MsgCreateClientResponse> {
    let kind = kind_of(msg.client_state.as_ref(), "ClientState")?;
    let id = client::generate_client_identifier(ctx, kind)?;
    ibc::route_to(ctx, &id, kind)?;
    let state = msg.client_state.clone().unwrap_or_default();
    let consensus = msg.consensus_state.clone().unwrap_or_default();
    let in_contract =
        (kind == light_client::CLIENT_TYPE).then_some(WasmClient { contracts, id: &id });
    let status = if let Some(client) = in_contract {
        client.create(ctx, &state, &consensus)?;
        client.status(ctx)?
    } else {
        let ClientState::Tendermint(state) = ClientState::from_any(&state)? else {
            return Err(unsupported("a new light client of another type"));
        };
        tm::initialize(ctx, &id, &state, &consensus)?;
        ibc::status(ctx, &id)?
    };
    if status != ibc::Status::ACTIVE {
        return Err(client_errors::client_not_active(format!(
            "cannot create client ({id}) with status {}",
            status.as_str()
        )));
    }
    let latest = match in_contract {
        Some(client) => client.stored_height(ctx)?,
        None => (ibc::client_state(ctx, &id)?.latest_height).unwrap_or_default(),
    };
    let latest = height::to_string(&latest);
    ctx.events.emit_all([
        event(
            "create_client",
            [
                ("client_id", id.clone()),
                ("client_type", kind.to_owned()),
                ("consensus_height", latest),
            ],
        ),
        event("message", [("module", "ibc_client")]),
    ]);
    // Only this account can set the client's counterparty of IBC v2.
    let creator = x_transfer::relay::acc_address(&msg.signer).map_err(|e| go_panic(e.log))?;
    let key = [host::client_store_prefix(&id).as_bytes(), b"creator"].concat();
    ctx.set(STORE, key, creator)?;
    Ok(MsgCreateClientResponse { client_id: id })
}

fn connection_event(
    ctx: &mut Context<'_>,
    name: &str,
    id: &str,
    client: &str,
    counterparty: &ConnectionCounterparty,
) {
    let mut attributes = vec![
        ("connection_id", id),
        ("client_id", client),
        ("counterparty_client_id", &counterparty.client_id),
    ];
    if !counterparty.connection_id.is_empty() {
        attributes.push(("counterparty_connection_id", &counterparty.connection_id));
    }
    ctx.events.emit_all([
        event(name, attributes),
        event("message", [("module", "ibc_connection")]),
    ]);
}

/// `ConnOpenInit`: asks the other chain for a connection.
pub(crate) fn connection_open_init(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgConnectionOpenInit,
) -> Result<MsgConnectionOpenInitResponse> {
    let failed = |e: SdkError| e.wrap("connection handshake open init failed");
    let mut versions = connection::get_compatible_versions();
    if let Some(version) = &msg.version {
        if !connection::is_supported_version(&versions, version) {
            let error = connection_errors::invalid_version("version is not supported");
            return Err(failed(error));
        }
        versions = vec![version.clone()];
    }
    let client = msg.client_id.as_str();
    ibc::check_status(ctx, contracts, client).map_err(failed)?;
    let id = connection::generate_connection_identifier(ctx)?;
    connection::add_connection_to_client(ctx, client, &id).map_err(failed)?;
    let counterparty = msg.counterparty.clone().unwrap_or_default();
    let end = ConnectionEnd {
        client_id: client.to_owned(),
        versions,
        state: ConnectionState::Init.into(),
        counterparty: Some(counterparty.clone()),
        delay_period: msg.delay_period,
    };
    connection::set_connection(ctx, &id, &end)?;
    connection_event(ctx, "connection_open_init", &id, client, &counterparty);
    Ok(MsgConnectionOpenInitResponse {})
}

/// The connection that the other chain should have.
fn expected_connection(
    connection: &ConnectionEnd,
    id: &str,
    state: ConnectionState,
    versions: Vec<Version>,
) -> ConnectionEnd {
    let counterparty = connection.counterparty.clone().unwrap_or_default();
    ConnectionEnd {
        client_id: counterparty.client_id,
        versions,
        state: state.into(),
        counterparty: Some(ConnectionCounterparty {
            client_id: connection.client_id.clone(),
            connection_id: id.to_owned(),
            prefix: Some(connection::commitment_prefix()),
        }),
        delay_period: connection.delay_period,
    }
}

/// `VerifyConnectionState`.
fn verify_connection(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    connection: &ConnectionEnd,
    counterparty_id: &str,
    expected: ConnectionEnd,
    (proof, proof_height): (&[u8], Option<Height>),
) -> Result<()> {
    let claim = Claim {
        what: "connection state",
        key: &host::connection_key(counterparty_id),
        value: Some(&connection::normalize_connection(expected).encode_to_vec()),
    };
    let proof = (proof, &proof_height.unwrap_or_default());
    verify_after(ctx, contracts, connection, (0, 0), claim, proof)
}

/// The message server's `ConnectionOpenTry`: answers the other chain's
/// `ConnOpenInit`.
pub(crate) fn connection_open_try(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgConnectionOpenTry,
) -> Result<MsgConnectionOpenTryResponse> {
    try_connection(ctx, contracts, msg)
        .map_err(|e| e.wrap("connection handshake open try failed"))?;
    Ok(MsgConnectionOpenTryResponse {})
}

fn try_connection(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgConnectionOpenTry,
) -> Result<()> {
    let id = connection::generate_connection_identifier(ctx)?;
    let client = msg.client_id.as_str();
    let counterparty = msg.counterparty.clone().unwrap_or_default();
    let supported = connection::get_compatible_versions();
    let version = connection::pick_version(&supported, &msg.counterparty_versions)?;
    let end = ConnectionEnd {
        client_id: client.to_owned(),
        versions: vec![version],
        state: ConnectionState::Tryopen.into(),
        counterparty: Some(counterparty.clone()),
        delay_period: msg.delay_period,
    };
    let versions = msg.counterparty_versions.clone();
    let expected = expected_connection(&end, "", ConnectionState::Init, versions);
    let other = &counterparty.connection_id;
    let proof = (&*msg.proof_init, msg.proof_height);
    verify_connection(ctx, contracts, &end, other, expected, proof)?;
    connection::add_connection_to_client(ctx, client, &id)?;
    connection::set_connection(ctx, &id, &end)?;
    connection_event(ctx, "connection_open_try", &id, client, &counterparty);
    Ok(())
}

fn connection_in(ctx: &mut Context<'_>, id: &str, state: ConnectionState) -> Result<ConnectionEnd> {
    let connection = get_connection(ctx, id)?;
    if connection.state != i32::from(state) {
        return Err(connection_errors::invalid_connection_state(format!(
            "connection state is not {} (got {})",
            state.as_str_name().trim_start_matches("STATE_"),
            connection.state().as_str_name()
        )));
    }
    Ok(connection)
}

fn get_connection(ctx: &mut Context<'_>, id: &str) -> Result<ConnectionEnd> {
    connection::get_connection(ctx, id)?.ok_or_else(|| connection_errors::connection_not_found(id))
}

/// A version as Go prints it, with the space at its end and one more.
fn version_text(version: &Version) -> String {
    let quote = x_ante::gogotext::quote;
    let features = version.features.iter();
    let features = features.map(|name| format!("features:{} ", quote(name)));
    let mut text: String = features.collect();
    if !version.identifier.is_empty() {
        text.insert_str(0, &format!("identifier:{} ", quote(&version.identifier)));
    }
    text.push(' ');
    text
}

/// The message server's `ConnectionOpenAck`: the other chain has accepted.
pub(crate) fn connection_open_ack(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgConnectionOpenAck,
) -> Result<MsgConnectionOpenAckResponse> {
    acknowledge_connection(ctx, contracts, msg)
        .map_err(|e| e.wrap("connection handshake open ack failed"))?;
    Ok(MsgConnectionOpenAckResponse {})
}

fn acknowledge_connection(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgConnectionOpenAck,
) -> Result<()> {
    let id = msg.connection_id.as_str();
    let mut end = connection_in(ctx, id, ConnectionState::Init)?;
    let version = msg.version.clone().unwrap_or_default();
    if !connection::is_supported_version(&end.versions, &version) {
        return Err(connection_errors::invalid_connection_state(format!(
            "the counterparty selected version {}is not supported by versions selected on INIT",
            version_text(&version)
        )));
    }
    let versions = vec![version];
    let expected = expected_connection(&end, id, ConnectionState::Tryopen, versions.clone());
    let other = &msg.counterparty_connection_id;
    let proof = (&*msg.proof_try, msg.proof_height);
    verify_connection(ctx, contracts, &end, other, expected, proof)?;
    end.set_state(ConnectionState::Open);
    end.versions = versions;
    let mut counterparty = end.counterparty.take().unwrap_or_default();
    counterparty.connection_id.clone_from(other);
    end.counterparty = Some(counterparty.clone());
    connection::set_connection(ctx, id, &end)?;
    let client = &end.client_id;
    connection_event(ctx, "connection_open_ack", id, client, &counterparty);
    Ok(())
}

/// The message server's `ConnectionOpenConfirm`: the other chain has opened
/// the connection.
pub(crate) fn connection_open_confirm(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgConnectionOpenConfirm,
) -> Result<MsgConnectionOpenConfirmResponse> {
    confirm_connection(ctx, contracts, msg)
        .map_err(|e| e.wrap("connection handshake open confirm failed"))?;
    Ok(MsgConnectionOpenConfirmResponse {})
}

fn confirm_connection(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgConnectionOpenConfirm,
) -> Result<()> {
    let id = msg.connection_id.as_str();
    let mut end = connection_in(ctx, id, ConnectionState::Tryopen)?;
    let versions = end.versions.clone();
    let expected = expected_connection(&end, id, ConnectionState::Open, versions);
    let counterparty = end.counterparty.clone().unwrap_or_default();
    let other = &counterparty.connection_id;
    let proof = (&*msg.proof_ack, msg.proof_height);
    verify_connection(ctx, contracts, &end, other, expected, proof)?;
    end.set_state(ConnectionState::Open);
    connection::set_connection(ctx, id, &end)?;
    let client = &end.client_id;
    connection_event(ctx, "connection_open_confirm", id, client, &counterparty);
    Ok(())
}

/// The modules that have ports.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Module {
    Controller,
    Host,
    Transfer,
    Contracts,
}

/// `PortKeeper.Route`: any port that contains a module's name is its port.
pub(crate) fn module_of(port: &str) -> Result<Module> {
    let modules = [
        ("icacontroller", Module::Controller),
        ("icahost", Module::Host),
        (transfer::PORT, Module::Transfer),
        ("wasm", Module::Contracts),
    ];
    let named = |fits: &dyn Fn(&str) -> bool| modules.iter().find(|(name, _)| fits(name));
    named(&|name| port == name)
        .or_else(|| named(&|name| port.contains(name)))
        .map(|(_, module)| *module)
        .ok_or_else(|| port_errors::invalid_route(format!("route not found to portID: {port}")))
}

/// What a module is asked about a channel to open.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Proposal<'a> {
    pub(crate) port: &'a str,
    pub(crate) id: &'a str,
    pub(crate) hop: &'a str,
    pub(crate) ordering: i32,
    pub(crate) counterparty: &'a Counterparty,
    pub(crate) version: &'a str,
}

/// The message server's `ChannelOpenInit`: asks the other chain for a channel.
pub(crate) fn channel_open_init(
    ctx: &mut Context<'_>,
    router: &Router<'_>,
    msg: &MsgChannelOpenInit,
) -> Result<MsgChannelOpenInitResponse> {
    let module = module_of(&msg.port_id)?;
    let channel = msg.channel.clone().unwrap_or_default();
    let contracts = router.contracts;
    open_init(
        ctx,
        contracts,
        &msg.port_id,
        &channel,
        |ctx, proposal| match module {
            Module::Controller => interchain::open_init(ctx, proposal),
            Module::Host => Err(interchain::wrong_flow()),
            Module::Transfer => transfer::channels::open_init(ctx, proposal),
            Module::Contracts => router.channel_open_init(ctx, proposal),
        },
    )
}

/// The checks of `ChanOpenInit`.
fn check_init(ctx: &mut Context<'_>, contracts: &Contracts, proposed: &Channel) -> Result<()> {
    let connection = ibc::connection_of(ctx, proposed)?;
    channel::single_version_supports(&connection, proposed.ordering)?;
    ibc::check_status(ctx, contracts, &connection.client_id)
}

/// [`channel_open_init`] with the module's callback, which gives the version.
pub(crate) fn open_init(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    port: &str,
    proposed: &Channel,
    callback: impl FnOnce(&mut Context<'_>, &Proposal<'_>) -> Result<String>,
) -> Result<MsgChannelOpenInitResponse> {
    check_init(ctx, contracts, proposed)
        .map_err(|e| e.wrap("channel handshake open init failed"))?;
    let id = channel::generate_channel_identifier(ctx)?;
    let counterparty = proposed.counterparty.clone().unwrap_or_default();
    let proposal = Proposal {
        port,
        id: &id,
        hop: first_hop(proposed),
        ordering: proposed.ordering,
        counterparty: &counterparty,
        version: &proposed.version,
    };
    let version = callback(ctx, &proposal).map_err(|e| {
        e.wrap(format!(
            "channel open init callback failed for port ID: {port}, channel ID: {id}"
        ))
    })?;
    let hops = &proposed.connection_hops;
    let ordering = proposed.ordering;
    channel::write_open_init_channel(ctx, port, &id, ordering, hops, &counterparty, &version)?;
    Ok(MsgChannelOpenInitResponse {
        channel_id: id,
        version,
    })
}

fn first_hop(channel: &Channel) -> &str {
    channel.connection_hops.first().map_or("", String::as_str)
}

/// The channel that the other chain should have.
fn expected_channel(
    (port, id): (&str, &str),
    connection: &ConnectionEnd,
    state: State,
    ordering: i32,
    version: &str,
) -> Channel {
    Channel {
        state: state.into(),
        ordering,
        counterparty: Some(Counterparty {
            port_id: port.to_owned(),
            channel_id: id.to_owned(),
        }),
        connection_hops: vec![counterparty_connection(connection)],
        version: version.to_owned(),
        upgrade_sequence: 0,
    }
}

/// Verifies that the other chain proposes a channel that is possible.
fn verify_proposed(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgChannelOpenTry,
    proposed: &Channel,
) -> Result<()> {
    let connection = ibc::open_connection(ctx, proposed)?;
    let ordering = proposed.ordering;
    channel::single_version_supports(&connection, ordering)?;
    let end = (&*msg.port_id, "");
    let version = &msg.counterparty_version;
    let expected = expected_channel(end, &connection, State::Init, ordering, version);
    let counterparty = proposed.counterparty.clone().unwrap_or_default();
    let other = (&*counterparty.port_id, &*counterparty.channel_id);
    let proof = (&*msg.proof_init, &msg.proof_height.unwrap_or_default());
    verify_channel(ctx, contracts, &connection, other, &expected, proof)
}

/// The message server's `ChannelOpenTry`: answers the other chain's
/// `ChanOpenInit`.
pub(crate) fn channel_open_try(
    ctx: &mut Context<'_>,
    router: &Router<'_>,
    msg: &MsgChannelOpenTry,
) -> Result<MsgChannelOpenTryResponse> {
    let port = msg.port_id.as_str();
    let module = module_of(port)?;
    let proposed = msg.channel.clone().unwrap_or_default();
    let ordering = proposed.ordering;
    let counterparty = proposed.counterparty.clone().unwrap_or_default();
    let version = msg.counterparty_version.as_str();

    let id = channel::generate_channel_identifier(ctx)?;
    verify_proposed(ctx, router.contracts, msg, &proposed)
        .map_err(|e| e.wrap("channel handshake open try failed"))?;
    let proposal = Proposal {
        port,
        id: &id,
        hop: first_hop(&proposed),
        ordering,
        counterparty: &counterparty,
        version,
    };
    let version = match module {
        Module::Controller => Err(interchain::wrong_flow()),
        Module::Host => interchain::host::open_try(ctx, &proposal),
        Module::Transfer => transfer::channels::open_try(ctx, &proposal),
        Module::Contracts => router.channel_open_try(ctx, &proposal),
    }
    .map_err(|e| {
        e.wrap(format!(
            "channel open try callback failed for port ID: {port}, channel ID: {id}"
        ))
    })?;
    let hops = &proposed.connection_hops;
    channel::write_open_try_channel(ctx, port, &id, ordering, hops, &counterparty, &version)?;
    Ok(MsgChannelOpenTryResponse {
        channel_id: id,
        version,
    })
}

fn get_channel(ctx: &mut Context<'_>, port: &str, id: &str) -> Result<Channel> {
    channel::get_channel(ctx, port, id)?.ok_or_else(|| {
        channel_errors::channel_not_found(format!("port ID ({port}) channel ID ({id})"))
    })
}

fn channel_in(ctx: &mut Context<'_>, port: &str, id: &str, state: State) -> Result<Channel> {
    let channel = get_channel(ctx, port, id)?;
    if channel.state != i32::from(state) {
        return Err(channel_errors::invalid_channel_state(format!(
            "{} (got {})",
            if state == State::Init {
                "channel state should be INIT"
            } else {
                "channel state is not TRYOPEN"
            },
            channel::state_name(channel.state)
        )));
    }
    Ok(channel)
}

/// Saves the channel, which Go reads again to do so.
fn save_open(
    ctx: &mut Context<'_>,
    port: &str,
    id: &str,
    name: &str,
    change: impl FnOnce(&mut Channel),
) -> Result<()> {
    let mut channel = get_channel(ctx, port, id)?;
    channel.set_state(State::Open);
    change(&mut channel);
    save(ctx, port, id, name, channel)
}

fn save(
    ctx: &mut Context<'_>,
    port: &str,
    id: &str,
    name: &str,
    mut channel: Channel,
) -> Result<()> {
    // v10 does not have this field.
    channel.upgrade_sequence = 0;
    channel::set_channel(ctx, port, id, &channel)?;
    let counterparty = channel.counterparty.clone().unwrap_or_default();
    ctx.events.emit_all([
        event(
            name,
            [
                ("port_id", port),
                ("channel_id", id),
                ("counterparty_port_id", &counterparty.port_id),
                ("counterparty_channel_id", &counterparty.channel_id),
                ("connection_id", first_hop(&channel)),
            ],
        ),
        event("message", [("module", "ibc_channel")]),
    ]);
    Ok(())
}

/// Verifies that the other chain has accepted a channel.
fn verify_accepted(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgChannelOpenAck,
) -> Result<()> {
    let end = (&*msg.port_id, &*msg.channel_id);
    let mut channel = channel_in(ctx, end.0, end.1, State::Init)?;
    channel.version.clone_from(&msg.counterparty_version);
    let counterparty = channel.counterparty.get_or_insert_default();
    counterparty
        .channel_id
        .clone_from(&msg.counterparty_channel_id);
    let proof = (&*msg.proof_try, msg.proof_height);
    verify_counterpart(ctx, contracts, end, &channel, State::Tryopen, proof)
}

/// The message server's `ChannelOpenAck`: the other chain has accepted.
pub(crate) fn channel_open_ack(
    ctx: &mut Context<'_>,
    router: &Router<'_>,
    msg: &MsgChannelOpenAck,
) -> Result<MsgChannelOpenAckResponse> {
    let (port, id) = (msg.port_id.as_str(), msg.channel_id.as_str());
    let module = module_of(port)?;
    let (version, other) = (&*msg.counterparty_version, &*msg.counterparty_channel_id);
    verify_accepted(ctx, router.contracts, msg)
        .map_err(|e| e.wrap("channel handshake open ack failed"))?;
    save_open(ctx, port, id, "channel_open_ack", |channel| {
        version.clone_into(&mut channel.version);
        let counterparty = channel.counterparty.get_or_insert_default();
        other.clone_into(&mut counterparty.channel_id);
    })?;
    match module {
        Module::Controller => interchain::open_ack(ctx, port, id, version),
        Module::Host => Err(interchain::wrong_flow()),
        Module::Transfer => transfer::channels::open_ack(version),
        Module::Contracts => router.channel_open_ack(ctx, port, id),
    }
    .map_err(|e| {
        e.wrap(format!(
            "channel open ack callback failed for port ID: {port}, channel ID: {id}"
        ))
    })?;
    Ok(MsgChannelOpenAckResponse {})
}

/// The message server's `ChannelOpenConfirm`: the other chain has opened the
/// channel.
pub(crate) fn channel_open_confirm(
    ctx: &mut Context<'_>,
    router: &Router<'_>,
    msg: &MsgChannelOpenConfirm,
) -> Result<MsgChannelOpenConfirmResponse> {
    let (port, id) = (msg.port_id.as_str(), msg.channel_id.as_str());
    let module = module_of(port)?;
    let proof = (&*msg.proof_ack, msg.proof_height);
    let verified = channel_in(ctx, port, id, State::Tryopen).and_then(|channel| {
        let contracts = router.contracts;
        verify_counterpart(ctx, contracts, (port, id), &channel, State::Open, proof)
    });
    verified.map_err(|e| e.wrap("channel handshake open confirm failed"))?;
    save_open(ctx, port, id, "channel_open_confirm", |_| ())?;
    match module {
        Module::Controller => Err(interchain::wrong_flow()),
        Module::Host => interchain::host::open_confirm(ctx, port, id),
        Module::Transfer => Ok(()),
        Module::Contracts => router.channel_open_confirm(ctx, port, id),
    }
    .map_err(|e| {
        e.wrap(format!(
            "channel open confirm callback failed for port ID: {port}, channel ID: {id}"
        ))
    })?;
    Ok(MsgChannelOpenConfirmResponse {})
}

/// Verifies that the other chain's end of a channel is in this state.
fn verify_counterpart(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    end: (&str, &str),
    channel: &Channel,
    state: State,
    (proof, proof_height): (&[u8], Option<Height>),
) -> Result<()> {
    let connection = ibc::open_connection(ctx, channel)?;
    let expected = expected_channel(end, &connection, state, channel.ordering, &channel.version);
    let other = channel.counterparty.clone().unwrap_or_default();
    let other = (&*other.port_id, &*other.channel_id);
    let proof = (proof, &proof_height.unwrap_or_default());
    verify_channel(ctx, contracts, &connection, other, &expected, proof)
}

fn unclosed(ctx: &mut Context<'_>, port: &str, id: &str) -> Result<Channel> {
    let channel = get_channel(ctx, port, id)?;
    if channel.state() == State::Closed {
        return Err(channel_errors::invalid_channel_state(
            "channel is already CLOSED",
        ));
    }
    Ok(channel)
}

/// The checks of `ChanCloseInit`.
fn check_closing(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    port: &str,
    id: &str,
) -> Result<Channel> {
    let channel = unclosed(ctx, port, id)?;
    let connection = ibc::connection_of(ctx, &channel)?;
    ibc::check_status(ctx, contracts, &connection.client_id)?;
    ibc::check_connected(&connection)?;
    Ok(channel)
}

/// The message server's `ChannelCloseInit`, which only contracts allow.
pub(crate) fn channel_close_init(
    ctx: &mut Context<'_>,
    router: &Router<'_>,
    msg: &MsgChannelCloseInit,
) -> Result<MsgChannelCloseInitResponse> {
    let (port, id) = (msg.port_id.as_str(), msg.channel_id.as_str());
    match module_of(port)? {
        Module::Contracts => router.channel_close_init(ctx, port, id),
        _ => Err(ibc_errors::invalid_request("user cannot close channel")),
    }
    .map_err(|e| {
        e.wrap(format!(
            "channel close init callback failed for port ID: {port}, channel ID: {id}"
        ))
    })?;
    let mut channel = check_closing(ctx, router.contracts, port, id)
        .map_err(|e| e.wrap("channel handshake close init failed"))?;
    channel.set_state(State::Closed);
    save(ctx, port, id, "channel_close_init", channel)?;
    Ok(MsgChannelCloseInitResponse {})
}

/// The message server's `ChannelCloseConfirm`: the other chain has closed the
/// channel.
pub(crate) fn channel_close_confirm(
    ctx: &mut Context<'_>,
    router: &Router<'_>,
    msg: &MsgChannelCloseConfirm,
) -> Result<MsgChannelCloseConfirmResponse> {
    let (port, id) = (msg.port_id.as_str(), msg.channel_id.as_str());
    match module_of(port)? {
        Module::Controller => interchain::close_confirm(ctx, port, id),
        Module::Host | Module::Transfer => Ok(()),
        Module::Contracts => router.channel_close_confirm(ctx, port, id),
    }
    .map_err(|e| {
        e.wrap(format!(
            "channel close confirm callback failed for port ID: {port}, channel ID: {id}"
        ))
    })?;
    let (end, state) = ((port, id), State::Closed);
    let proof = (&*msg.proof_init, msg.proof_height);
    let verified = unclosed(ctx, port, id).and_then(|channel| {
        verify_counterpart(ctx, router.contracts, end, &channel, state, proof)?;
        Ok(channel)
    });
    let mut channel = verified.map_err(|e| e.wrap("channel handshake close confirm failed"))?;
    channel.set_state(state);
    save(ctx, port, id, "channel_close_confirm", channel)?;
    Ok(MsgChannelCloseConfirmResponse {})
}

#[cfg(test)]
pub(crate) mod tests;
