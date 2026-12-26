//! Repeats packets of mainnet, with their proofs. They are from before the
//! blocks that are replayed.
#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

use celestia_proto::Any;
use celestia_proto::cosmos::bank::v1beta1::MsgSend;
use celestia_proto::ibc::applications::interchain_accounts::host::v1::Params as HostParams;
use celestia_proto::ibc::applications::interchain_accounts::v1::CosmosTx;
use celestia_proto::ibc::core::channel::v1::MsgAcknowledgement;
use prost::Name;
use sdk::coins::Coin;
use sdk::router::MsgRouter;
use x_ibc::router::Acknowledgement;

use super::*;
use crate::handshake::tests::{
    EmittedEvent, Step, code_of, prepare, repeat, take_events, with_chain,
};
use crate::router::Router;

const HOP: &str = "connection-635";
const CHANNEL: &str = "channel-393";

#[derive(Deserialize)]
struct Packets {
    /// Sends tokens of an account here, over an ordered channel.
    received: Step,
    /// The outcome of `sent`.
    acknowledged: Step,
    sent: Sent,
}

#[derive(Deserialize)]
struct Sent {
    event: EmittedEvent,
}

fn packets() -> Packets {
    serde_json::from_str(include_str!("../../testdata/interchain_packets.json")).unwrap()
}

/// The packet that is received, and the message in it.
fn received() -> (Step, Packet, MsgSend) {
    let step = packets().received;
    let message = ibc::MsgRecvPacket::decode(&*step.message().value).unwrap();
    let packet = message.packet.unwrap();
    let (_, data) = x_icahost::host::packet_data(&packet.data).unwrap();
    let mut messages = CosmosTx::decode(&*data).unwrap().messages;
    assert_eq!(messages.len(), 1);
    let send = MsgSend::decode(&*messages.remove(0).value).unwrap();
    (step, packet, send)
}

/// Gives the account what it sends.
fn fund(ctx: &mut Context<'_>, send: &MsgSend) {
    let account = sdk::address::acc_from_bech32(&send.from_address).unwrap();
    let amount = send.amount[0].amount.parse::<u64>().unwrap();
    x_bank::set_balance(ctx, &account, &Coin::new("uatom", amount)).unwrap();
}

fn balance(ctx: &mut Context<'_>, address: &str) -> String {
    let address = sdk::address::acc_from_bech32(address).unwrap();
    let coin = x_bank::get_balance(ctx, &address, "uatom").unwrap();
    coin.amount.to_string()
}

#[test]
fn runs_an_account_s_messages_as_mainnet_did() {
    with_chain(|ctx, router| {
        let (step, packet, send) = received();
        fund(ctx, &send);
        let next = packet.sequence;
        channel::set_next_sequence_recv(ctx, HOST_PORT, CHANNEL, next).unwrap();
        repeat(ctx, router, &step);
        assert_eq!(balance(ctx, &send.to_address), send.amount[0].amount);
        assert_eq!(balance(ctx, &send.from_address), "0");

        // It is the last one received now.
        let sequence = channel::get_next_sequence_recv(ctx, HOST_PORT, CHANNEL).unwrap();
        assert_eq!(sequence, Some(next + 1));
        let response = router.handle(ctx, &step.message()).unwrap();
        // `NOOP`.
        assert_eq!(response.value, [8, 1]);
        assert!(take_events(ctx).is_empty());
        channel::set_next_sequence_recv(ctx, HOST_PORT, CHANNEL, next - 1).unwrap();
        let error = code_of(router.handle(ctx, &step.message()));
        assert_eq!(error, ("channel".to_owned(), 21));
    });
}

/// Receives the packet after `change`, and returns the acknowledgement.
fn receive(
    ctx: &mut Context<'_>,
    router: &Router<'_>,
    packet: &Packet,
) -> (Acknowledgement, EmittedEvent) {
    let ack = host::receive_packet(ctx, *router, packet).unwrap();
    (ack, take_events(ctx).pop().unwrap())
}

#[test]
fn reports_why_messages_did_not_run() {
    with_chain(|ctx, router| {
        let (step, mut packet, send) = received();
        prepare(ctx, &step);
        let fails = |ctx: &mut Context<'_>, packet: &Packet, code: u32| {
            let (ack, event) = receive(ctx, router, packet);
            assert!(!ack.success);
            let start = format!(r#"{{"error":"ABCI code: {code}: "#);
            assert!(String::from_utf8(ack.bytes).unwrap().starts_with(&start));
            assert_eq!(event.0, "ics27_packet");
        };
        // Insufficient funds.
        fails(ctx, &packet, 5);

        let pack = |messages: &[MsgSend]| {
            let messages = messages.iter().map(Any::pack).collect();
            let data = InterchainAccountPacketData {
                r#type: EXECUTE,
                data: CosmosTx { messages }.encode_to_vec(),
                memo: String::new(),
            };
            encode_data(&data).unwrap()
        };
        // None run if the second one fails.
        fund(ctx, &send);
        packet.data = pack(&[send.clone(), send.clone()]);
        fails(ctx, &packet, 5);
        assert_eq!(balance(ctx, &send.from_address), send.amount[0].amount);

        // Another account's tokens.
        let other = MsgSend {
            from_address: send.to_address.clone(),
            ..send.clone()
        };
        packet.data = pack(&[other]);
        fails(ctx, &packet, 2);

        packet.data = pack(std::slice::from_ref(&send));
        let mut stranger = packet.clone();
        stranger.source_port.push('2');
        fails(ctx, &stranger, 8);

        let mut params = HostParams {
            host_enabled: true,
            allow_messages: vec!["/cosmos.gov.v1.MsgVote".into()],
        };
        x_icahost::set_params(ctx, &params).unwrap();
        fails(ctx, &packet, 2);
        params.allow_messages.push(MsgSend::type_url());
        x_icahost::set_params(ctx, &params).unwrap();
        let (ack, _) = receive(ctx, router, &packet);
        assert!(ack.success);

        params.host_enabled = false;
        x_icahost::set_params(ctx, &params).unwrap();
        fails(ctx, &packet, 2);

        params.host_enabled = true;
        x_icahost::set_params(ctx, &params).unwrap();
        packet.data = b"{}".to_vec();
        fails(ctx, &packet, 2);
        packet.data = b"no".to_vec();
        fails(ctx, &packet, 12);
    });
}

