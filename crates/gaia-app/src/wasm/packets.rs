//! wasmd's `IBCHandler`: the IBC packets of contracts, each of which has a
//! port of its own.

use celestia_proto::ibc::core::channel::v1::Packet;
use cosmwasm_std::{
    ContractResult, IbcBasicResponse, IbcMsg, IbcReceiveResponse, IbcTimeout, Response,
};
use sdk::error::go_panic;
use sdk::event::event;
use x_ibc::router::Acknowledgement;

use super::messages::Answer;
use super::*;
use crate::ibc;

const PORT_PREFIX: &str = "wasm.";
/// `AsyncAckKeyPrefix`: the packets that contracts will acknowledge later.
const PENDING_KEY: u8 = 0x11;

/// Whether the port is one of a contract.
pub(crate) fn has_port(port: &str) -> bool {
    port.starts_with(PORT_PREFIX)
}

/// `ContractFromPortID`.
pub(super) fn contract_of(port: &str) -> Result<Vec<u8>> {
    let address = port
        .strip_prefix(PORT_PREFIX)
        .ok_or_else(|| wasm_error(14, "without prefix"))?;
    Ok(x_transfer::relay::acc_address(address)?)
}

/// `IBCEndpoint`, in Go's order like the types below.
#[derive(Serialize)]
pub(super) struct Endpoint<'a> {
    pub(super) port_id: &'a str,
    pub(super) channel_id: &'a str,
}

#[derive(Serialize)]
struct TimeoutBlock {
    revision: u64,
    height: u64,
}

#[derive(Serialize)]
struct Timeout {
    block: Option<TimeoutBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timestamp: Option<String>,
}

#[derive(Serialize)]
struct JsonPacket<'a> {
    data: Binary,
    src: Endpoint<'a>,
    dest: Endpoint<'a>,
    sequence: u64,
    timeout: Timeout,
}

impl<'a> From<&'a Packet> for JsonPacket<'a> {
    fn from(packet: &'a Packet) -> Self {
        let height = packet.timeout_height.unwrap_or_default();
        let has_height = height.revision_number != 0 || height.revision_height != 0;
        let timestamp = packet.timeout_timestamp;
        Self {
            data: packet.data.clone().into(),
            src: Endpoint {
                port_id: &packet.source_port,
                channel_id: &packet.source_channel,
            },
            dest: Endpoint {
                port_id: &packet.destination_port,
                channel_id: &packet.destination_channel,
            },
            sequence: packet.sequence,
            timeout: Timeout {
                block: has_height.then_some(TimeoutBlock {
                    revision: height.revision_number,
                    height: height.revision_height,
                }),
                timestamp: (timestamp != 0).then(|| timestamp.to_string()),
            },
        }
    }
}

/// `IBCPacketReceiveMsg` and `IBCPacketTimeoutMsg`.
#[derive(Serialize)]
struct PacketMsg<'a> {
    packet: JsonPacket<'a>,
    relayer: &'a str,
}

#[derive(Serialize)]
struct JsonAcknowledgement {
    data: Binary,
}

#[derive(Serialize)]
struct AcknowledgeMsg<'a> {
    acknowledgement: JsonAcknowledgement,
    original_packet: JsonPacket<'a>,
    relayer: &'a str,
}

