//! The version 2 of IBC, whose packets go between clients without channels.
//! Only packets of light clients in `CosmWasm` that time out are implemented.

use celestia_proto::ibc::core::channel::v1::{Packet as PacketV1, ResponseResultType};
use celestia_proto::ibc::core::client::v1::Height;
use prost::{Message, Name};
use sdk::error::go_panic;
use sdk::event::event;
use sdk::{Context, Result, SdkError};
use sha2::{Digest, Sha256};
use x_ibc::errors::commitment as commitment_errors;
use x_ibc::host;

use crate::ibc::check_relayer;
use crate::wasm::Contracts;
use crate::wasm::light_client::WasmClient;
use crate::{transfer, unsupported};

const STORE: &str = x_ibc::STORE_KEY;
const COMMITMENT: u8 = 1;
const RECEIPT: u8 = 2;
/// `MaximumPayloadsSize`.
const MAX_PAYLOAD: usize = 262_144;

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
struct Payload {
    #[prost(string, tag = "1")]
    source_port: String,
    #[prost(string, tag = "2")]
    destination_port: String,
    #[prost(string, tag = "3")]
    version: String,
    #[prost(string, tag = "4")]
    encoding: String,
    #[prost(bytes = "vec", tag = "5")]
    value: Vec<u8>,
}

