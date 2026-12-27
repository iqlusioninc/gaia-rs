//! The version 2 of IBC, whose packets go between clients without channels.
//! In Gaia only transfers use it.

pub(crate) mod queries;

use std::sync::LazyLock;

use celestia_proto::ibc::core::channel::v1::{Packet as PacketV1, ResponseResultType};
use celestia_proto::ibc::core::client::v1::Height;
use prost::{Message, Name};
use sdk::error::go_panic;
use sdk::event::event;
use sdk::{Context, Result, SdkError};
use sha2::{Digest, Sha256};
use x_ibc::errors::{client as client_v1_errors, commitment as commitment_errors};
use x_ibc::{height, host};

use crate::ibc::light_clients::LightClient;
use crate::ibc::{self, check_relayer};
use crate::router::Router;
use crate::wasm::Contracts;
use crate::{transfer, unsupported};

const STORE: &str = x_ibc::STORE_KEY;
const COMMITMENT: u8 = 1;
const RECEIPT: u8 = 2;
const ACKNOWLEDGEMENT: u8 = 3;
/// What every module acknowledges a packet with that it refuses.
pub(crate) static ERROR_ACKNOWLEDGEMENT: LazyLock<[u8; 32]> =
    LazyLock::new(|| Sha256::digest("UNIVERSAL_ERROR_ACKNOWLEDGEMENT").into());