/// `IBCSourceCallbackMsg`.
#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum SourceCallback<'a> {
    Acknowledgement(AcknowledgeMsg<'a>),
    Timeout(PacketMsg<'a>),
}

/// `IBCDestinationCallbackMsg`.
#[derive(Serialize)]
struct DestinationCallback<'a> {
    ack: JsonAcknowledgement,
    packet: JsonPacket<'a>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgIBCSendResponse {
    #[prost(uint64, tag = "1")]
    sequence: u64,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgIBCWriteAcknowledgementResponse {}

name!(MsgIBCSendResponse, MsgIBCWriteAcknowledgementResponse);

/// The port and `GetAsyncPacketKey`.
fn pending_key(port: &str, channel: &str, sequence: u64) -> Vec<u8> {
    [
        &[PENDING_KEY],
        port.as_bytes(),
        &u32::try_from(channel.len())
            .unwrap_or(u32::MAX)
            .to_be_bytes(),
        channel.as_bytes(),
        &sequence.to_be_bytes(),
    ]
    .concat()
}

fn basic(answer: IbcBasicResponse<Value>) -> Response<Value> {
    let mut response = Response::new();
    response.messages = answer.messages;
    response.attributes = answer.attributes;
    response.events = answer.events;
    response
}

impl Router<'_> {
    /// `OnRecvPacket` of the handler. `None` if the acknowledgement comes later.
    pub(crate) fn receive_packet(
        self,
        ctx: &mut Context<'_>,
        packet: &Packet,
        relayer: &str,
    ) -> sdk::Result<Option<Acknowledgement>> {
        let contract = contract_of(&packet.destination_port).map_err(|e| e.error)?;
        let before = ctx.events.take();
        let result = self.receive(ctx, &contract, packet, relayer);
        let events = ctx.events.take();
        ctx.events.emit_all(before);

        let mut attributes = vec![
            ("module", "wasm".to_owned()),
            ("_contract_address", x_auth::bech32(&contract)?),
        ];
        let ack = match result {
            Err(failure) if is_unwinding(ctx, &failure) => return Err(failure.error),
            Err(Failure { error, .. }) => {
                attributes.push(("success", "false".to_owned()));
                attributes.push(("error", error.log.clone()));
                Some(Acknowledgement::error_string(&format!(
                    "ABCI error: {}/{}: error handling packet: see events for details",
                    error.codespace, error.code
                )))
            }
            Ok(ack) => {
                let success = ack.as_ref().is_none_or(|ack| ack.success);
                if success {
                    ctx.events.emit_all(events);
                }
                attributes.push(("success", success.to_string()));
                ack
            }
        };
        ctx.events.emit(event("ibc_packet_received", attributes));
        Ok(ack)
    }

    /// `OnRecvPacket` of the keeper.
    fn receive(
        self,
        ctx: &mut Context<'_>,
        contract: &[u8],
        packet: &Packet,
        relayer: &str,
    ) -> Result<Option<Acknowledgement>> {
        let (info, code) = instance(ctx, contract)?;
        let cost = setup_cost(ctx, info.code_id)?;
        charge(ctx, cost, "Loading CosmWasm module: ibc-recv-packet")?;
        let env = self.env(ctx, contract)?;
        let msg = go_json(&PacketMsg {
            packet: packet.into(),
            relayer,
        })?;
        let result = self.run(ctx, contract, &code, |vm| {
            cosmwasm_vm::call_ibc_packet_receive_raw(vm, &env, &msg)
        })?;
        // The transaction fails, so that the packet can be received later.
        let result = result.map_err(go_panic)?;
        let answer = match read_result::<IbcReceiveResponse<Value>>(&result)? {
            ContractResult::Ok(answer) => answer,
            ContractResult::Err(error) => return Ok(Some(Acknowledgement::error_string(&error))),
        };
        let mut response = Response::new();
        response.messages = answer.messages;
        response.attributes = answer.attributes;
        response.events = answer.events;
        response.data = answer.acknowledgement;
        check_payloads(&response).map_err(go_panic)?;
        let data = self.handle_response(ctx, contract, &info.ibc_port_id, response)?;
        let Some(data) = data else {
            let (port, channel) = (&packet.destination_port, &packet.destination_channel);
            // Go always writes the height.
            let packet = Packet {
                timeout_height: Some(packet.timeout_height.unwrap_or_default()),
                ..packet.clone()
            };
            let key = pending_key(port, channel, packet.sequence);
            ctx.set(STORE, key, packet.encode_to_vec())?;
            return Ok(None);
        };
        Ok(Some(Acknowledgement {
            success: true,
            bytes: data.to_vec(),
        }))
    }

    /// `OnAcknowledgementPacket`.
    pub(crate) fn acknowledge_packet(
        self,
        ctx: &mut Context<'_>,
        packet: &Packet,
        acknowledgement: &[u8],
        relayer: &str,
    ) -> sdk::Result<()> {
        let msg = AcknowledgeMsg {
            acknowledgement: JsonAcknowledgement {
                data: acknowledgement.into(),
            },
            original_packet: packet.into(),
            relayer,
        };
        let reason = "Loading CosmWasm module: ibc-ack-packet";
        contract_of(&packet.source_port)
            .and_then(|contract| {
                self.tell(ctx, &contract, &msg, reason, |vm, env, msg| {
                    cosmwasm_vm::call_ibc_packet_ack_raw(vm, env, msg)
                })
            })
            .map_err(|e| e.error.wrap("on ack"))
    }

    /// `OnTimeoutPacket`.
    pub(crate) fn time_out_packet(
        self,
        ctx: &mut Context<'_>,
        packet: &Packet,
        relayer: &str,
    ) -> sdk::Result<()> {
        let msg = PacketMsg {
            packet: packet.into(),
            relayer,
        };
        let reason = "Loading CosmWasm module: ibc-timeout-packet";
        contract_of(&packet.source_port)
            .and_then(|contract| {
                self.tell(ctx, &contract, &msg, reason, |vm, env, msg| {
                    cosmwasm_vm::call_ibc_packet_timeout_raw(vm, env, msg)
                })
            })
            .map_err(|e| e.error.wrap("on timeout"))
    }

    /// `IBCOnAcknowledgementPacketCallback`, or `IBCOnTimeoutPacketCallback`
    /// without an acknowledgement: about a transfer that the contract sent.
    pub(crate) fn source_callback(
        self,
        ctx: &mut Context<'_>,
        contract: &[u8],
        packet: &Packet,
        acknowledgement: Option<&[u8]>,
        relayer: &str,
    ) -> sdk::Result<()> {
        let (msg, context) = match acknowledgement {
            Some(acknowledgement) => {
                let msg = AcknowledgeMsg {
                    acknowledgement: JsonAcknowledgement {
                        data: acknowledgement.into(),
                    },
                    original_packet: packet.into(),
                    relayer,
                };
                let context = "on source chain callback ack";
                (SourceCallback::Acknowledgement(msg), context)
            }
            None => {
                let packet = packet.into();
                let msg = PacketMsg { packet, relayer };
                let context = "on source chain callback timeout";
                (SourceCallback::Timeout(msg), context)
            }
        };
        let reason = "Loading CosmWasm module: ibc-source-chain-callback";
        self.tell(ctx, contract, &msg, reason, |vm, env, msg| {
            cosmwasm_vm::call_ibc_source_callback_raw(vm, env, msg)
        })
        .map_err(|e| e.error.wrap(context))
    }

    /// `IBCReceivePacketCallback`: about a transfer that was received.
    pub(crate) fn destination_callback(
        self,
        ctx: &mut Context<'_>,
        contract: &[u8],
        packet: &Packet,
        acknowledgement: &[u8],
    ) -> sdk::Result<()> {
        let msg = DestinationCallback {
            ack: JsonAcknowledgement {
                data: acknowledgement.into(),
            },
            packet: packet.into(),
        };
        let reason = "Loading CosmWasm module: ibc-destination-chain-callback";
        self.tell(ctx, contract, &msg, reason, |vm, env, msg| {
            cosmwasm_vm::call_ibc_destination_callback_raw(vm, env, msg)
        })
        .map_err(|e| e.error.wrap("on destination chain callback"))
    }

    /// Tells a contract what became of a packet or a channel.
    pub(super) fn tell(
        self,
        ctx: &mut Context<'_>,
        contract: &[u8],
        msg: &(impl Serialize + Sync),
        reason: &'static str,
        entry: impl FnOnce(&mut ContractInstance, &[u8], &[u8]) -> cosmwasm_vm::VmResult<Vec<u8>> + Send,
    ) -> Result<()> {
        let (info, code) = instance(ctx, contract)?;
        let cost = setup_cost(ctx, info.code_id)?;
        charge(ctx, cost, reason)?;
        let env = self.env(ctx, contract)?;
        let msg = go_json(msg)?;
        let result = self
            .run(ctx, contract, &code, |vm| entry(vm, &env, &msg))?
            .map_err(|e| wasm_error(5, &e))?;
        let response = match read_result::<IbcBasicResponse<Value>>(&result)? {
            ContractResult::Ok(answer) => basic(answer),
            ContractResult::Err(error) => {
                return Err(Failure::deterministic(wasm_error(5, &error)));
            }
        };
        check_payloads(&response).map_err(|e| wasm_error(5, e))?;
        self.handle_response(ctx, contract, &info.ibc_port_id, response)?;
        Ok(())
    }
}

