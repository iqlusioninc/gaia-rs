//! Transfers over IBC v2: what the rate limit middleware, the callbacks
//! middleware and the transfer module do with their packets. These are not
//! forwarded.
//!
//! The packets are in the form that they have for contracts and rate limits:
//! with the clients' identifiers as the channels'.

use super::callbacks::Path;
use super::encoding::invalid_type;
use super::*;
use crate::ibc_v2::{ERROR_ACKNOWLEDGEMENT, Payload, error};
use crate::ratelimit;

/// Go's JSON does not keep bytes that are not UTF-8, and rate limits read it.
fn for_limits(data: &PacketData) -> PacketData {
    let lossy = |text: &str| gostr::lossy(text).into_owned();
    PacketData {
        denom: lossy(&data.denom),
        amount: lossy(&data.amount),
        sender: lossy(&data.sender),
        receiver: lossy(&data.receiver),
        memo: lossy(&data.memo),
    }
}

fn invalid_request(log: &str) -> SdkError {
    SdkError::new("ibc", 8, format!("{log}: invalid request"))
}

fn decode(payload: &Payload) -> Result<(PacketData, Int)> {
    encoding::decode(&payload.value, &payload.version, &payload.encoding)
}

fn are_ports_valid(packet: &Packet) -> bool {
    packet.source_port == PORT && packet.destination_port == PORT
}

fn are_clients_valid(packet: &Packet) -> bool {
    is_client_id(&packet.source_channel) && is_client_id(&packet.destination_channel)
}

/// `OnSendPacket`.
pub(crate) fn send_packet(
    ctx: &mut Context<'_>,
    packet: &Packet,
    payload: &Payload,
    signer: &[u8],
) -> Result<()> {
    let (data, amount) = decode(payload)?;
    ratelimit::send_packet(ctx, packet, &for_limits(&data))?;
    if !are_ports_valid(packet) {
        let log = format!(
            "payload port ID is invalid: expected {PORT}, got sourcePort: {} destPort: {}",
            packet.source_port, packet.destination_port
        );
        return Err(error(2, &log));
    }
    if !are_clients_valid(packet) {
        let log = "client IDs must be in valid format: {string}-{number}";
        return Err(error(2, log));
    }
    let sender = sdk::address::acc_codec_to_bytes(&data.sender)?;
    if sender != signer {
        return Err(errors::unauthorized(format!(
            "sender {} is different from signer {}",
            data.sender,
            x_auth::bech32(signer)?
        )));
    }
    let denom = Denom::parse(&data.denom)?;
    if denom.base.contains('/') {
        return Err(transfer_errors::invalid_denom_for_transfer(&format!(
            "base denomination {} cannot contain slashes for IBC v2 packet",
            denom.base
        )));
    }
    send::take_tokens(ctx, &packet.source_channel, &denom, amount, &sender)?;
    send::report_transfer(ctx, data.clone());
    callbacks::send_packet(ctx, Path::Clients, packet, &data)
}

/// `OnRecvPacket`. The acknowledgement, or `None` if the packet is refused. The
/// other chain does not learn why.
pub(crate) fn receive_packet(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    packet: &Packet,
    payload: &Payload,
) -> Result<Option<Vec<u8>>> {
    let Ok((data, amount)) = decode(payload) else {
        return Ok(None);
    };
    let Ok(pending) = ratelimit::admit(ctx, packet, &for_limits(&data))? else {
        return Ok(None);
    };
    let ack = receive_tokens_and_call(ctx, router, packet, &data, amount)?;
    ratelimit::forget(ctx, pending)?;
    Ok(ack)
}

fn receive_tokens_and_call(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    packet: &Packet,
    data: &PacketData,
    amount: Int,
) -> Result<Option<Vec<u8>>> {
    if !are_ports_valid(packet) || !are_clients_valid(packet) {
        return Ok(None);
    }
    let received = receive_tokens(ctx, packet, data, amount);
    if let Err(error) = &received
        && error.is_panic()
    {
        return Err(error.clone());
    }
    let ack = Acknowledgement::result(&[1]);
    // It says that this succeeded even if it did not.
    report_received(ctx, data.clone(), &ack, received.as_ref().err());
    if received.is_err() {
        return Ok(None);
    }
    let called = callbacks::receive_packet(ctx, router, Path::Clients, packet, data, &ack.bytes)?;
    Ok(called.is_ok().then_some(ack.bytes))
}

/// `OnAcknowledgementPacket`.
pub(crate) fn acknowledge_packet(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    packet: &Packet,
    payload: &Payload,
    acknowledgement: &[u8],
    relayer: &str,
) -> Result<()> {
    let (data, amount) = decode(payload)?;
    let was_received = acknowledgement != *ERROR_ACKNOWLEDGEMENT;
    let ack = if was_received {
        send::decode_acknowledgement(acknowledgement)?
    } else {
        let error = "ABCI code: 16: error handling packet: see events for details";
        AckResponse::Error(error.into())
    };
    let is_success = matches!(ack, AckResponse::Result(_));
    ratelimit::settle_sent_packet(ctx, packet, &for_limits(&data), is_success)?;
    if was_received {
        check_acknowledgement(&ack, acknowledgement)?;
    } else {
        send::refund(ctx, packet, &data, amount)?;
    }
    send::report_acknowledged(ctx, &data, &ack);
    let acknowledgement = Some(acknowledgement);
    callbacks::settle_packet(
        ctx,
        router,
        Path::Clients,
        packet,
        &data,
        acknowledgement,
        relayer,
    )
}

/// Only an acknowledgement of a success, as Go encodes it, is one of a packet
/// that was received.
fn check_acknowledgement(ack: &AckResponse, bytes: &[u8]) -> Result<()> {
    let (expected, is_success) = match ack {
        AckResponse::Result(result) => {
            let result = cosmwasm_std::Binary::new(result.clone()).to_base64();
            (format!(r#"{{"result":"{result}"}}"#), true)
        }
        AckResponse::Error(error) => (format!(r#"{{"error":{}}}"#, escape_string(error)), false),
        AckResponse::Empty => ("{}".into(), false),
    };
    let expected = gostr::to_go_bytes(&expected);
    if *expected != *bytes {
        return Err(invalid_type(format!(
            "acknowledgement did not marshal to expected bytes: {} ≠ {}",
            hex::encode_upper(expected),
            hex::encode_upper(bytes)
        )));
    }
    if !is_success {
        return Err(invalid_request(
            "cannot pass in a custom error acknowledgement with IBC v2",
        ));
    }
    Ok(())
}

/// `OnTimeoutPacket`.
pub(crate) fn time_out_packet(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    packet: &Packet,
    payload: &Payload,
    relayer: &str,
) -> Result<()> {
    let (data, amount) = decode(payload)?;
    ratelimit::settle_sent_packet(ctx, packet, &for_limits(&data), false)?;
    send::refund_and_report(ctx, packet, &data, amount)?;
    callbacks::settle_packet(ctx, router, Path::Clients, packet, &data, None, relayer)
}