/// `MaxTimeoutDelta`, in seconds.
const MAX_TIMEOUT: i64 = 24 * 60 * 60;
/// `MaximumPayloadsSize`.
const MAX_PAYLOAD: usize = 262_144;

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgSendPacket {
    #[prost(string, tag = "1")]
    pub(crate) source_client: String,
    /// In seconds.
    #[prost(uint64, tag = "2")]
    pub(crate) timeout_timestamp: u64,
    #[prost(message, repeated, tag = "3")]
    pub(crate) payloads: Vec<Payload>,
    #[prost(string, tag = "4")]
    pub(crate) signer: String,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgSendPacketResponse {
    #[prost(uint64, tag = "1")]
    pub(crate) sequence: u64,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgRecvPacket {
    #[prost(message, optional, tag = "1")]
    packet: Option<Packet>,
    #[prost(bytes = "vec", tag = "2")]
    proof_commitment: Vec<u8>,
    #[prost(message, optional, tag = "3")]
    proof_height: Option<Height>,
    #[prost(string, tag = "4")]
    signer: String,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgRecvPacketResponse {
    #[prost(enumeration = "ResponseResultType", tag = "1")]
    result: i32,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgAcknowledgement {
    #[prost(message, optional, tag = "1")]
    packet: Option<Packet>,
    #[prost(message, optional, tag = "2")]
    acknowledgement: Option<Acknowledgement>,
    #[prost(bytes = "vec", tag = "3")]
    proof_acked: Vec<u8>,
    #[prost(message, optional, tag = "4")]
    proof_height: Option<Height>,
    #[prost(string, tag = "5")]
    signer: String,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgAcknowledgementResponse {
    #[prost(enumeration = "ResponseResultType", tag = "1")]
    result: i32,
}

/// What a packet's payloads are answered with.
#[derive(Clone, PartialEq, Message)]
struct Acknowledgement {
    #[prost(bytes = "vec", repeated, tag = "1")]
    app_acknowledgements: Vec<Vec<u8>>,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgTimeout {
    #[prost(message, optional, tag = "1")]
    packet: Option<Packet>,
    #[prost(bytes = "vec", tag = "2")]
    proof_unreceived: Vec<u8>,
    #[prost(message, optional, tag = "3")]
    proof_height: Option<Height>,
    #[prost(string, tag = "5")]
    signer: String,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgTimeoutResponse {
    #[prost(enumeration = "ResponseResultType", tag = "1")]
    result: i32,
}

#[derive(Clone, PartialEq, Message)]
struct Packet {
    #[prost(uint64, tag = "1")]
    sequence: u64,
    #[prost(string, tag = "2")]
    source_client: String,
    #[prost(string, tag = "3")]
    destination_client: String,
    /// In seconds.
    #[prost(uint64, tag = "4")]
    timeout_timestamp: u64,
    #[prost(message, repeated, tag = "5")]
    payloads: Vec<Payload>,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct Payload {
    #[prost(string, tag = "1")]
    pub(crate) source_port: String,
    #[prost(string, tag = "2")]
    pub(crate) destination_port: String,
    #[prost(string, tag = "3")]
    pub(crate) version: String,
    #[prost(string, tag = "4")]
    pub(crate) encoding: String,
    #[prost(bytes = "vec", tag = "5")]
    pub(crate) value: Vec<u8>,
}

/// The client on the other chain that a client's packets go to.
#[derive(Clone, PartialEq, Message)]
pub(crate) struct CounterpartyInfo {
    #[prost(bytes = "vec", repeated, tag = "1")]
    pub(crate) merkle_prefix: Vec<Vec<u8>>,
    #[prost(string, tag = "2")]
    pub(crate) client_id: String,
}

impl CounterpartyInfo {
    pub(crate) fn key(client: &str) -> Vec<u8> {
        [
            host::client_store_prefix(client).as_bytes(),
            b"counterparty",
        ]
        .concat()
    }
}

macro_rules! names {
    ($($name:ident)*) => {
        $(impl Name for $name {
            const PACKAGE: &'static str = "ibc.core.channel.v2";
            const NAME: &'static str = stringify!($name);

            fn type_url() -> String {
                format!("/{}", Self::full_name())
            }
        })*
    };
}

names! {
    MsgSendPacket MsgSendPacketResponse
    MsgRecvPacket MsgRecvPacketResponse
    MsgAcknowledgement MsgAcknowledgementResponse
    MsgTimeout MsgTimeoutResponse
}

pub(crate) fn error(code: u32, log: &str) -> SdkError {
    let description = match code {
        2 => "invalid packet",
        3 => "invalid payload",
        4 => "sequence send not found",
        5 => "invalid acknowledgement",
        8 => "invalid packet timeout",
        9 => "timeout elapsed",
        10 => "timeout not reached",
        11 => "acknowledgement for packet already exists",
        _ => "channelv2",
    };
    SdkError::new("channelv2", code, format!("{log}: {description}"))
}

pub(crate) fn client_error(code: u32, log: &str) -> SdkError {
    let description = match code {
        34 => "invalid counterparty",
        _ => "counterparty not found",
    };
    SdkError::new("clientv2", code, format!("{log}: {description}"))
}

fn validate_signer(signer: &str) -> Result<()> {
    sdk::address::acc_from_bech32(signer)
        .map(drop)
        .map_err(|e| {
            x_ibc::errors::ibc::invalid_address(format!(
                "string could not be parsed as address: {}",
                e.log
            ))
        })
}

/// `MsgSendPacket.ValidateBasic`.
pub(crate) fn validate_send(msg: &MsgSendPacket) -> Result<()> {
    ibc::client_identifier(&msg.source_client)?;
    if msg.timeout_timestamp == 0 {
        return Err(error(8, "timeout must not be 0"));
    }
    let [payload] = msg.payloads.as_slice() else {
        let log = format!(
            "payloads must be of length 1, got {} instead",
            msg.payloads.len()
        );
        return Err(error(3, &log));
    };
    validate_payload(payload)?;
    validate_signer(&msg.signer)
}

/// `MsgRecvPacket.ValidateBasic`.
pub(crate) fn validate_receive(msg: &MsgRecvPacket) -> Result<()> {
    if msg.proof_commitment.is_empty() {
        return Err(commitment_errors::invalid_proof(
            "proof commitment can not be empty",
        ));
    }
    validate_signer(&msg.signer)?;
    validate_packet(&msg.packet.clone().unwrap_or_default())
}

/// `MsgAcknowledgement.ValidateBasic`.
pub(crate) fn validate_acknowledgement(msg: &MsgAcknowledgement) -> Result<()> {
    if msg.proof_acked.is_empty() {
        return Err(commitment_errors::invalid_proof(
            "cannot submit an empty acknowledgement proof",
        ));
    }
    single_acknowledgement(&msg.acknowledgement.clone().unwrap_or_default())?;
    validate_signer(&msg.signer)?;
    validate_packet(&msg.packet.clone().unwrap_or_default())
}

/// `Acknowledgement.Validate`: the answer to the only payload.
fn single_acknowledgement(ack: &Acknowledgement) -> Result<&[u8]> {
    match ack.app_acknowledgements.as_slice() {
        [ack] if ack.is_empty() => Err(error(5, "app acknowledgement cannot be empty")),
        [ack] => Ok(ack),
        _ => Err(error(5, "app acknowledgements must be of length one")),
    }
}

/// `MsgTimeout.ValidateBasic`.
pub(crate) fn validate_timeout(msg: &MsgTimeout) -> Result<()> {
    if msg.proof_unreceived.is_empty() {
        return Err(commitment_errors::invalid_proof(
            "proof unreceived can not be empty",
        ));
    }
    validate_signer(&msg.signer)?;
    validate_packet(&msg.packet.clone().unwrap_or_default())
}

/// `Packet.ValidateBasic`.
fn validate_packet(packet: &Packet) -> Result<()> {
    let [payload] = packet.payloads.as_slice() else {
        return Err(error(2, "payloads must contain exactly one payload"));
    };
    validate_payload(payload).map_err(|e| e.wrap("invalid Payload"))?;
    if payload.value.len() > MAX_PAYLOAD {
        let log = format!("packet data bytes cannot exceed {MAX_PAYLOAD} bytes");
        return Err(error(2, &log));
    }
    host::channel_identifier_validator(&packet.source_client)
        .map_err(|e| e.wrap("invalid source ID"))?;
    host::channel_identifier_validator(&packet.destination_client)
        .map_err(|e| e.wrap("invalid destination ID"))?;
    if packet.sequence == 0 {
        return Err(error(2, "packet sequence cannot be 0"));
    }
    if packet.timeout_timestamp == 0 {
        return Err(error(2, "packet timeout timestamp cannot be 0"));
    }
    Ok(())
}

fn validate_payload(payload: &Payload) -> Result<()> {
    host::port_identifier_validator(&payload.source_port)
        .map_err(|e| e.wrap("invalid source port ID"))?;
    host::port_identifier_validator(&payload.destination_port)
        .map_err(|e| e.wrap("invalid destination port ID"))?;
    for (what, is_empty) in [
        ("version", payload.version.trim().is_empty()),
        ("encoding", payload.encoding.trim().is_empty()),
        ("value", payload.value.is_empty()),
    ] {
        if is_empty {
            return Err(error(3, &format!("payload {what} cannot be empty")));
        }
    }
    Ok(())
}

/// The key of a packet's commitment on the chain that sent it, or of its
/// receipt or acknowledgement on the other one.
fn packet_key(client: &str, kind: u8, sequence: u64) -> Vec<u8> {
    [client.as_bytes(), &[kind], &sequence.to_be_bytes()].concat()
}

fn next_sequence_key(client: &str) -> Vec<u8> {
    format!("nextSequenceSend/{client}").into_bytes()
}

/// `CommitPacket`.
fn commit(packet: &Packet) -> [u8; 32] {
    let hash = |bytes: &[u8]| <[u8; 32]>::from(Sha256::digest(bytes));
    let payloads: Vec<u8> = packet
        .payloads
        .iter()
        .flat_map(|payload| {
            let fields = [
                gostr::to_go_bytes(&payload.source_port),
                gostr::to_go_bytes(&payload.destination_port),
                gostr::to_go_bytes(&payload.version),
                gostr::to_go_bytes(&payload.encoding),
                payload.value.as_slice().into(),
            ];
            hash(&fields.map(|field| hash(&field)).concat())
        })
        .collect();
    let packet = [
        hash(packet.destination_client.as_bytes()),
        hash(&packet.timeout_timestamp.to_be_bytes()),
        hash(&payloads),
    ];
    hash(&[&[2], packet.concat().as_slice()].concat())
}

/// `CommitAcknowledgement`.
fn commit_acknowledgement(ack: &Acknowledgement) -> [u8; 32] {
    let acks = ack.app_acknowledgements.iter();
    let hashes = acks.flat_map(|ack| <[u8; 32]>::from(Sha256::digest(ack)));
    let bytes: Vec<u8> = [2].into_iter().chain(hashes).collect();
    Sha256::digest(bytes).into()
}

/// The counterparty of a packet's client on this chain, if it is the packet's
/// client on the other one.
fn counterparty_of(
    ctx: &mut Context<'_>,
    own: &str,
    (role, other): (&str, &str),
) -> Result<CounterpartyInfo> {
    let counterparty = counterparty(ctx, own)?;
    if counterparty.client_id != other {
        let log = format!(
            "counterparty id ({}) does not match packet {role} id ({other})",
            counterparty.client_id
        );
        return Err(client_error(34, &log));
    }
    Ok(counterparty)
}

/// `BuildMerklePath`.
fn merkle_path(counterparty: CounterpartyInfo, key: Vec<u8>) -> Result<Vec<Vec<u8>>> {
    let mut path = counterparty.merkle_prefix;
    path.last_mut()
        .ok_or_else(|| go_panic("cannot build merkle path with empty prefix"))?
        .extend(key);
    Ok(path)
}

/// `Router.Route`: Gaia has a module for no other port.
fn check_port(port: &str) -> Result<()> {
    if port == transfer::PORT {
        return Ok(());
    }
    Err(go_panic(format!("no route for {port}")))
}

/// `GetClientCounterparty`.
fn counterparty(ctx: &mut Context<'_>, id: &str) -> Result<CounterpartyInfo> {
    let counterparty = ctx
        .get(STORE, &CounterpartyInfo::key(id))?
        .unwrap_or_default();
    if counterparty.is_empty() {
        let log = format!("counterparty not found for client: {id}");
        return Err(client_error(35, &log));
    }
    CounterpartyInfo::decode(counterparty.as_slice()).map_err(|e| go_panic(e.to_string()))
}

/// A client's time in seconds, which Go converts from nanoseconds in an
/// `int64`.
fn seconds(nanoseconds: u64) -> u64 {
    let nanoseconds = nanoseconds.cast_signed();
    nanoseconds.div_euclid(1_000_000_000).cast_unsigned()
}

/// The event about what happened to a packet, and its acknowledgement if that
/// was written.
fn report(ctx: &mut Context<'_>, name: &str, packet: &Packet, ack: Option<&Acknowledgement>) {
    let timeout = packet.timeout_timestamp.to_string();
    let mut attributes = vec![
        ("packet_source_client", packet.source_client.clone()),
        ("packet_dest_client", packet.destination_client.clone()),
        ("packet_sequence", packet.sequence.to_string()),
        ("packet_timeout_timestamp", timeout),
        ("encoded_packet_hex", hex::encode(packet.encode_to_vec())),
    ];
    if let Some(ack) = ack {
        let ack = hex::encode(ack.encode_to_vec());
        attributes.push(("encoded_acknowledgement_hex", ack));
    }
    ctx.events.emit_all([
        event(name, attributes),
        event("message", [("module", "ibc_channelv2")]),
    ]);
}

/// Checks a packet's timeout against the block's time, as Go's `time` does.
fn check_timeout(timeout: u64, now: i64) -> Result<()> {
    /// `unixToInternal`: the first second of the year 1 in Go's times.
    const YEAR_ONE: i64 = 62_135_596_800;
    let internal = |seconds: i64| seconds.wrapping_add(YEAR_ONE);
    // Neither depends on the nanoseconds, which the timeout does not have.
    if internal(timeout.cast_signed()) <= internal(now) {
        let log = format!(
            "timeout is less than or equal the current block timestamp, {timeout} <= {now}"
        );
        return Err(error(9, &log));
    }
    if internal(timeout.cast_signed()) > internal(now + MAX_TIMEOUT) {
        return Err(error(8, "timeout exceeds the maximum expected value"));
    }
    Ok(())
}

/// The message server's `SendPacket`.
pub(crate) fn send_packet(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgSendPacket,
) -> Result<MsgSendPacketResponse> {
    let signer = sdk::address::acc_from_bech32(&msg.signer)
        .map_err(|e| e.wrap("invalid address for msg Signer"))?;
    let id = &msg.source_client;
    let packet = send(ctx, contracts, msg)
        .map_err(|e| e.wrap(format!("send packet failed for source id: {id}")))?;
    for payload in &packet.payloads {
        check_port(&payload.source_port)?;
        transfer::v2::send_packet(ctx, &payload_packet(&packet, payload), payload, &signer)?;
    }
    Ok(MsgSendPacketResponse {
        sequence: packet.sequence,
    })
}

/// The keeper's `sendPacket`.
fn send(ctx: &mut Context<'_>, contracts: &Contracts, msg: &MsgSendPacket) -> Result<Packet> {
    let (id, timeout) = (msg.source_client.as_str(), msg.timeout_timestamp);
    let counterparty = counterparty(ctx, id)?;
    check_timeout(timeout, ctx.header.time.seconds)?;
    let key = next_sequence_key(id);
    let sequence = match ctx.get(STORE, &key)? {
        Some(bytes) if !bytes.is_empty() => u64::from_be_bytes(
            bytes
                .try_into()
                .map_err(|_| unsupported("a sequence number that is not 8 bytes long"))?,
        ),
        _ => return Err(error(4, &format!("source client: {id}"))),
    };
    let packet = Packet {
        sequence,
        source_client: id.to_owned(),
        destination_client: counterparty.client_id,
        timeout_timestamp: timeout,
        payloads: msg.payloads.clone(),
    };
    validate_packet(&packet).map_err(|e| {
        // Go adds where in its code these are, as they are not wrapped again.
        let line = if sequence == 0 { 60 } else { 49 };
        let log = format!(
            "constructed packet failed basic validation: {} \
             [cosmos/ibc-go/v10@v10.7.0/modules/core/04-channel/v2/types/packet.go:{line}]",
            e.log
        );
        error(2, &log)
    })?;

    let client = LightClient { contracts, id };
    let status = client.status(ctx)?;
    if status != crate::ibc::Status::ACTIVE {
        let log = format!("client ({id}) status is {}", status.as_str());
        return Err(client_v1_errors::client_not_active(log));
    }
    let latest = client.latest_height(ctx)?;
    if height::is_zero(&latest) {
        return Err(client_v1_errors::invalid_height(format!(
            "cannot send packet using client ({id}) with zero height"
        )));
    }
    let latest_time = seconds(client.timestamp_at_height(ctx, &latest)?);
    if latest_time >= timeout {
        let log = format!("latest timestamp: {latest_time}, timeout timestamp: {timeout}");
        return Err(error(9, &log));
    }

    let next = sequence.wrapping_add(1).to_be_bytes();
    ctx.set(STORE, key, next.to_vec())?;
    let key = packet_key(id, COMMITMENT, sequence);
    ctx.set(STORE, key, commit(&packet).to_vec())?;
    report(ctx, "send_packet", &packet, None);
    Ok(packet)
}

/// Bytes as `%v` prints them.
pub(crate) fn go_bytes(bytes: &[u8]) -> String {
    let bytes: Vec<String> = bytes.iter().map(u8::to_string).collect();
    format!("[{}]", bytes.join(" "))
}

/// Like the rate limit middleware's `v2ToV1Packet`.
fn payload_packet(packet: &Packet, payload: &Payload) -> PacketV1 {
    PacketV1 {
        sequence: packet.sequence,
        source_port: payload.source_port.clone(),
        source_channel: packet.source_client.clone(),
        destination_port: payload.destination_port.clone(),
        destination_channel: packet.destination_client.clone(),
        data: payload.value.clone(),
        ..PacketV1::default()
    }
}

/// `recvPacket`: whether the packet was not received before.
fn receive(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    packet: &Packet,
    msg: &MsgRecvPacket,
) -> Result<bool> {
    let id = packet.destination_client.as_str();
    let counterparty = counterparty_of(ctx, id, ("source", &packet.source_client))?;
    let now = ctx.header.time.seconds.cast_unsigned();
    if now >= packet.timeout_timestamp {
        let log = format!(
            "current timestamp: {now}, timeout timestamp: {}",
            packet.timeout_timestamp
        );
        return Err(error(9, &log));
    }
    let receipt = packet_key(id, RECEIPT, packet.sequence);
    if ctx.has(STORE, &receipt)? {
        return Ok(false);
    }

    let key = packet_key(&packet.source_client, COMMITMENT, packet.sequence);
    let path = merkle_path(counterparty, key)?;
    let height = msg.proof_height.unwrap_or_default();
    let (proof, commitment) = (&msg.proof_commitment, commit(packet));
    LightClient { contracts, id }
        .verify(ctx, (0, 0), (proof, &height), path, Some(&commitment))
        .map_err(|e| {
            e.wrap(format!(
                "failed packet commitment verification for client ({id})"
            ))
        })?;
    ctx.set(STORE, receipt, vec![2])?;
    report(ctx, "recv_packet", packet, None);
    Ok(true)
}

/// The message server's `RecvPacket`.
pub(crate) fn receive_packet(
    ctx: &mut Context<'_>,
    router: &Router<'_>,
    msg: &MsgRecvPacket,
) -> Result<MsgRecvPacketResponse> {
    let packet = msg.packet.clone().unwrap_or_default();
    check_relayer(ctx, &packet.destination_client, &msg.signer)?;
    let branch = ctx.branch();
    let is_new = receive(ctx, router.contracts, &packet, msg)
        .map_err(|e| e.wrap("receive packet verification failed"))?;
    if !is_new {
        ctx.discard(branch);
        return Ok(MsgRecvPacketResponse {
            result: ResponseResultType::Noop.into(),
        });
    }
    ctx.write(branch);

    let mut acks = vec![];
    for payload in &packet.payloads {
        check_port(&payload.destination_port)?;
        let branch = ctx.branch();
        let before = ctx.events.len();
        let received = payload_packet(&packet, payload);
        let ack = transfer::v2::receive_packet(ctx, *router, &received, payload)?;
        if let Some(ack) = ack {
            ctx.write(branch);
            acks.push(ack);
        } else {
            ibc::discard_received(ctx, branch, before);
            acks = vec![ERROR_ACKNOWLEDGEMENT.to_vec()];
            break;
        }
    }
    let ack = Acknowledgement {
        app_acknowledgements: acks,
    };
    write_acknowledgement(ctx, &packet, &ack)?;
    Ok(MsgRecvPacketResponse {
        result: ResponseResultType::Success.into(),
    })
}

/// `writeAcknowledgement`.
fn write_acknowledgement(
    ctx: &mut Context<'_>,
    packet: &Packet,
    ack: &Acknowledgement,
) -> Result<()> {
    let id = packet.destination_client.as_str();
    counterparty_of(ctx, id, ("source", &packet.source_client))?;
    let key = packet_key(id, ACKNOWLEDGEMENT, packet.sequence);
    if ctx.get(STORE, &key)?.is_some_and(|ack| !ack.is_empty()) {
        let log = format!(
            "acknowledgement for id {id}, sequence {} already exists",
            packet.sequence
        );
        return Err(error(11, &log));
    }
    let receipt = packet_key(id, RECEIPT, packet.sequence);
    if ctx.get(STORE, &receipt)?.is_none_or(|r| r.is_empty()) {
        return Err(error(2, "receipt not found for packet"));
    }
    ctx.set(STORE, key, commit_acknowledgement(ack).to_vec())?;
    report(ctx, "write_acknowledgement", packet, Some(ack));
    Ok(())
}

/// `acknowledgePacket`: whether the packet was still pending.
fn settle(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    packet: &Packet,
    msg: &MsgAcknowledgement,
) -> Result<bool> {
    let id = packet.source_client.as_str();
    let other = ("destination", packet.destination_client.as_str());
    let counterparty = counterparty_of(ctx, id, other)?;
    let key = packet_key(id, COMMITMENT, packet.sequence);
    let commitment = ctx.get(STORE, &key)?.unwrap_or_default();
    if commitment.is_empty() {
        return Ok(false);
    }
    let expected = commit(packet);
    if commitment != expected {
        let log = format!(
            "commitment bytes are not equal: got ({}), expected ({})",
            go_bytes(&expected),
            go_bytes(&commitment)
        );
        return Err(error(2, &log));
    }

    let ack = packet_key(&packet.destination_client, ACKNOWLEDGEMENT, packet.sequence);
    let path = merkle_path(counterparty, ack)?;
    let height = msg.proof_height.unwrap_or_default();
    let ack = commit_acknowledgement(&msg.acknowledgement.clone().unwrap_or_default());
    LightClient { contracts, id }
        .verify(ctx, (0, 0), (&msg.proof_acked, &height), path, Some(&ack))
        .map_err(|e| {
            e.wrap(format!(
                "failed packet acknowledgement verification for client ({id})"
            ))
        })?;
    ctx.delete(STORE, &key)?;
    report(ctx, "acknowledge_packet", packet, None);
    Ok(true)
}

/// The message server's `Acknowledgement`: the other chain's answer to a packet.
pub(crate) fn acknowledge(
    ctx: &mut Context<'_>,
    router: &Router<'_>,
    msg: &MsgAcknowledgement,
) -> Result<MsgAcknowledgementResponse> {
    let packet = msg.packet.clone().unwrap_or_default();
    check_relayer(ctx, &packet.source_client, &msg.signer)?;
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
    let ack = msg.acknowledgement.clone().unwrap_or_default();
    let ack = single_acknowledgement(&ack)?;
    let relayer = relayer(&msg.signer)?;
    for payload in &packet.payloads {
        check_port(&payload.source_port)?;
        let sent = payload_packet(&packet, payload);
        transfer::v2::acknowledge_packet(ctx, *router, &sent, payload, ack, &relayer)
            .map_err(|e| failed("OnAcknowledgementPacket", &sent, e))?;
    }
    Ok(MsgAcknowledgementResponse {
        result: ResponseResultType::Success.into(),
    })
}

/// A relayer's address as contracts see it.
fn relayer(signer: &str) -> Result<String> {
    x_auth::bech32(&sdk::address::acc_from_bech32(signer)?)
}

fn failed(what: &str, packet: &PacketV1, error: SdkError) -> SdkError {
    error.wrap(format!(
        "failed {what} for source port {}, source client {}, destination client {}",
        packet.source_port, packet.source_channel, packet.destination_channel
    ))
}

/// `timeoutPacket`: whether the packet was still pending.
fn expire(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    packet: &Packet,
    msg: &MsgTimeout,
) -> Result<bool> {
    let id = packet.source_client.as_str();
    let other = ("destination", packet.destination_client.as_str());
    let counterparty = counterparty_of(ctx, id, other)?;

    let client = LightClient { contracts, id };
    let proof_height = msg.proof_height.unwrap_or_default();
    let proof_time = seconds(client.timestamp_at_height(ctx, &proof_height)?);
    if proof_time < packet.timeout_timestamp {
        let log = format!(
            "proof timestamp: {proof_time}, timeout timestamp: {}",
            packet.timeout_timestamp
        );
        return Err(error(10, &log));
    }

    let key = packet_key(id, COMMITMENT, packet.sequence);
    let commitment = ctx.get(STORE, &key)?.unwrap_or_default();
    if commitment.is_empty() {
        return Ok(false);
    }
    let expected = commit(packet);
    if commitment != expected {
        let log = format!(
            "packet commitment bytes are not equal: got ({}), expected ({})",
            go_bytes(&commitment),
            go_bytes(&expected)
        );
        return Err(error(2, &log));
    }

    let receipt = packet_key(&packet.destination_client, RECEIPT, packet.sequence);
    let path = merkle_path(counterparty, receipt)?;
    client
        .verify(
            ctx,
            (0, 0),
            (&msg.proof_unreceived, &proof_height),
            path,
            None,
        )
        .map_err(|e| {
            e.wrap(format!(
                "failed packet receipt absence verification for client ({id})"
            ))
        })?;
    ctx.delete(STORE, &key)?;
    report(ctx, "timeout_packet", packet, None);
    Ok(true)
}

/// The message server's `Timeout`: a packet that can no longer be received.
pub(crate) fn time_out(
    ctx: &mut Context<'_>,
    router: &Router<'_>,
    msg: &MsgTimeout,
) -> Result<MsgTimeoutResponse> {
    let packet = msg.packet.clone().unwrap_or_default();
    check_relayer(ctx, &packet.source_client, &msg.signer)?;
    let branch = ctx.branch();
    let was_pending = expire(ctx, router.contracts, &packet, msg)
        .map_err(|e| e.wrap("timeout packet verification failed"))?;
    if !was_pending {
        ctx.discard(branch);
        return Ok(MsgTimeoutResponse {
            result: ResponseResultType::Noop.into(),
        });
    }
    ctx.write(branch);
    let relayer = relayer(&msg.signer)?;
    for payload in &packet.payloads {
        check_port(&payload.source_port)?;
        let sent = payload_packet(&packet, payload);
        transfer::v2::time_out_packet(ctx, *router, &sent, payload, &relayer)
            .map_err(|e| failed("OnTimeoutPacket", &sent, e))?;
    }
    Ok(MsgTimeoutResponse {
        result: ResponseResultType::Success.into(),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

    use celestia_proto::ibc::core::client::v1::Params;
    use serde_json::json;

    use super::*;
    use crate::wasm::light_client::tests::{ID, with_code};
    use crate::wasm::tests::code_with_queries;

    const SENDER: [u8; 20] = [1; 20];
    const OK: &str = r#"{"ok":{"messages":[],"attributes":[],"events":[],"data":null}}"#;

    /// The packet of ibc-go's `TestCommitPacket`.
    fn packet() -> Packet {
        let value = concat!(
            r#"{"denom":"uatom","amount":"1000000","sender":"sender","#,
            r#""receiver":"receiver","memo":"memo"}"#
        );
        Packet {
            sequence: 1,
            source_client: "07-tendermint-0".into(),
            destination_client: "07-tendermint-1".into(),
            timeout_timestamp: 100,
            payloads: vec![Payload {
                source_port: "transfer".into(),
                destination_port: "transfer".into(),
                version: "ics20-1".into(),
                encoding: "application/json".into(),
                value: value.into(),
            }],
        }
    }

    #[test]
    fn commits_to_packets_as_go_does() {
        assert_eq!(
            hex::encode(commit(&packet())),
            "a096722aa6534040a0efbdae05765132a7b223ad306d6512f3734821bd046505"
        );
    }

    /// How messages end that Gaia v29.2.1 ran in a test, with the proofs of a
    /// made-up chain: whole results, or an error and its gas.
    #[test]
    fn does_what_gaia_does_with_packets() {
        crate::go_cases::repeat(include_str!("../testdata/packets_v2.json"), 1_700_000_000);
    }

    fn message() -> MsgTimeout {
        let sender = x_auth::bech32(&SENDER).unwrap();
        let mut packet = packet();
        packet.source_client = ID.into();
        packet.destination_client = "cosmoshub-0".into();
        packet.payloads[0].value = json!({
            "denom": "uatom", "amount": "40", "sender": sender, "receiver": "0x1",
        })
        .to_string()
        .into_bytes();
        MsgTimeout {
            packet: Some(packet),
            proof_unreceived: vec![1],
            proof_height: Some(Height {
                revision_number: 1,
                revision_height: 8,
            }),
            signer: sender,
        }
    }

    /// A chain with a pending packet, whose light client gives a time in
    /// seconds and `proof` as its answer to the proof.
    fn with_packet(seconds: u64, proof: &str, check: impl FnOnce(&mut Context<'_>, &Contracts)) {
        let answer = json!({ "status": "Active", "timestamp": seconds * 1_000_000_000 + 1 });
        let answer = cosmwasm_std::Binary::new(answer.to_string().into_bytes());
        let answer = json!({ "ok": answer }).to_string();
        with_code(&code_with_queries(proof, &answer), |ctx, client, _| {
            let params = Params {
                allowed_clients: vec!["08-wasm".into()],
            };
            x_ibc::client::set_params(ctx, &params).unwrap();
            let counterparty = CounterpartyInfo {
                merkle_prefix: vec![b"ibc".to_vec(), vec![]],
                client_id: "cosmoshub-0".into(),
            };
            let key = [host::client_store_prefix(ID).as_bytes(), b"counterparty"].concat();
            ctx.set(STORE, key, counterparty.encode_to_vec()).unwrap();
            let commitment = commit(&message().packet.unwrap());
            ctx.set(STORE, packet_key(ID, COMMITMENT, 1), commitment.to_vec())
                .unwrap();
            let escrow = x_transfer::escrow_address("transfer", ID);
            let coin = sdk::coins::Coin::new("uatom", 40);
            x_bank::set_balance(ctx, &escrow, &coin).unwrap();
            x_transfer::relay::add_escrow(ctx, &coin).unwrap();
            check(ctx, client.contracts);
        });
    }

    fn balance(ctx: &mut Context<'_>) -> String {
        let coin = x_bank::get_balance(ctx, &SENDER, "uatom").unwrap();
        coin.amount.to_string()
    }

    #[test]
    fn refunds_a_packet_once() {
        with_packet(100, OK, |ctx, contracts| {
            let response = time_out(ctx, &Router::new(contracts, None, 0), &message()).unwrap();
            assert_eq!(response.result, i32::from(ResponseResultType::Success));
            assert_eq!(balance(ctx), "40");
            let events = ctx.events.take();
            let names: Vec<&str> = events.iter().map(|event| event.r#type.as_str()).collect();
            assert_eq!(names.first(), Some(&"timeout_packet"));
            assert!(names.contains(&"timeout"));

            let response = time_out(ctx, &Router::new(contracts, None, 0), &message()).unwrap();
            assert_eq!(response.result, i32::from(ResponseResultType::Noop));
            assert_eq!(balance(ctx), "40");
        });
    }

    /// Allows transfers and gives the sender 40uatom and the next packet's
    /// number.
    fn can_send(ctx: &mut Context<'_>) {
        let bank = celestia_proto::cosmos::bank::v1beta1::Params {
            default_send_enabled: true,
            ..Default::default()
        };
        x_bank::set_params(ctx, bank).unwrap();
        let enabled = celestia_proto::ibc::applications::transfer::v1::Params {
            send_enabled: true,
            receive_enabled: true,
        };
        x_transfer::set_params(ctx, &enabled).unwrap();
        let coin = sdk::coins::Coin::new("uatom", 40);
        x_bank::set_balance(ctx, &SENDER, &coin).unwrap();
        x_bank::set_supply(ctx, &coin).unwrap();
        let key = format!("nextSequenceSend/{ID}").into_bytes();
        ctx.set(STORE, key, 7_u64.to_be_bytes().to_vec()).unwrap();
        ctx.header.time.seconds = 100;
    }

    fn tokens(channel: &str, timeout: u64) -> transfer::send::MsgTransfer {
        transfer::send::MsgTransfer {
            source_port: "transfer".into(),
            source_channel: channel.into(),
            token: Some(celestia_proto::cosmos::base::v1beta1::Coin {
                denom: "uatom".into(),
                amount: "40".into(),
            }),
            sender: x_auth::bech32(&SENDER).unwrap(),
            receiver: "0x1".into(),
            timeout_timestamp: timeout,
            ..Default::default()
        }
    }

    #[test]
    fn sends_tokens_that_can_time_out() {
        with_packet(100, OK, |ctx, contracts| {
            can_send(ctx);
            let router = crate::router::Router::new(contracts, None, 0);
            let sent = transfer::send::transfer(ctx, router, &tokens(ID, 200)).unwrap();
            assert_eq!(sent.sequence, 7);
            assert_eq!(balance(ctx), "0");
            let events = ctx.events.take();
            let names: Vec<&str> = events.iter().map(|event| event.r#type.as_str()).collect();
            assert_eq!(names.first(), Some(&"send_packet"));
            assert!(names.contains(&"ibc_transfer"));

            let mut packet = message().packet.unwrap();
            packet.sequence = 7;
            packet.timeout_timestamp = 200;
            let stored = ctx.get(STORE, &packet_key(ID, COMMITMENT, 7)).unwrap();
            // The data's fields are in Go's order.
            let sender = x_auth::bech32(&SENDER).unwrap();
            packet.payloads[0].value = format!(
                r#"{{"denom":"uatom","amount":"40","sender":"{sender}","receiver":"0x1"}}"#
            )
            .into_bytes();
            assert_eq!(stored.unwrap(), commit(&packet));
            let next = ctx.get(STORE, format!("nextSequenceSend/{ID}").as_bytes());
            assert_eq!(next.unwrap().unwrap(), 8_u64.to_be_bytes());
        });
    }

    fn result(kind: ResponseResultType) -> i32 {
        kind.into()
    }

    #[test]
    fn receives_tokens_that_a_contract_proves() {
        let mut packet = message().packet.unwrap();
        (packet.source_client, packet.destination_client) =
            (packet.destination_client, packet.source_client);
        let receiver = x_auth::bech32(&SENDER).unwrap();
        let data = json!({
            "denom": "transfer/cosmoshub-0/uatom", "amount": "40", "sender": "0x1",
            "receiver": receiver,
        });
        packet.payloads[0].value = data.to_string().into_bytes();
        packet.timeout_timestamp = 101;
        let message = MsgRecvPacket {
            packet: Some(packet),
            proof_commitment: vec![1],
            proof_height: message().proof_height,
            signer: receiver,
        };
        with_packet(100, OK, |ctx, contracts| {
            can_send(ctx);
            let router = &Router::new(contracts, None, 0);
            let response = receive_packet(ctx, router, &message).unwrap();
            assert_eq!(response.result, result(ResponseResultType::Success));
            assert_eq!(balance(ctx), "80");
            let response = receive_packet(ctx, router, &message).unwrap();
            assert_eq!(response.result, result(ResponseResultType::Noop));
            assert_eq!(balance(ctx), "80");
        });
        with_packet(100, r#"{"error":"no proof"}"#, |ctx, contracts| {
            can_send(ctx);
            let router = &Router::new(contracts, None, 0);
            let error = receive_packet(ctx, router, &message).unwrap_err();
            assert_eq!((error.codespace, error.code), ("08-wasm", 14));
            assert_eq!(balance(ctx), "40");
        });
    }

    #[test]
    fn a_contract_proves_acknowledgements() {
        for (ack, expected) in [
            (br#"{"result":"AQ=="}"#.to_vec(), "0"),
            (ERROR_ACKNOWLEDGEMENT.to_vec(), "40"),
        ] {
            let message = MsgAcknowledgement {
                packet: message().packet,
                acknowledgement: Some(Acknowledgement {
                    app_acknowledgements: vec![ack],
                }),
                proof_acked: vec![1],
                proof_height: message().proof_height,
                signer: message().signer,
            };
            with_packet(100, OK, |ctx, contracts| {
                let router = &Router::new(contracts, None, 0);
                let response = acknowledge(ctx, router, &message).unwrap();
                assert_eq!(response.result, result(ResponseResultType::Success));
                assert_eq!(balance(ctx), expected);
                let response = acknowledge(ctx, router, &message).unwrap();
                assert_eq!(response.result, result(ResponseResultType::Noop));
            });
        }
    }

    #[test]
    fn refuses_to_send() {
        with_packet(150, OK, |ctx, contracts| {
            can_send(ctx);
            let router = crate::router::Router::new(contracts, None, 0);
            for (channel, timeout, expected) in [
                ("channel-9", 200, ("clientv2", 35)),
                (ID, 0, ("channelv2", 8)),
                (ID, 100, ("channelv2", 9)),
                // The client's time.
                (ID, 150, ("channelv2", 9)),
                (ID, 100 + 86_401, ("channelv2", 8)),
                // Nanoseconds, as before IBC v2.
                (ID, 1_797_957_142_000_000_000, ("channelv2", 8)),
                (ID, u64::MAX, ("channelv2", 9)),
                (ID, i64::MAX.cast_unsigned(), ("channelv2", 9)),
            ] {
                let error = transfer::send::transfer(ctx, router, &tokens(channel, timeout));
                let error = error.unwrap_err();
                assert_eq!((error.codespace, error.code), expected, "{timeout}");
            }
            let mut other = tokens(ID, 200);
            other.token.as_mut().unwrap().denom = "factory/a/b".into();
            let error = transfer::send::transfer(ctx, router, &other).unwrap_err();
            assert_eq!((error.codespace, error.code), ("transfer", 3));
        });
    }

    #[test]
    fn refuses_wrong_timeouts() {
        let code = |ctx: &mut Context<'_>, contracts: &Contracts, message: &MsgTimeout| {
            let error = time_out(ctx, &Router::new(contracts, None, 0), message).unwrap_err();
            assert_eq!(balance(ctx), "0");
            (error.codespace, error.code)
        };
        with_packet(99, OK, |ctx, contracts| {
            let error = code(ctx, contracts, &message());
            assert_eq!(error, ("channelv2", 10));
        });
        with_packet(100, r#"{"error":"no proof"}"#, |ctx, contracts| {
            let error = code(ctx, contracts, &message());
            assert_eq!(error, ("08-wasm", 14));
        });
        with_packet(100, OK, |ctx, contracts| {
            let mut late = message();
            late.proof_height.as_mut().unwrap().revision_height = 10;
            assert_eq!(code(ctx, contracts, &late), ("ibc", 9));
            let mut other = message();
            other.packet.as_mut().unwrap().timeout_timestamp = 98;
            assert_eq!(code(ctx, contracts, &other), ("channelv2", 2));
            other.packet.as_mut().unwrap().destination_client = "other-0".into();
            assert_eq!(code(ctx, contracts, &other), ("clientv2", 34));
        });
    }

    #[test]
    fn validates_messages() {
        crate::configure_shared_crates().unwrap();
        validate_timeout(&message()).unwrap();
        let signers = x_ante::txview::msg_signers(&celestia_proto::Any::pack(&message()));
        assert_eq!(signers.unwrap(), [SENDER]);
        let changes: [fn(&mut Packet); 5] = [
            |p| p.payloads.clear(),
            |p| p.sequence = 0,
            |p| p.timeout_timestamp = 0,
            |p| p.payloads[0].version = " ".into(),
            |p| p.payloads[0].value.clear(),
        ];
        for (change, code) in changes.into_iter().zip([2, 2, 2, 3, 3]) {
            let mut message = message();
            change(message.packet.as_mut().unwrap());
            let error = validate_timeout(&message).unwrap_err();
            assert_eq!((error.codespace, error.code), ("channelv2", code));
        }
    }
}
