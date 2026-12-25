//! ibc-go v10 core: client updates and received packets.
//!
//! The shared `x/ibc` ports v8, which reads other keys and so uses another
//! amount of gas. Its light client, storage and proofs are the same.

use celestia_core_proto::abci::Event;
pub(crate) use celestia_proto::ibc::core::channel::v1::MsgRecvPacket;
use celestia_proto::ibc::core::channel::v1::{
    Channel, MsgRecvPacketResponse, Order, Packet, ResponseResultType, State,
};
pub(crate) use celestia_proto::ibc::core::client::v1::MsgUpdateClient;
use celestia_proto::ibc::core::client::v1::{Height, MsgUpdateClientResponse};
use celestia_proto::ibc::core::connection::v1::{ConnectionEnd, State as ConnectionState};
use celestia_proto::ibc::lightclients::tendermint::v1::ClientState as TendermintState;
use sdk::error::go_panic;
use sdk::event::event;
use sdk::{Context, Result};
use x_ibc::client::{ClientMessage, ClientState, Status};
use x_ibc::errors::{
    channel as channel_errors, client as client_errors, connection as connection_errors,
};
use x_ibc::lightclients::tendermint as tm;
use x_ibc::{channel, client, commitment, connection, height, host};

use crate::{ratelimit, transfer, unsupported};

const STORE: &str = x_ibc::STORE_KEY;
const TENDERMINT: &str = "07-tendermint";

/// `ClientKeeper.Route`.
fn route(ctx: &mut Context<'_>, client_id: &str) -> Result<()> {
    let client_type = client_id.rsplit_once('-').map_or("", |(name, _)| name);
    let params = client::get_params(ctx)?;
    if client_type != TENDERMINT || !client::is_allowed_client(&params, client_type) {
        return Err(unsupported(&format!("the light client {client_id}")));
    }
    Ok(())
}

fn client_state(ctx: &mut Context<'_>, client_id: &str) -> Result<TendermintState> {
    match client::client_state(ctx, client_id)? {
        Some(ClientState::Tendermint(state)) => Ok(*state),
        Some(_) => Err(unsupported(&format!("the light client {client_id}"))),
        None => Err(client_errors::client_not_found(client_id)),
    }
}

/// Finds a client and checks that its status is active.
fn active_client(ctx: &mut Context<'_>, client_id: &str) -> Result<()> {
    route(ctx, client_id)?;
    let status = match client::client_state(ctx, client_id)? {
        Some(ClientState::Tendermint(state)) => tm::status(ctx, client_id, &state)?,
        Some(_) => return Err(unsupported(&format!("the light client {client_id}"))),
        None => Status::Unknown,
    };
    if status == Status::Active {
        return Ok(());
    }
    Err(client_errors::client_not_active(format!(
        "client ({client_id}) has status {}",
        status.as_str()
    )))
}

pub(crate) fn update_client(
    ctx: &mut Context<'_>,
    msg: &MsgUpdateClient,
) -> Result<MsgUpdateClientResponse> {
    let id = msg.client_id.as_str();
    let ClientMessage::Tendermint(message) = ClientMessage::from_any(msg.client_message.as_ref())?
    else {
        return Err(unsupported("a solo machine's client message"));
    };
    // IBC v2 can restrict who may update a client.
    let config = [host::client_store_prefix(id).as_bytes(), b"config"].concat();
    if ctx.get(STORE, &config)?.is_some_and(|c| !c.is_empty()) {
        return Err(unsupported("a client with a list of relayers"));
    }

    active_client(ctx, id)?;
    let state = client_state(ctx, id)?;
    tm::verify_client_message(ctx, id, &state, &message)?;
    // Go loads the state again for each step, which costs gas.
    client_state(ctx, id)?;
    let misbehaves = tm::check_for_misbehaviour(ctx, id, &message)?;
    let state = client_state(ctx, id)?;
    let mut attributes = vec![
        ("client_id", id.to_owned()),
        ("client_type", TENDERMINT.to_owned()),
    ];
    let name = if misbehaves {
        tm::update_state_on_misbehaviour(ctx, id, &state)?;
        "client_misbehaviour"
    } else {
        let heights = tm::update_state(ctx, id, &state, &message)?;
        let heights: Vec<String> = heights.iter().map(height::to_string).collect();
        let first = heights.first().cloned().unwrap_or_default();
        attributes.push(("consensus_height", first));
        attributes.push(("consensus_heights", heights.join(",")));
        "update_client"
    };
    ctx.events.emit_all([
        event(name, attributes),
        event("message", [("module", "ibc_client")]),
    ]);
    Ok(MsgUpdateClientResponse {})
}

/// `VerifyPacketCommitment`.
fn verify_commitment(
    ctx: &mut Context<'_>,
    connection: &ConnectionEnd,
    packet: &Packet,
    proof: &[u8],
    proof_height: &Height,
) -> Result<()> {
    let block_time = connection::get_params(ctx)?.max_expected_time_per_block;
    let delay = connection.delay_period;
    let block_delay = if block_time == 0 {
        0
    } else {
        delay.div_ceil(block_time)
    };
    let key =
        host::packet_commitment_key(&packet.source_port, &packet.source_channel, packet.sequence);
    let counterparty = connection.counterparty.clone().unwrap_or_default();
    let path = [String::from_utf8_lossy(&key).into_owned()];
    let path = commitment::apply_prefix(counterparty.prefix.as_ref(), &path)?;

    let id = connection.client_id.as_str();
    active_client(ctx, id)?;
    let state = client_state(ctx, id)?;
    tm::verify_membership(
        ctx,
        id,
        &state,
        proof_height,
        delay,
        block_delay,
        proof,
        &path,
        Some(&channel::commit_packet(packet)),
    )
}