/// `IBCRawPacketHandler.DispatchMsg`, for the contract with the port `port`.
pub(super) fn dispatch(ctx: &mut Context<'_>, port: &str, message: IbcMsg) -> Result<Answer> {
    let check = |channel: &str| {
        if port.is_empty() {
            return Err(wasm_error(17, "ibc not supported"));
        }
        if channel.is_empty() {
            return Err(wasm_error(12, "ibc channel"));
        }
        Ok(())
    };
    match message {
        IbcMsg::SendPacket {
            channel_id,
            data,
            timeout,
        } => {
            check(&channel_id)?;
            let packet = Packet {
                source_port: port.to_owned(),
                source_channel: channel_id,
                data: data.to_vec(),
                timeout_height: Some(height(&timeout)),
                timeout_timestamp: timeout.timestamp().map_or(0, |time| time.nanos()),
                ..Packet::default()
            };
            let packet = ibc::send_packet(ctx, packet).map_err(|e| e.wrap("channel"))?;
            Ok(Answer::new(Any::pack(&MsgIBCSendResponse {
                sequence: packet.sequence,
            })))
        }
        IbcMsg::WriteAcknowledgement {
            channel_id,
            packet_sequence,
            ack,
        } => {
            check(&channel_id)?;
            let key = pending_key(port, &channel_id, packet_sequence);
            let packet = ctx.get(STORE, &key)?.unwrap_or_default();
            if packet.is_empty() {
                return Err(wasm_error(14, "packet").into());
            }
            let packet = decode_stored::<Packet>(&packet)?;
            ibc::write_acknowledgement(ctx, &packet, &ack.data)
                .map_err(|e| e.wrap("acknowledgement"))?;
            ctx.delete(STORE, &key)?;
            Ok(Answer::new(Any::pack(
                &MsgIBCWriteAcknowledgementResponse {},
            )))
        }
        #[expect(deprecated, reason = "older contracts can send them")]
        IbcMsg::PayPacketFee { .. } | IbcMsg::PayPacketFeeAsync { .. } => {
            Err(wasm_error(20, "no handler found").into())
        }
        message => {
            let message = serde_json::to_value(message).unwrap_or_default();
            let kind = messages::kind(&message);
            Err(unsupported(&format!("a contract's IBC message of the kind {kind}")).into())
        }
    }
}

