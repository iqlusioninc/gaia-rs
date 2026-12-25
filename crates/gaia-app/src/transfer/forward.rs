//! ibc-apps `packet-forward-middleware` v10: tokens that are received to be
//! sent on to another chain, as the packet's memo asks.
//!
//! The acknowledgement of the first packet waits for that of the second.

use celestia_proto::packetforward::v1::InFlightPacket;
use x_ibc::channel::AckResponse;
use x_packetforward::memo::{ForwardMetadata, Pfm, Recv, on_recv};
use x_packetforward::middleware::{PacketForwardMiddleware, forward_msg_transfer, get_receiver};
use x_packetforward::{STORE_KEY, refund_packet_key, set_in_flight_packet};

use super::*;
use crate::{ibc, ratelimit};

/// The middleware's `OnRecvPacket`. `None` if the packet was sent on.
pub(crate) fn receive_packet(
    ctx: &mut Context<'_>,
    packet: &Packet,
) -> Result<Option<Acknowledgement>> {
    let data = packet_data(packet, &[])?;
    let metadata = match on_recv(&data.memo, Pfm::Upstream) {
        Recv::NotForward => return super::receive_packet(ctx, packet).map(Some),
        Recv::Forward(metadata) => metadata,
        // The acknowledgement has the error's text, which can name a file of
        // the Go source.
        Recv::Error(_) | Recv::NilForwardPanic => {
            return Err(unsupported("an invalid memo to forward a packet"));
        }
    };
    match receive_and_send(ctx, packet, &data, &metadata) {
        Ok(()) => Ok(None),
        Err(error) if error.is_panic() || ctx.gas.first_out_of_gas().is_some() => Err(error),
        Err(error) => Ok(Some(Acknowledgement::error_string(&format!(
            "packet-forward-middleware error: {}",
            error.log
        )))),
    }
}

fn receive_and_send(
    ctx: &mut Context<'_>,
    packet: &Packet,
    data: &PacketData,
    metadata: &ForwardMetadata,
) -> Result<()> {
    if metadata.port != PORT {
        let port = &metadata.port;
        return Err(unsupported(&format!("forwarding to the port {port}")));
    }
    // An account of the sender, so that they cannot use someone else's.
    let account = get_receiver(&packet.destination_channel, &data.sender);
    let mut received = packet.clone();
    received.data = PacketData {
        receiver: account.clone(),
        memo: String::new(),
        ..data.clone()
    }
    .marshal_unsorted();
    let ack = super::receive_packet(ctx, &received)?;
    if !ack.success {
        let ack = String::from_utf8_lossy(&ack.bytes);
        return Err(x_ibc::errors::unregistered(format!(
            "error receiving packet: ack error: {ack}"
        )));
    }

    let denom = Denom::received(packet, &data.denom)?.0.local_name();
    let token = relay::new_coin(&denom, validate(data)?)?;
    let (timeout, retries) = PacketForwardMiddleware::new(()).timeout_and_retries(metadata);
    let msg = forward_msg_transfer(ctx, metadata, &token, &account, timeout)?;
    let sent = send::transfer_forwarded(ctx, &msg).map_err(|error| {
        if error.is_panic() {
            return error;
        }
        if error.log.contains('%') {
            // Go uses the text as a format string.
            return unsupported("a percent sign in the error of a forwarded packet");
        }
        sdk::error::sdk::insufficient_funds(error.log)
    })?;

    let height = packet.timeout_height.unwrap_or_default();
    let original = InFlightPacket {
        original_sender_address: data.sender.clone(),
        refund_channel_id: packet.destination_channel.clone(),
        refund_port_id: packet.destination_port.clone(),
        packet_src_channel_id: packet.source_channel.clone(),
        packet_src_port_id: packet.source_port.clone(),
        packet_timeout_timestamp: packet.timeout_timestamp,
        packet_timeout_height: x_ibc::height::to_string(&height),
        packet_data: packet.data.clone(),
        refund_sequence: packet.sequence,
        retries_remaining: retries.into(),
        timeout: timeout.unsigned_abs(),
        nonrefundable: false,
    };
    let key = refund_packet_key(&metadata.channel, &metadata.port, sent.sequence);
    set_in_flight_packet(ctx, &key, &original)
}

