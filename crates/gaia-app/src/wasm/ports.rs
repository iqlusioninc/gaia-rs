//! What contracts ask about their port and about channels: `IBCQuerier`.

use celestia_proto::ibc::core::channel::v1::{Channel, Counterparty};
use cosmwasm_std::IbcQuery;
use sdk::Context;
use sdk::error::go_panic;
use serde::Serialize;
use x_ibc::host::{KEY_CHANNEL_END_PREFIX, channel_key};

use super::channels::JsonChannel;
use super::packets::Endpoint;
use super::{Result, decode_stored, get_contract, go_json, query};

/// `OPEN`
const OPEN: i32 = 3;

#[derive(Serialize)]
struct PortId {
    port_id: String,
}

#[derive(Serialize)]
struct ListChannels<'a> {
    channels: Vec<JsonChannel<'a>>,
}

#[derive(Serialize)]
struct OneChannel<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    channel: Option<JsonChannel<'a>>,
}

pub(super) fn answer(ctx: &mut Context<'_>, caller: &[u8], query: IbcQuery) -> Result<Vec<u8>> {
    match query {
        IbcQuery::PortId {} => go_json(&PortId {
            port_id: get_contract(ctx, caller)?.ibc_port_id,
        }),
        #[expect(deprecated, reason = "older contracts use it")]
        IbcQuery::ListChannels { port_id } => {
            let port = port_or_own(ctx, caller, port_id)?;
            let stored = if port.is_empty() {
                vec![]
            } else {
                channels_of(ctx, &port)?
            };
            let channels = stored
                .iter()
                .filter(|(_, channel)| channel.state == OPEN)
                .map(|(path, channel)| {
                    let path: Vec<_> = path.split('/').collect();
                    let [_, "ports", port, "channels", id, ..] = path[..] else {
                        return Err(go_panic("cannot parse channel path"));
                    };
                    json(port, id, channel)
                })
                .collect::<sdk::Result<_>>()?;
            go_json(&ListChannels { channels })
        }
        IbcQuery::Channel {
            channel_id,
            port_id,
        } => {
            let port = port_or_own(ctx, caller, port_id)?;
            let stored = ctx.get(x_ibc::STORE_KEY, &channel_key(&port, &channel_id))?;
            let channel = stored
                .filter(|stored| !stored.is_empty())
                .map(|stored| decode_stored::<Channel>(&stored))
                .transpose()?
                .filter(|channel| channel.state == OPEN);
            go_json(&OneChannel {
                channel: channel
                    .as_ref()
                    .map(|channel| json(&port, &channel_id, channel))
                    .transpose()?,
            })
        }
        _ => Err(query::not_allowed("unknown IBCQuery variant".into())),
    }
}

fn port_or_own(ctx: &mut Context<'_>, caller: &[u8], port: Option<String>) -> Result<String> {
    match port.filter(|port| !port.is_empty()) {
        Some(port) => Ok(port),
        None => Ok(get_contract(ctx, caller)?.ibc_port_id),
    }
}

/// `GetAllChannelsWithPortPrefix`: also of other ports that only start so.
fn channels_of(ctx: &mut Context<'_>, port: &str) -> Result<Vec<(String, Channel)>> {
    let prefix = if port.trim().is_empty() {
        KEY_CHANNEL_END_PREFIX.to_owned()
    } else {
        format!("{KEY_CHANNEL_END_PREFIX}/ports/{port}")
    };
    let mut channels = vec![];
    let mut stored = ctx.prefix_iter(x_ibc::STORE_KEY, prefix.as_bytes())?;
    while let Some((path, channel)) = stored.next(ctx)? {
        let path = gostr::from_go_vec(path);
        channels.push((path, decode_stored(&channel)?));
    }
    Ok(channels)
}

fn json<'a>(
    port_id: &'a str,
    channel_id: &'a str,
    channel: &'a Channel,
) -> sdk::Result<JsonChannel<'a>> {
    let hop = channel
        .connection_hops
        .first()
        .ok_or_else(|| go_panic("runtime error: index out of range [0] with length 0"))?;
    let endpoint = Endpoint {
        port_id,
        channel_id,
    };
    static NONE: Counterparty = Counterparty {
        port_id: String::new(),
        channel_id: String::new(),
    };
    let counterparty = channel.counterparty.as_ref().unwrap_or(&NONE);
    Ok(JsonChannel::new(
        endpoint,
        counterparty,
        channel.ordering,
        &channel.version,
        hop,
    ))
}