/// The packet that mainnet sent, and the message to send it.
fn sent() -> (Packets, Packet, MsgSendTx) {
    let packets = packets();
    let message = MsgAcknowledgement::decode(&*packets.acknowledged.message().value).unwrap();
    let packet = message.packet.unwrap();
    let (r#type, data) = x_icahost::host::packet_data(&packet.data).unwrap();
    let message = MsgSendTx {
        owner: packet.source_port.strip_prefix(PORT_PREFIX).unwrap().into(),
        connection_id: HOP.into(),
        packet_data: Some(InterchainAccountPacketData {
            r#type,
            data,
            memo: String::new(),
        }),
        relative_timeout: 1_000_000_000,
    };
    (packets, packet, message)
}

#[test]
fn sends_messages_for_an_account_as_mainnet_did() {
    with_chain(|ctx, router| {
        let (packets, packet, mut message) = sent();
        prepare(ctx, &packets.acknowledged);
        let (port, id) = (&packet.source_port, &packet.source_channel);
        channel::set_next_sequence_send(ctx, port, id, packet.sequence).unwrap();
        channel::set_next_sequence_ack(ctx, port, id, packet.sequence).unwrap();
        let error = code_of(router.handle(ctx, &Any::pack(&message)));
        assert_eq!(error, ("interchainaccounts".to_owned(), 11));

        ctx.set(
            STORE,
            key("activeChannel", port, HOP),
            id.as_bytes().to_vec(),
        )
        .unwrap();
        // Until the time that mainnet's packet had.
        let now = u64::try_from(x_ibc::lightclients::tendermint::block_time(ctx)).unwrap();
        message.relative_timeout = packet.timeout_timestamp - now;
        router.validate_basic(&Any::pack(&message)).unwrap();
        let response = router.handle(ctx, &Any::pack(&message)).unwrap();
        let response = MsgSendTxResponse::decode(&*response.value).unwrap();
        assert_eq!(response.sequence, packet.sequence);
        let mut event = take_events(ctx).remove(0);
        let mut expected = packets.sent.event;
        // A contract sent it, and Go sorts the attributes to tell the contract.
        event.1.sort();
        expected.1.sort();
        assert_eq!(event, expected);

        repeat(ctx, router, &packets.acknowledged);
        let pending = channel::get_packet_commitment(ctx, port, id, packet.sequence);
        assert!(pending.unwrap().is_empty());
    });
}

#[test]
fn checks_what_an_account_sends() {
    let (_, _, message) = sent();
    validate_send(&message).unwrap();
    let fails = |change: &dyn Fn(&mut MsgSendTx)| {
        let mut message = message.clone();
        change(&mut message);
        let error = validate_send(&message).unwrap_err();
        (error.codespace.to_string(), error.code)
    };
    fn data(message: &mut MsgSendTx) -> &mut InterchainAccountPacketData {
        message.packet_data.as_mut().unwrap()
    }
    let invalid = ("interchainaccounts".to_owned(), 6);
    assert_eq!(fails(&|m| data(m).r#type = 0), invalid);
    assert_eq!(fails(&|m| data(m).data.clear()), invalid);
    let memo = "a".repeat(MAX_MEMO + 1);
    assert_eq!(fails(&|m| data(m).memo = memo.clone()), invalid);
    assert_eq!(fails(&|m| m.packet_data = None), invalid);
    assert_eq!(fails(&|m| m.owner = " ".into()), ("ibc".to_owned(), 5));
    assert_eq!(fails(&|m| m.relative_timeout = 0), ("ibc".to_owned(), 8));
    fails(&|m| m.connection_id.clear());
}

#[test]
fn stops_at_a_memo_that_may_ask_for_a_callback() {
    with_chain(|ctx, _| {
        for (memo, stops) in [
            ("", false),
            ("hello <there>", false),
            (r#"{"src_callback":{"address":"a"}}"#, true),
            (r#"{"src\u005fcallback":{"address":"a"}}"#, true),
        ] {
            let data = InterchainAccountPacketData {
                r#type: EXECUTE,
                data: vec![1],
                memo: memo.into(),
            };
            let packet = Packet {
                source_port: "icacontroller-a".into(),
                source_channel: "channel-0".into(),
                data: encode_data(&data).unwrap(),
                ..Packet::default()
            };
            assert_eq!(check_callback(ctx, &packet).is_err(), stops);
            assert_eq!(crate::UNSUPPORTED.take().is_some(), stops);
        }
    });
}