/// The middleware's `OnAcknowledgementPacket`: passes on the acknowledgement
/// of a packet that was forwarded. Whether it was.
pub(crate) fn acknowledge_packet(
    ctx: &mut Context<'_>,
    packet: &Packet,
    data: &PacketData,
    ack: &AckResponse,
) -> Result<bool> {
    let (port, channel) = (&packet.source_port, &packet.source_channel);
    let key = refund_packet_key(channel, port, packet.sequence);
    if !ctx.has(STORE_KEY, &key)? {
        return Ok(false);
    }
    let original = ctx.get(STORE_KEY, &key)?.unwrap_or_default();
    ctx.delete(STORE_KEY, &key)?;
    let original = InFlightPacket::decode(original.as_slice())
        .map_err(|e| sdk::error::go_panic(e.to_string()))?;

    let (port, channel) = (&original.refund_port_id, &original.refund_channel_id);
    if x_ibc::channel::get_channel(ctx, port, channel)?.is_none() {
        return Err(x_ibc::errors::unregistered(
            "could not retrieve module from port-id",
        ));
    }
    if original.nonrefundable {
        return Err(x_ibc::errors::unregistered(
            "unsupported feature: nonrefundable",
        ));
    }
    let was_received = matches!(ack, AckResponse::Result(_));
    if !was_received {
        return_tokens(ctx, packet, data, (port, channel))?;
    }

    let height = x_ibc::height::parse(&original.packet_timeout_height)
        .map_err(|e| sdk::error::go_panic(e.log))?;
    let original = Packet {
        sequence: original.refund_sequence,
        source_port: original.packet_src_port_id,
        source_channel: original.packet_src_channel_id,
        destination_port: original.refund_port_id,
        destination_channel: original.refund_channel_id,
        data: original.packet_data,
        timeout_height: Some(height),
        timeout_timestamp: original.packet_timeout_timestamp,
    };
    ratelimit::settle_received_packet(ctx, &original, was_received)?;
    let ack = x_ibc::channel::marshal_acknowledgement_go(ack, false);
    ibc::write_acknowledgement(ctx, &original, &ack)?;
    Ok(true)
}