fn packet_event(name: &str, packet: &Packet, channel: &Channel, ack: Option<&[u8]>) -> [Event; 2] {
    let connection = channel.connection_hops.first().cloned().unwrap_or_default();
    let timeout_height = packet.timeout_height.unwrap_or_default();
    let mut attributes = vec![
        ("packet_data_hex", hex::encode(&packet.data)),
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
    ];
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
    let channel = channel::get_channel(ctx, port, id)?
        .ok_or_else(|| channel_errors::channel_not_found(id))?;
    if channel.state != State::Open as i32 {
        return Err(channel_errors::invalid_channel_state(format!(
            "channel is not OPEN (got {})",
            channel::state_name(channel.state)
        )));
    }
    Ok(channel)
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
fn receive(ctx: &mut Context<'_>, packet: &Packet, msg: &MsgRecvPacket) -> Result<Option<Channel>> {
    let (port, id) = (&packet.destination_port, &packet.destination_channel);
    let channel = open_channel(ctx, port, id)?;
    let counterparty = channel.counterparty.clone().unwrap_or_default();
    if (&packet.source_port, &packet.source_channel)
        != (&counterparty.port_id, &counterparty.channel_id)
    {
        return Err(channel_errors::invalid_packet(
            "packet source doesn't match the counterparty",
        ));
    }
    let hop = channel.connection_hops.first().cloned().unwrap_or_default();
    let connection = connection::get_connection(ctx, &hop)?
        .ok_or_else(|| connection_errors::connection_not_found(&hop))?;
    if connection.state != ConnectionState::Open as i32 {
        return Err(connection_errors::invalid_connection_state(
            "connection state is not OPEN",
        ));
    }
    let now = u64::try_from(tm::block_time(ctx)).map_err(|e| go_panic(e.to_string()))?;
    let own_height = client::get_self_height(ctx)?;
    let timeout_height = packet.timeout_height.unwrap_or_default();
    if height::timeout_elapsed(&timeout_height, packet.timeout_timestamp, &own_height, now) {
        return Err(channel_errors::timeout_elapsed("packet timeout elapsed"));
    }
    let proof_height = msg.proof_height.unwrap_or_default();
    verify_commitment(
        ctx,
        &connection,
        packet,
        &msg.proof_commitment,
        &proof_height,
    )
    .map_err(|e| e.wrap("couldn't verify counterparty packet commitment"))?;

    check_start_sequence(ctx, packet)?;
    if channel.ordering != Order::Unordered as i32 {
        return Err(unsupported("an ordered channel"));
    }
    if channel::has_packet_receipt(ctx, port, id, packet.sequence)? {
        return Ok(None);
    }
    channel::set_packet_receipt(ctx, port, id, packet.sequence)?;
    ctx.events
        .emit_all(packet_event("recv_packet", packet, &channel, None));
    Ok(Some(channel))
}

pub(crate) fn recv_packet(
    ctx: &mut Context<'_>,
    msg: &MsgRecvPacket,
) -> Result<MsgRecvPacketResponse> {
    x_transfer::relay::acc_address(&msg.signer)
        .map_err(|e| e.wrap("Invalid address for msg Signer"))?;
    let packet = msg.packet.clone().unwrap_or_default();
    if packet.destination_port != transfer::PORT {
        let port = &packet.destination_port;
        return Err(unsupported(&format!("a packet for the port {port}")));
    }

    let branch = ctx.branch();
    let channel =
        receive(ctx, &packet, msg).map_err(|e| e.wrap("receive packet verification failed"))?;
    let Some(channel) = channel else {
        ctx.discard(branch);
        return Ok(MsgRecvPacketResponse {
            result: ResponseResultType::Noop.into(),
        });
    };
    ctx.write(branch);
    if channel.version != transfer::VERSION {
        let version = &channel.version;
        return Err(unsupported(&format!("the channel version {version}")));
    }

    let branch = ctx.branch();
    let before = ctx.events.len();
    let ack = ratelimit::receive_packet(ctx, &packet)?;
    if ack.success {
        ctx.write(branch);
    } else {
        // The state is as before, but the events are kept as errors.
        let mut events = ctx
            .events
            .events()
            .get(before..)
            .unwrap_or_default()
            .to_vec();
        ctx.discard(branch);
        for event in &mut events {
            event.r#type.insert_str(0, "ibccallbackerror-");
            for attribute in &mut event.attributes {
                attribute.key.insert_str(0, "ibccallbackerror-");
            }
        }
        ctx.events.emit_all(events);
    }
    write_acknowledgement(ctx, &packet, &ack.bytes)?;
    Ok(MsgRecvPacketResponse {
        result: ResponseResultType::Success.into(),
    })
}

/// `ChannelKeeper.WriteAcknowledgement`.
fn write_acknowledgement(ctx: &mut Context<'_>, packet: &Packet, ack: &[u8]) -> Result<()> {
    let (port, id) = (&packet.destination_port, &packet.destination_channel);
    let channel = open_channel(ctx, port, id)?;
    check_start_sequence(ctx, packet)?;
    if channel::has_packet_acknowledgement(ctx, port, id, packet.sequence)? {
        return Err(channel_errors::acknowledgement_exists(""));
    }
    let commitment = channel::commit_acknowledgement(ack);
    channel::set_packet_acknowledgement(ctx, port, id, packet.sequence, &commitment)?;
    let events = packet_event("write_acknowledgement", packet, &channel, Some(ack));
    ctx.events.emit_all(events);
    Ok(())
}
