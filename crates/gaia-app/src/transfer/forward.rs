//! ibc-apps `packet-forward-middleware` v10: tokens that are received to be
//! sent on to another chain, as the packet's memo asks.
//!
//! The acknowledgement of the first packet waits for that of the second.

use celestia_proto::packetforward::v1::InFlightPacket;
use cosmos_sdk_ibc::forward::{Middleware, RefundAction, remaining_after_retry};
use x_ibc::channel::AckResponse;
use x_packetforward::memo::{ForwardMetadata, Recv, on_recv_with, retry_next};
use x_packetforward::middleware::{
    PacketForwardMiddleware, forward_msg_transfer, get_receiver, original_packet,
};
use x_packetforward::{STORE_KEY, refund_packet_key, set_in_flight_packet};

use super::*;
use crate::{ibc, ratelimit};

/// Identifier errors in acknowledgements include the linked IBC host.
const FORWARD: Middleware =
    Middleware::for_modules(crate::MODULES).expect("Gaia v29 packet-forward and IBC host releases");

/// The middleware's `OnRecvPacket`. `None` if the packet was sent on.
pub(crate) fn receive_packet(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    packet: &Packet,
) -> Result<Option<Acknowledgement>> {
    // Packet-forward tries ModuleCdc first. The transfer app can still
    // decode a packet with its v10 struct codec after jsonpb rejects it.
    let Ok(data) = PacketData::decode(&packet.data) else {
        return super::receive_packet(ctx, router, packet).map(Some);
    };
    let metadata = match on_recv_with(&data.memo, FORWARD) {
        Recv::NotForward => return super::receive_packet(ctx, router, packet).map(Some),
        Recv::Forward(metadata) => metadata,
        Recv::Error(error) => return Ok(Some(refuse(&error))),
        Recv::NilForwardPanic => {
            let error = "invalid memory address or nil pointer dereference";
            return Err(sdk::error::go_panic(error));
        }
    };
    match receive_and_send(ctx, router, packet, &data, &metadata) {
        Ok(()) => Ok(None),
        Err(error) if error.is_panic() || ctx.gas.first_out_of_gas().is_some() => Err(error),
        Err(error) => Ok(Some(refuse(&error.log))),
    }
}

/// `newErrorAcknowledgement`.
fn refuse(error: &str) -> Acknowledgement {
    Acknowledgement {
        success: false,
        bytes: FORWARD.error_acknowledgement(&gostr::to_go_bytes(error)),
    }
}

fn amount(data: &PacketData) -> Result<Int> {
    let amount = &data.amount;
    Int::parse(amount).map_err(|_| {
        x_ibc::errors::unregistered(format!("error parsing amount for forward: {amount}"))
    })
}

fn receive_and_send(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    packet: &Packet,
    data: &PacketData,
    metadata: &ForwardMetadata,
) -> Result<()> {
    // An account of the sender, so that they cannot use someone else's.
    let account = get_receiver(&packet.destination_channel, &data.sender);
    let mut received = packet.clone();
    received.data = PacketData {
        receiver: account.clone(),
        memo: String::new(),
        ..data.clone()
    }
    .marshal_unsorted();
    let ack = super::receive_packet(ctx, router, &received)?;
    if !ack.success {
        let ack = String::from_utf8_lossy(&ack.bytes);
        return Err(x_ibc::errors::unregistered(format!(
            "error receiving packet: ack error: {ack}"
        )));
    }

    let denom = Denom::received(packet, &data.denom).0.local_name();
    let token = relay::new_coin(&denom, amount(data)?)?;
    let (timeout, retries) = PacketForwardMiddleware::new(()).timeout_and_retries(metadata);
    let original = original_packet(packet, &data.sender, timeout.unsigned_abs(), retries, false);
    send_on(ctx, router, &original, metadata, &token, &account)
}

/// The part of `ForwardTransferPacket` that is the same for a retry. `original`
/// is saved for when the packet that is sent here is acknowledged.
fn send_on(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    original: &InFlightPacket,
    metadata: &ForwardMetadata,
    token: &Coin,
    sender: &str,
) -> Result<()> {
    let timeout = original.timeout.cast_signed();
    let msg = forward_msg_transfer(ctx, metadata, token, sender, timeout)?;
    let sent = send::transfer_forwarded(ctx, router, &msg.into()).map_err(|error| {
        if error.is_panic() {
            return error;
        }
        // Go uses the text as a format string.
        sdk::error::sdk::insufficient_funds(format::without_arguments(&error.log))
    })?;
    let key = refund_packet_key(&metadata.channel, &metadata.port, sent.sequence);
    set_in_flight_packet(ctx, &key, original)
}