/// Undoes both transfers of a packet that was forwarded in vain. The chain that
/// it came from then refunds the sender.
fn return_tokens(
    ctx: &mut Context<'_>,
    packet: &Packet,
    data: &PacketData,
    (from_port, from_channel): (&str, &str),
) -> Result<()> {
    if data.denom.starts_with("ibc/") {
        return Err(unsupported("a forwarded token without its path"));
    }
    let amount = Int::parse(&data.amount).map_err(|_| {
        x_ibc::errors::unregistered(format!(
            "failed to parse amount from packet data for forward refund: {}",
            data.amount
        ))
    })?;
    let denom = Denom::parse(&data.denom)?;
    let coin = relay::new_coin(&denom.local_name(), amount)?;
    let coins = Coins(vec![coin.clone()]);
    let (port, channel) = (&packet.source_port, &packet.source_channel);
    let escrow = x_transfer::escrow_address(port, channel);
    let from_escrow = x_transfer::escrow_address(from_port, from_channel);
    if denom.came_through(port, channel) {
        // They were burned when they were sent, after they left escrow.
        mint(ctx, &coin, &from_escrow)?;
        relay::add_escrow(ctx, &coin)
    } else if denom.came_through(from_port, from_channel) {
        // They were minted when they were received.
        x_bank::send_from_account_to_module(ctx, &escrow, "transfer", &coins)?;
        x_bank::burn_coins(ctx, "transfer", &coins)
            .map_err(|e| sdk::error::go_panic(format!("cannot burn coins: {}", e.log)))?;
        relay::sub_escrow(ctx, &coin)
    } else {
        x_bank::send_coins(ctx, &escrow, &from_escrow, &coins)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use celestia_proto::ibc::core::channel::v1::{Channel, State};
    use sdk::store::{Kind, MultiStore};
    use sdk::{ExecMode, Header};

    use super::*;

    const FROM: &str = "channel-339";
    const TO: &str = "channel-141";

    /// Acknowledges a forwarded packet with 40 of a token, all of which is in
    /// escrow for `TO` unless it came from there. Returns what is in escrow for
    /// `FROM` and `TO`, the supply, the total in escrow, and the
    /// acknowledgement that was written.
    fn acknowledge(path: &str, ack: &AckResponse) -> ([String; 4], Vec<u8>) {
        crate::configure_shared_crates().unwrap();
        sdk::version::set_app_version(12);
        let mut stores = MultiStore::new();
        for store in [
            x_auth::STORE_KEY,
            x_bank::STORE_KEY,
            x_transfer::STORE_KEY,
            x_ibc::STORE_KEY,
            STORE_KEY,
            "ratelimit",
        ] {
            stores.mount(store, Kind::Iavl).unwrap();
        }
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        let channel = Channel {
            state: State::Open.into(),
            ..Channel::default()
        };
        x_ibc::channel::set_channel(ctx, PORT, FROM, &channel).unwrap();

        let denom = Denom::parse(path).unwrap();
        let name = denom.local_name();
        let escrow = |channel| x_transfer::escrow_address(PORT, channel);
        if !denom.came_through(PORT, TO) {
            let coin = Coin::new(&name, 40);
            x_bank::set_balance(ctx, &escrow(TO), &coin).unwrap();
            x_bank::set_supply(ctx, &coin).unwrap();
            relay::add_escrow(ctx, &coin).unwrap();
        }
        let data = PacketData {
            denom: denom.path(),
            amount: "40".into(),
            ..PacketData::default()
        };
        let original = InFlightPacket {
            refund_channel_id: FROM.into(),
            refund_port_id: PORT.into(),
            packet_src_channel_id: "channel-0".into(),
            packet_src_port_id: PORT.into(),
            packet_timeout_height: "0-0".into(),
            packet_data: data.marshal_unsorted(),
            refund_sequence: 7,
            ..InFlightPacket::default()
        };
        set_in_flight_packet(ctx, &refund_packet_key(TO, PORT, 9), &original).unwrap();
        let mut packet = Packet {
            sequence: 9,
            source_port: PORT.into(),
            source_channel: TO.into(),
            ..Packet::default()
        };
        assert!(acknowledge_packet(ctx, &packet, &data, ack).unwrap());
        // Only once, and only this packet.
        assert!(!acknowledge_packet(ctx, &packet, &data, ack).unwrap());
        packet.sequence = 8;
        assert!(!acknowledge_packet(ctx, &packet, &data, ack).unwrap());

        let [from, to] = [FROM, TO].map(|channel| {
            let balance = x_bank::get_balance(ctx, &escrow(channel), &name).unwrap();
            balance.amount.to_string()
        });
        let supply = x_bank::get_supply(ctx, &name).unwrap().amount.to_string();
        let total = x_transfer::get_total_escrow_for_denom(ctx, &name).unwrap();
        let written = x_ibc::host::packet_acknowledgement_key(PORT, FROM, 7);
        let written = ctx.get(x_ibc::STORE_KEY, &written).unwrap().unwrap();
        ([from, to, supply, total.amount], written)
    }

    #[test]
    fn passes_on_acknowledgements() {
        let commitment = |json: &[u8]| x_ibc::channel::commit_acknowledgement(json);
        let (tokens, written) = acknowledge("uatom", &AckResponse::Result(vec![1]));
        assert_eq!(tokens, ["0", "40", "40", "40"]);
        assert_eq!(written, commitment(br#"{"result":"AQ=="}"#));

        let failed = AckResponse::Error("no".into());
        let (tokens, written) = acknowledge("uatom", &failed);
        assert_eq!(tokens, ["40", "0", "40", "40"]);
        assert_eq!(written, commitment(br#"{"error":"no"}"#));
    }

    #[test]
    fn undoes_transfers_that_were_not_received() {
        let failed = AckResponse::Error("no".into());
        let (tokens, _) = acknowledge("transfer/channel-339/uluna", &failed);
        assert_eq!(tokens, ["0", "0", "0", "0"]);
        let (tokens, _) = acknowledge("transfer/channel-141/uosmo", &failed);
        assert_eq!(tokens, ["40", "0", "40", "40"]);
    }
}
