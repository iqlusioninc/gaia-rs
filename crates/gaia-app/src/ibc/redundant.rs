//! ibc-go's `RedundantRelayDecorator`: keeps transactions out of the mempool if
//! another relayer has relayed all of their packets. Blocks do not run it.

use celestia_proto::Any;
use prost::{Message, Name};
use sdk::router::MsgRouter;
use sdk::{Context, ExecMode, Result};
use x_ibc::client::ClientMessage;
use x_ibc::errors::{channel as channel_errors, client as client_errors};
use x_ibc::lightclients::tendermint as tm;

use super::{
    MsgAcknowledgement, MsgRecvPacket, MsgTimeout, MsgTimeoutOnClose, MsgUpdateClient,
    ResponseResultType, TENDERMINT, check_active, client, client_state, client_status, client_type,
    find_channel, mark_received, receive, route_any,
};
use crate::router::{Router, as_held_by_go, decode};
use crate::wasm::Contracts;
use crate::wasm::light_client::{self, WasmClient};
use crate::{ibc_v2, unsupported};

/// The only field of the responses for packets, of both versions of IBC.
#[derive(Clone, Copy, PartialEq, Message)]
struct PacketResponse {
    #[prost(enumeration = "ResponseResultType", tag = "1")]
    result: i32,
}

/// Fails if the transaction only has packets, and none of them is new.
pub(crate) fn check_redundant(
    ctx: &mut Context<'_>,
    router: &Router<'_>,
    messages: &[Any],
) -> Result<()> {
    if !matches!(ctx.mode, ExecMode::Check | ExecMode::ReCheck) {
        return Ok(());
    }
    let (mut packets, mut new) = (0, 0);
    for msg in messages {
        let url = &msg.type_url;
        let is_new = if *url == MsgUpdateClient::type_url() {
            update(ctx, router.contracts, &decode(&as_held_by_go(msg))?)?;
            continue;
        } else if *url == MsgRecvPacket::type_url() {
            is_unreceived(ctx, router.contracts, &decode(&as_held_by_go(msg))?)?
        } else if [
            MsgAcknowledgement::type_url(),
            MsgTimeout::type_url(),
            MsgTimeoutOnClose::type_url(),
            ibc_v2::MsgRecvPacket::type_url(),
            ibc_v2::MsgAcknowledgement::type_url(),
            ibc_v2::MsgTimeout::type_url(),
        ]
        .contains(url)
        {
            // These run completely, with the modules and contracts.
            let response: PacketResponse = decode(&router.handle(ctx, msg)?)?;
            response.result() != ResponseResultType::Noop
        } else {
            return Ok(());
        };
        packets += 1;
        new += i32::from(is_new);
    }
    if packets > 0 && new == 0 {
        return Err(channel_errors::redundant_tx(""));
    }
    Ok(())
}

/// `recvPacketCheckTx` and `recvPacketReCheckTx`: marks a packet as received,
/// but does not give it to its module.
fn is_unreceived(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgRecvPacket,
) -> Result<bool> {
    let packet = &msg.packet.clone().unwrap_or_default();
    let branch = ctx.branch();
    let is_new = if ctx.mode == ExecMode::ReCheck {
        find_channel(ctx, &packet.destination_port, &packet.destination_channel)
            .and_then(|channel| mark_received(ctx, packet, &channel))
    } else {
        receive(ctx, contracts, packet, msg).map(|channel| channel.is_some())
    }
    .map_err(|e| e.wrap("receive packet verification failed"))?;
    if is_new {
        ctx.write(branch);
    } else {
        ctx.discard(branch);
    }
    Ok(is_new)
}

/// `updateClientCheckTx`, which does not look for misbehaviour.
fn update(ctx: &mut Context<'_>, contracts: &Contracts, msg: &MsgUpdateClient) -> Result<()> {
    let (id, any) = (&*msg.client_id, msg.client_message.as_ref());
    let for_contract = light_client::client_message(any)?;
    let message = match &for_contract {
        Some(_) => None,
        None => Some(ClientMessage::from_any(any)?),
    };
    let status = client_status(ctx, contracts, id)?;
    check_active("update", id, &status)?;
    route_any(ctx, id)?;

    let is_first = ctx.mode == ExecMode::Check;
    match (client_type(id), message, for_contract) {
        (Some(client::LOCALHOST_CLIENT_ID), ..) if is_first => {
            Err(client_errors::update_client_failed(
                "client message verification is unsupported by the localhost client",
            ))
        }
        (Some(client::LOCALHOST_CLIENT_ID), ..) => Ok(()),
        (Some(TENDERMINT), Some(ClientMessage::Tendermint(message)), _) => {
            if is_first {
                let state = client_state(ctx, id)?;
                tm::verify_client_message(ctx, id, &state, &message)?;
            }
            let state = client_state(ctx, id)?;
            tm::update_state(ctx, id, &state, &message).map(drop)
        }
        (Some(light_client::CLIENT_TYPE), _, Some(message)) => {
            let client = WasmClient { contracts, id };
            if is_first {
                client.verify_message(ctx, &message)?;
            }
            client.update_state(ctx, &message).map(drop)
        }
        _ => Err(unsupported("a client message for a client of another type")),
    }
}