/// The middleware's `OnAcknowledgementPacket`: passes on the acknowledgement
/// of a packet that was forwarded. Whether it was.
pub(crate) fn acknowledge_packet(
    ctx: &mut Context<'_>,
    packet: &Packet,
    data: &PacketData,
    ack: &AckResponse,
) -> Result<bool> {
    let key = in_flight_key(packet);
    let Some(original) = in_flight_packet(ctx, &key)? else {
        return Ok(false);
    };
    ctx.delete(STORE_KEY, &key)?;
    pass_on(ctx, packet, data, original, ack)?;
    Ok(true)
}

/// The middleware's `OnTimeoutPacket`: sends a packet that was forwarded again,
/// until there are no retries left.
pub(crate) fn time_out_packet(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    packet: &Packet,
    data: &PacketData,
    relayer: &str,
) -> Result<()> {
    let key = in_flight_key(packet);
    let Some(mut original) = in_flight_packet(ctx, &key)? else {
        return send::refund_timed_out(ctx, router, packet, data, relayer);
    };
    // `RemoveInFlightPacket` looks again.
    if ctx.has(STORE_KEY, &key)? {
        ctx.delete(STORE_KEY, &key)?;
    }
    let remaining = match remaining_after_retry(
        original.retries_remaining,
        &original.refund_channel_id,
        &original.refund_port_id,
    ) {
        Ok(remaining) => remaining,
        Err(cause) => {
            let bytes = FORWARD.rules().error_message(&gostr::to_go_bytes(&cause));
            let ack = AckResponse::Error(gostr::from_go_vec(bytes));
            return pass_on(ctx, packet, data, original, &ack);
        }
    };
    send::refund_timed_out(ctx, router, packet, data, relayer)?;

    let next = retry_next(&data.memo, FORWARD.rules())
        .map_err(|e| x_ibc::errors::unregistered(format!("error unmarshaling memo json: {e}")))?;
    let metadata = ForwardMetadata {
        receiver: data.receiver.clone(),
        port: packet.source_port.clone(),
        channel: packet.source_channel.clone(),
        next,
        ..ForwardMetadata::default()
    };
    let denom = Denom::parse(&data.denom)?.local_name();
    let token = relay::new_coin(&denom, amount(data)?)?;
    if original.nonrefundable {
        return Err(x_ibc::errors::unregistered(
            "unsupported feature: nonrefundable",
        ));
    }
    original.retries_remaining = remaining;
    send_on(ctx, router, &original, &metadata, &token, &data.sender)
}

fn in_flight_key(packet: &Packet) -> Vec<u8> {
    refund_packet_key(&packet.source_channel, &packet.source_port, packet.sequence)
}

/// What was saved about the packet if it was forwarded.
fn in_flight_packet(ctx: &mut Context<'_>, key: &[u8]) -> Result<Option<InFlightPacket>> {
    if !ctx.has(STORE_KEY, key)? {
        return Ok(None);
    }
    let original = ctx.get(STORE_KEY, key)?.unwrap_or_default();
    InFlightPacket::decode(original.as_slice())
        .map(Some)
        .map_err(|e| sdk::error::go_panic(e.to_string()))
}