pub(super) fn height(timeout: &IbcTimeout) -> celestia_proto::ibc::core::client::v1::Height {
    timeout
        .block()
        .map(|block| celestia_proto::ibc::core::client::v1::Height {
            revision_number: block.revision,
            revision_height: block.height,
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

    use super::*;

    #[test]
    fn writes_packets_as_go_does() {
        let mut packet = Packet {
            sequence: 3,
            source_port: "wasm.a".into(),
            source_channel: "channel-1".into(),
            destination_port: "wasm.b".into(),
            destination_channel: "channel-2".into(),
            data: vec![1],
            timeout_height: None,
            timeout_timestamp: 9,
        };
        let json = |packet: &Packet| {
            let relayer = "c";
            let packet = packet.into();
            String::from_utf8(go_json(&PacketMsg { packet, relayer }).unwrap()).unwrap()
        };
        let start = concat!(
            r#"{"packet":{"data":"AQ==","src":{"port_id":"wasm.a","channel_id":"channel-1"},"#,
            r#""dest":{"port_id":"wasm.b","channel_id":"channel-2"},"sequence":3,"timeout":"#,
        );
        let expected = format!(r#"{start}{{"block":null,"timestamp":"9"}}}},"relayer":"c"}}"#);
        assert_eq!(json(&packet), expected);

        packet.timeout_timestamp = 0;
        packet.timeout_height = Some(celestia_proto::ibc::core::client::v1::Height {
            revision_number: 4,
            revision_height: 5,
        });
        let expected =
            format!(r#"{start}{{"block":{{"revision":4,"height":5}}}}}},"relayer":"c"}}"#);
        assert_eq!(json(&packet), expected);
    }
}