/// The client on the other chain that a client's packets go to.
#[derive(Clone, PartialEq, Message)]
struct CounterpartyInfo {
    #[prost(bytes = "vec", repeated, tag = "1")]
    merkle_prefix: Vec<Vec<u8>>,
    #[prost(string, tag = "2")]
    client_id: String,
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

names!(MsgTimeout MsgTimeoutResponse);

fn error(code: u32, log: &str) -> SdkError {
    let description = match code {
        2 => "invalid packet",
        3 => "invalid payload",
        10 => "timeout not reached",
        _ => "channelv2",
    };
    SdkError::new("channelv2", code, format!("{log}: {description}"))
}

fn client_error(code: u32, log: &str) -> SdkError {
    let description = match code {
        34 => "invalid counterparty",
        _ => "counterparty not found",
    };
    SdkError::new("clientv2", code, format!("{log}: {description}"))
}

/// `MsgTimeout.ValidateBasic`.
pub(crate) fn validate_timeout(msg: &MsgTimeout) -> Result<()> {
    if msg.proof_unreceived.is_empty() {
        return Err(commitment_errors::invalid_proof(
            "proof unreceived can not be empty",
        ));
    }
    sdk::address::acc_from_bech32(&msg.signer).map_err(|e| {
        x_ibc::errors::ibc::invalid_address(format!(
            "string could not be parsed as address: {}",
            e.log
        ))
    })?;
    let packet = msg.packet.clone().unwrap_or_default();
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
/// receipt on the other one.
fn packet_key(client: &str, kind: u8, sequence: u64) -> Vec<u8> {
    [client.as_bytes(), &[kind], &sequence.to_be_bytes()].concat()
}

/// `CommitPacket`.
fn commit(packet: &Packet) -> [u8; 32] {
    let hash = |bytes: &[u8]| <[u8; 32]>::from(Sha256::digest(bytes));
    let payloads: Vec<u8> = packet
        .payloads
        .iter()
        .flat_map(|payload| {
            let fields = [
                payload.source_port.as_bytes(),
                payload.destination_port.as_bytes(),
                payload.version.as_bytes(),
                payload.encoding.as_bytes(),
                &payload.value,
            ];
            hash(&fields.map(hash).concat())
        })
        .collect();
    let packet = [
        hash(packet.destination_client.as_bytes()),
        hash(&packet.timeout_timestamp.to_be_bytes()),
        hash(&payloads),
    ];
    hash(&[&[2], packet.concat().as_slice()].concat())
}

/// `timeoutPacket`: whether the packet was still pending.
fn expire(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    packet: &Packet,
    msg: &MsgTimeout,
) -> Result<bool> {
    let id = packet.source_client.as_str();
    let key = [host::client_store_prefix(id).as_bytes(), b"counterparty"].concat();
    let counterparty = ctx.get(STORE, &key)?.unwrap_or_default();
    if counterparty.is_empty() {
        let log = format!("counterparty not found for client: {id}");
        return Err(client_error(35, &log));
    }
    let counterparty =
        CounterpartyInfo::decode(counterparty.as_slice()).map_err(|e| go_panic(e.to_string()))?;
    if counterparty.client_id != packet.destination_client {
        let log = format!(
            "counterparty id ({}) does not match packet destination id ({})",
            counterparty.client_id, packet.destination_client
        );
        return Err(client_error(34, &log));
    }

    let client = WasmClient { contracts, id };
    let proof_height = msg.proof_height.unwrap_or_default();
    // Clients use nanoseconds, in an `int64` when Go converts them.
    let proof_time = client.timestamp_at_height(ctx, &proof_height)?;
    let proof_time = proof_time.cast_signed().div_euclid(1_000_000_000);
    let proof_time = proof_time.cast_unsigned();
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
    if commitment != commit(packet) {
        return Err(error(2, "packet commitment bytes are not equal"));
    }

    let receipt = packet_key(&packet.destination_client, RECEIPT, packet.sequence);
    let mut path = counterparty.merkle_prefix;
    path.last_mut()
        .ok_or_else(|| go_panic("cannot build merkle path with empty prefix"))?
        .extend(receipt);
    client
        .verify_non_membership(ctx, &proof_height, &msg.proof_unreceived, path)
        .map_err(|e| {
            e.wrap(format!(
                "failed packet receipt absence verification for client ({id})"
            ))
        })?;
    ctx.delete(STORE, &key)?;

    let attributes = [
        ("packet_source_client", id.to_owned()),
        ("packet_dest_client", packet.destination_client.clone()),
        ("packet_sequence", packet.sequence.to_string()),
        (
            "packet_timeout_timestamp",
            packet.timeout_timestamp.to_string(),
        ),
        ("encoded_packet_hex", hex::encode(packet.encode_to_vec())),
    ];
    ctx.events.emit_all([
        event("timeout_packet", attributes),
        event("message", [("module", "ibc_channelv2")]),
    ]);
    Ok(true)
}

/// The message server's `Timeout`: a packet that can no longer be received.
pub(crate) fn time_out(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgTimeout,
) -> Result<MsgTimeoutResponse> {
    let packet = msg.packet.clone().unwrap_or_default();
    check_relayer(ctx, &packet.source_client, &msg.signer)?;
    let branch = ctx.branch();
    let was_pending = expire(ctx, contracts, &packet, msg)
        .map_err(|e| e.wrap("timeout packet verification failed"))?;
    if !was_pending {
        ctx.discard(branch);
        return Ok(MsgTimeoutResponse {
            result: ResponseResultType::Noop.into(),
        });
    }
    ctx.write(branch);
    for payload in &packet.payloads {
        let is_known = payload.source_port == transfer::PORT
            && payload.version == transfer::VERSION
            && payload.encoding == "application/json";
        if !is_known {
            return Err(unsupported(&format!(
                "an IBC v2 packet from the port {} with the version {} as {}",
                payload.source_port, payload.version, payload.encoding
            )));
        }
        let packet = PacketV1 {
            sequence: packet.sequence,
            source_port: payload.source_port.clone(),
            source_channel: packet.source_client.clone(),
            destination_port: payload.destination_port.clone(),
            destination_channel: packet.destination_client.clone(),
            data: payload.value.clone(),
            ..PacketV1::default()
        };
        transfer::send::time_out_packet_v2(ctx, &packet).map_err(|e| {
            e.wrap(format!(
                "failed OnTimeoutPacket for source port {}, source client {}, destination client {}",
                packet.source_port, packet.source_channel, packet.destination_channel
            ))
        })?;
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
            let response = time_out(ctx, contracts, &message()).unwrap();
            assert_eq!(response.result, i32::from(ResponseResultType::Success));
            assert_eq!(balance(ctx), "40");
            let events = ctx.events.take();
            let names: Vec<&str> = events.iter().map(|event| event.r#type.as_str()).collect();
            assert_eq!(names.first(), Some(&"timeout_packet"));
            assert!(names.contains(&"timeout"));

            let response = time_out(ctx, contracts, &message()).unwrap();
            assert_eq!(response.result, i32::from(ResponseResultType::Noop));
            assert_eq!(balance(ctx), "40");
        });
    }

    #[test]
    fn refuses_wrong_timeouts() {
        let code = |ctx: &mut Context<'_>, contracts: &Contracts, message: &MsgTimeout| {
            let error = time_out(ctx, contracts, message).unwrap_err();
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