/// `WriteAcknowledgementForForwardedPacket`: acknowledges the packet that was
/// received here as the one that was sent on, `packet`, was.
fn pass_on(
    ctx: &mut Context<'_>,
    packet: &Packet,
    data: &PacketData,
    original: InFlightPacket,
    ack: &AckResponse,
) -> Result<()> {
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
    ibc::write_acknowledgement(ctx, &original, &ack)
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
    let (port, channel) = (&packet.source_port, &packet.source_channel);
    let refund = FORWARD.refund((port, channel), (from_port, from_channel), &data.denom);
    let denom = Denom::from_trace(refund.trace);
    let coin = relay::new_coin(&denom.local_name(), amount)?;
    let coins = Coins(vec![coin.clone()]);
    let escrow = x_transfer::escrow_address(port, channel);
    let from_escrow = x_transfer::escrow_address(from_port, from_channel);
    match refund.action {
        RefundAction::MintToEscrow => {
            mint(ctx, &coin, &from_escrow)?;
            relay::add_escrow(ctx, &coin)
        }
        RefundAction::BurnEscrow => {
            x_bank::send_from_account_to_module(ctx, &escrow, "transfer", &coins)?;
            x_bank::burn_coins(ctx, "transfer", &coins)
                .map_err(|e| sdk::error::go_panic(format!("cannot burn coins: {}", e.log)))?;
            relay::sub_escrow(ctx, &coin)
        }
        RefundAction::MoveEscrow => x_bank::send_coins(ctx, &escrow, &from_escrow, &coins),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use celestia_proto::Any;
    use celestia_proto::cosmos::bank::v1beta1::Params as BankParams;
    use celestia_proto::ibc::applications::transfer::v1::Params;
    use celestia_proto::ibc::core::channel::v1::{Channel, Counterparty, State};
    use celestia_proto::ibc::core::client::v1::Height;
    use sdk::store::{Kind, MultiStore};
    use sdk::{ExecMode, Header};

    use super::*;

    const FROM: &str = "channel-339";
    const TO: &str = "channel-141";
    /// Who sent the forwarded packet.
    const ACCOUNT: [u8; 20] = [3; 20];

    /// A chain that received 40 of a token from `FROM` and sent it on to `TO`
    /// in packet 9. All of it is in escrow for `TO`, unless it came from there.
    fn forwarded<T>(
        path: &str,
        retries: i32,
        run: impl FnOnce(&mut Context<'_>, &Packet, &PacketData) -> T,
    ) -> T {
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
        if !denom.came_through(PORT, TO) {
            let coin = Coin::new(&name, 40);
            x_bank::set_balance(ctx, &escrow(TO), &coin).unwrap();
            x_bank::set_supply(ctx, &coin).unwrap();
            relay::add_escrow(ctx, &coin).unwrap();
        }
        let data = PacketData {
            denom: denom.path(),
            amount: "40".into(),
            sender: x_auth::bech32(&ACCOUNT).unwrap(),
            receiver: "osmo1receiver".into(),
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
            retries_remaining: retries,
            timeout: 600_000_000_000,
            ..InFlightPacket::default()
        };
        set_in_flight_packet(ctx, &refund_packet_key(TO, PORT, 9), &original).unwrap();
        let packet = Packet {
            sequence: 9,
            source_port: PORT.into(),
            source_channel: TO.into(),
            data: data.marshal_unsorted(),
            ..Packet::default()
        };
        run(ctx, &packet, &data)
    }

    fn escrow(channel: &str) -> Vec<u8> {
        x_transfer::escrow_address(PORT, channel).to_vec()
    }

    /// What is in escrow for `FROM` and `TO`, the supply and the total in
    /// escrow.
    fn tokens(ctx: &mut Context<'_>, data: &PacketData) -> [String; 4] {
        let name = Denom::parse(&data.denom).unwrap().local_name();
        let [from, to] = [FROM, TO].map(|channel| {
            let balance = x_bank::get_balance(ctx, &escrow(channel), &name).unwrap();
            balance.amount.to_string()
        });
        let supply = x_bank::get_supply(ctx, &name).unwrap().amount.to_string();
        let total = x_transfer::get_total_escrow_for_denom(ctx, &name).unwrap();
        [from, to, supply, total.amount]
    }

    /// The acknowledgement of the packet that was received, if any.
    fn written(ctx: &mut Context<'_>) -> Option<Vec<u8>> {
        let key = x_ibc::host::packet_acknowledgement_key(PORT, FROM, 7);
        ctx.get(x_ibc::STORE_KEY, &key).unwrap()
    }

    fn commitment(json: &[u8]) -> Vec<u8> {
        x_ibc::channel::commit_acknowledgement(json)
    }

    fn acknowledge(path: &str, ack: &AckResponse) -> ([String; 4], Vec<u8>) {
        forwarded(path, 0, |ctx, packet, data| {
            assert!(acknowledge_packet(ctx, packet, data, ack).unwrap());
            // Only once, and only this packet.
            assert!(!acknowledge_packet(ctx, packet, data, ack).unwrap());
            let mut other = packet.clone();
            other.sequence = 8;
            assert!(!acknowledge_packet(ctx, &other, data, ack).unwrap());
            (tokens(ctx, data), written(ctx).unwrap())
        })
    }

    /// Makes `TO` a channel that packets can be sent to.
    fn open_channel(ctx: &mut Context<'_>) {
        use celestia_proto::ibc::core::connection::v1::{ConnectionEnd, State as ConnectionState};
        use celestia_proto::ibc::lightclients::tendermint::v1::{ClientState, ConsensusState};
        use protobuf_wkt::{Duration, Timestamp};
        use x_ibc::lightclients::tendermint as tm;

        let height = Height {
            revision_number: 1,
            revision_height: 5,
        };
        let client = ClientState {
            latest_height: Some(height),
            trusting_period: Some(Duration {
                seconds: 1_000,
                nanos: 0,
            }),
            ..ClientState::default()
        };
        let consensus = ConsensusState {
            timestamp: Some(Timestamp {
                seconds: 1,
                nanos: 0,
            }),
            ..ConsensusState::default()
        };
        ctx.header.time.seconds = 2;
        let id = "07-tendermint-0";
        let params = celestia_proto::ibc::core::client::v1::Params {
            allowed_clients: vec!["07-tendermint".into()],
        };
        x_ibc::client::set_params(ctx, &params).unwrap();
        tm::initialize(ctx, id, &client, &Any::pack(&consensus)).unwrap();
        let connection = ConnectionEnd {
            client_id: id.into(),
            state: ConnectionState::Open.into(),
            ..ConnectionEnd::default()
        };
        x_ibc::connection::set_connection(ctx, "connection-0", &connection).unwrap();
        let channel = Channel {
            state: State::Open.into(),
            ordering: 1,
            counterparty: Some(Counterparty {
                port_id: PORT.into(),
                channel_id: "channel-0".into(),
            }),
            connection_hops: vec!["connection-0".into()],
            version: VERSION.into(),
            ..Channel::default()
        };
        x_ibc::channel::set_channel(ctx, PORT, TO, &channel).unwrap();
        x_ibc::channel::set_next_sequence_send(ctx, PORT, TO, 10).unwrap();
        let enabled = Params {
            send_enabled: true,
            receive_enabled: true,
        };
        x_transfer::set_params(ctx, &enabled).unwrap();
        let bank = BankParams {
            default_send_enabled: true,
            ..BankParams::default()
        };
        x_bank::set_params(ctx, bank).unwrap();
    }

    #[test]
    fn jsonpb_falls_through_to_the_v10_transfer_decoder() {
        forwarded("uatom", 1, |ctx, packet, _| {
            let contracts = crate::wasm::Contracts::new(std::path::PathBuf::new());
            let mut input = packet.clone();
            // Only the v10 transfer app recognizes the folded field name.
            // Its invalid amount must decide the acknowledgement.
            input.data = br#"{"amount":"0","MEMO":"{\"forward\":{}}"}"#.to_vec();
            let transfer =
                super::super::receive_packet(ctx, Router::new(&contracts, None, 0), &input)
                    .unwrap();
            assert!(!transfer.success);
            let forwarded = receive_packet(ctx, Router::new(&contracts, None, 0), &input)
                .unwrap()
                .unwrap();
            assert_eq!(forwarded.bytes, transfer.bytes);
            input.data = br#"{"amount":"0","memo":"{\"forward\":{}}"}"#.to_vec();
            let exact = receive_packet(ctx, Router::new(&contracts, None, 0), &input)
                .unwrap()
                .unwrap();
            assert_ne!(exact.bytes, transfer.bytes);
        });
    }

    #[test]
    fn rejected_route_matches_the_v10_keeper_commitment() {
        forwarded("uatom", 1, |ctx, packet, data| {
            let contracts = crate::wasm::Contracts::new(std::path::PathBuf::new());
            let router = Router::new(&contracts, None, 0);
            let mut input = packet.clone();
            input.data = PacketData {
                memo: r#"{"forward":{"receiver":"alice","port":"","channel":"","next":null}}"#
                    .into(),
                ..data.clone()
            }
            .marshal_unsorted();
            let ack = receive_packet(ctx, router, &input).unwrap().unwrap();
            assert!(!ack.success);
            // OnRecvPacket and CommitAcknowledgement from the v10.6.0
            // packet-forward keeper linked against ibc-go v10.7.0.
            assert_eq!(
                hex::encode(commitment(&ack.bytes)),
                "6503ef9a787e8c9617eab82be493139d6b790b65a4b32c3c75ba0138d0cf3c6d"
            );
        });
    }

    #[test]
    fn refuses_invalid_memos() {
        forwarded("uatom", 1, |ctx, packet, data| {
            let contracts = crate::wasm::Contracts::new(std::path::PathBuf::new());
            let router = Router::new(&contracts, None, 0);
            let mut receive = |fields: &str| {
                let memo = format!(r#"{{"forward":{{"port":"transfer",{fields}}}}}"#);
                let mut packet = packet.clone();
                packet.data = PacketData {
                    memo,
                    ..data.clone()
                }
                .marshal_unsorted();
                let ack = receive_packet(ctx, router, &packet);
                ack.map(|ack| String::from_utf8(ack.unwrap().bytes).unwrap())
            };
            let start = r#"{"error":"packet-forward-middleware error: "#;
            // From mainnet's block 34457483.
            let memo = r#""receiver":"a","channel":"channel-141","timeout":"1797993223000000000","retries":2"#;
            let expected = r#"error parsing forward metadata: time: missing unit in duration \"1797993223000000000\""}"#;
            assert_eq!(receive(memo).unwrap(), format!("{start}{expected}"));
            let expected = r#"error parsing forward metadata: invalid duration"}"#;
            let ack = receive(r#""receiver":"a","timeout":null"#).unwrap();
            assert_eq!(ack, format!("{start}{expected}"));
            let expected = r#"failed to validate metadata. receiver cannot be empty"}"#;
            let ack = receive(r#""channel":"channel-141""#).unwrap();
            assert_eq!(ack, format!("{start}{expected}"));
            // The host module path is part of the acknowledgement on the wire.
            let expected = concat!(
                "failed to validate metadata: identifier ch has invalid length: 2, ",
                "must be between 8-64 characters: invalid identifier ",
                r#"[cosmos/ibc-go/v10@v10.7.0/modules/core/24-host/validate.go:49]"}"#,
            );
            let ack = receive(r#""receiver":"alice","channel":"ch","next":null"#).unwrap();
            assert_eq!(ack, format!("{start}{expected}"));
        });
    }

    fn time_out(ctx: &mut Context<'_>, packet: &Packet, data: &PacketData) {
        let contracts = crate::wasm::Contracts::new(std::path::PathBuf::new());
        let router = Router::new(&contracts, None, 0);
        time_out_packet(ctx, router, packet, data, "").unwrap();
    }

    #[test]
    fn forwards_again_after_a_timeout() {
        forwarded("uatom", 1, |ctx, packet, data| {
            open_channel(ctx);
            time_out(ctx, packet, data);
            // They are in escrow again, for the packet 10.
            assert_eq!(tokens(ctx, data), ["0", "40", "40", "40"]);
            assert_eq!(written(ctx), None);
            assert!(!ctx.has(STORE_KEY, &refund_packet_key(TO, PORT, 9)).unwrap());
            let retry = in_flight_packet(ctx, &refund_packet_key(TO, PORT, 10)).unwrap();
            assert_eq!(retry.unwrap().retries_remaining, 0);
            let kinds: Vec<_> = ctx.events.take().into_iter().map(|e| e.r#type).collect();
            let position = |kind: &str| kinds.iter().position(|k| k == kind).unwrap();
            assert!(position("timeout") < position("send_packet"));

            // That was the last time.
            let mut last = packet.clone();
            last.sequence = 10;
            time_out(ctx, &last, data);
            assert_eq!(tokens(ctx, data), ["40", "0", "40", "40"]);
            let error = br#"{"error":"packet-forward-middleware error: giving up on packet on channel (channel-339) port (transfer) after max retries"}"#;
            assert_eq!(written(ctx).unwrap(), commitment(error));
        });
    }

    #[test]
    fn refunds_a_timed_out_packet_that_was_not_forwarded() {
        forwarded("uatom", 1, |ctx, packet, data| {
            open_channel(ctx);
            let mut other = packet.clone();
            other.sequence = 8;
            time_out(ctx, &other, data);
            let balance = x_bank::get_balance(ctx, &ACCOUNT, "uatom").unwrap();
            assert_eq!(balance.amount.to_string(), "40");
            let events = ctx.events.take();
            let event = events.iter().find(|e| e.r#type == "timeout").unwrap();
            assert_eq!(event.attributes[0].value, data.sender);
            let tokens = r#"{"denom":{"base":"uatom","trace":null},"amount":"40"}"#;
            assert_eq!(event.attributes[1].value, tokens);
        });
    }

    #[test]
    fn passes_on_acknowledgements() {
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
        // Only the nearest hop determines the bank operation.
        let (tokens, _) = acknowledge("transfer/channel-339/transfer/channel-141/uosmo", &failed);
        assert_eq!(tokens, ["0", "0", "0", "0"]);
        let (tokens, _) = acknowledge("transfer/channel-141/transfer/channel-339/uluna", &failed);
        assert_eq!(tokens, ["40", "0", "40", "40"]);
    }

    #[derive(serde::Deserialize)]
    struct Fixtures {
        state: Vec<(String, cosmwasm_std::Binary, cosmwasm_std::Binary)>,
        cases: Vec<Case>,
    }

    #[derive(serde::Deserialize)]
    struct Case {
        data: String,
        /// `None` if Go panicked.
        ack: Option<String>,
        gas: u64,
        events: Vec<crate::handshake::tests::EmittedEvent>,
    }

    /// Receives packets as Gaia v29.2.1 did in a test.
    #[test]
    fn answers_as_go_does() {
        crate::configure_shared_crates().unwrap();
        sdk::version::set_app_version(12);
        let fixtures = include_str!("../../testdata/forwards.json");
        let fixtures: Fixtures = serde_json::from_str(fixtures).unwrap();
        let mut stores = MultiStore::new();
        for store in [
            "acc",
            "bank",
            "ibc",
            "transfer",
            "ratelimit",
            STORE_KEY,
            "08-wasm",
        ] {
            stores.mount(store, Kind::Iavl).unwrap();
        }
        let header = Header {
            height: 100,
            time: protobuf_wkt::Timestamp {
                seconds: 1_700_000_000,
                nanos: 0,
            },
            ..Header::default()
        };
        let ctx = &mut Context::new(&mut stores, header, ExecMode::Finalize);
        for (store, key, value) in &fixtures.state {
            ctx.set(store, key.to_vec(), value.to_vec()).unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let contracts = crate::wasm::Contracts::new(dir.path().to_owned());
        let router = Router::new(&contracts, None, 0);
        let mut differences = vec![];
        for case in &fixtures.cases {
            let packet = Packet {
                sequence: 1,
                source_port: PORT.into(),
                source_channel: "channel-0".into(),
                destination_port: PORT.into(),
                destination_channel: "channel-1".into(),
                data: case.data.clone().into_bytes(),
                timeout_timestamp: 1_800_000_000_000_000_000,
                ..Packet::default()
            };
            let branch = ctx.branch();
            let gas = ctx.gas.consumed();
            let ack = sdk::error::recover(|| ratelimit::receive_packet(ctx, router, &packet));
            let gas = ctx.gas.consumed() - gas;
            let events = crate::handshake::tests::take_events(ctx);
            ctx.discard(branch);
            let ack = match ack {
                Ok(ack) => ack.map(|ack| String::from_utf8(ack.bytes).unwrap()),
                Err(error) => {
                    assert!(error.is_panic(), "{}: {error}", case.data);
                    None
                }
            };
            if ack != case.ack || ack.is_some() && (gas != case.gas || events != case.events) {
                differences.push(format!(
                    "{}\n  {ack:?} with gas {gas} and {events:?} instead of\n  {:?} with {} and {:?}",
                    case.data, case.ack, case.gas, case.events
                ));
            }
            assert!(crate::UNSUPPORTED.take().is_none(), "{}", case.data);
        }
        let count = differences.len();
        assert!(count == 0, "{count} differ:\n{}", differences.join("\n"));
    }
}
