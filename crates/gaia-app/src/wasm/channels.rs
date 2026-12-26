//! wasmd's `IBCHandler`: the channels of contracts.

use celestia_proto::ibc::core::channel::v1::{Channel, Counterparty};
use cosmwasm_std::{ContractResult, IbcChannelOpenResponse};
use x_ibc::channel;
use x_ibc::errors::channel as channel_errors;

use super::packets::{Endpoint, contract_of};
use super::*;
use crate::handshake::Proposal;

/// `IBCChannel`, in Go's order like the types below.
#[derive(Serialize)]
pub(super) struct JsonChannel<'a> {
    endpoint: Endpoint<'a>,
    counterparty_endpoint: Endpoint<'a>,
    order: String,
    version: &'a str,
    connection_id: &'a str,
}

impl<'a> JsonChannel<'a> {
    pub(super) fn new(
        endpoint: Endpoint<'a>,
        counterparty: &'a Counterparty,
        ordering: i32,
        version: &'a str,
        connection_id: &'a str,
    ) -> Self {
        Self {
            endpoint,
            counterparty_endpoint: Endpoint {
                port_id: &counterparty.port_id,
                channel_id: &counterparty.channel_id,
            },
            order: channel::order_name(ordering).into_owned(),
            version,
            connection_id,
        }
    }
}

impl<'a> From<&Proposal<'a>> for JsonChannel<'a> {
    fn from(proposal: &Proposal<'a>) -> Self {
        let endpoint = Endpoint {
            port_id: proposal.port,
            channel_id: proposal.id,
        };
        let Proposal {
            counterparty,
            ordering,
            version,
            hop,
            ..
        } = *proposal;
        Self::new(endpoint, counterparty, ordering, version, hop)
    }
}

/// `IBCChannelOpenMsg`, `IBCChannelConnectMsg` and `IBCChannelCloseMsg`.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum ChannelMsg<'a> {
    OpenInit {
        channel: JsonChannel<'a>,
    },
    OpenTry {
        channel: JsonChannel<'a>,
        counterparty_version: &'a str,
    },
    OpenAck {
        channel: JsonChannel<'a>,
        counterparty_version: &'a str,
    },
    OpenConfirm {
        channel: JsonChannel<'a>,
    },
    CloseInit {
        channel: JsonChannel<'a>,
    },
    CloseConfirm {
        channel: JsonChannel<'a>,
    },
}

impl Router<'_> {
    pub(crate) fn channel_open_init(
        self,
        ctx: &mut Context<'_>,
        proposal: &Proposal<'_>,
    ) -> sdk::Result<String> {
        let channel = proposal.into();
        let version = self.open_channel(ctx, proposal.port, &ChannelMsg::OpenInit { channel })?;
        match version.as_deref().unwrap_or(proposal.version) {
            "" => Err(wasm_error(12, "version")),
            version => Ok(version.to_owned()),
        }
    }

    pub(crate) fn channel_open_try(
        self,
        ctx: &mut Context<'_>,
        proposal: &Proposal<'_>,
    ) -> sdk::Result<String> {
        let msg = ChannelMsg::OpenTry {
            channel: proposal.into(),
            counterparty_version: proposal.version,
        };
        let version = self.open_channel(ctx, proposal.port, &msg)?;
        Ok(version.unwrap_or_else(|| proposal.version.to_owned()))
    }

    /// `OnOpenChannel`: the version that the contract prefers, if any.
    fn open_channel(
        self,
        ctx: &mut Context<'_>,
        port: &str,
        msg: &ChannelMsg<'_>,
    ) -> sdk::Result<Option<String>> {
        let contract = contract_of(port).map_err(|e| e.error.wrap("contract port id"))?;
        let version = self
            .ask_about_channel(ctx, &contract, msg)
            .map_err(|failure| failure.error)?;
        Ok(version.filter(|version| !version.is_empty()))
    }

    fn ask_about_channel(
        self,
        ctx: &mut Context<'_>,
        contract: &[u8],
        msg: &ChannelMsg<'_>,
    ) -> Result<Option<String>> {
        let (info, code) = instance(ctx, contract)?;
        let cost = setup_cost(ctx, info.code_id)?;
        charge(ctx, cost, "Loading CosmWasm module: ibc-open-channel")?;
        let env = self.env(ctx, contract)?;
        let msg = go_json(msg)?;
        let result = self
            .run(ctx, contract, &code, |vm| {
                cosmwasm_vm::call_ibc_channel_open_raw(vm, &env, &msg)
            })?
            .map_err(|e| wasm_error(5, &e))?;
        match read_result::<IbcChannelOpenResponse>(&result)? {
            ContractResult::Ok(answer) => Ok(answer.map(|answer| answer.version)),
            ContractResult::Err(error) => Err(Failure::deterministic(wasm_error(5, &error))),
        }
    }

    pub(crate) fn channel_open_ack(
        self,
        ctx: &mut Context<'_>,
        port: &str,
        id: &str,
    ) -> sdk::Result<()> {
        self.connect(ctx, port, id, |channel| ChannelMsg::OpenAck {
            // The channel already has it.
            counterparty_version: channel.version,
            channel,
        })
    }

    pub(crate) fn channel_open_confirm(
        self,
        ctx: &mut Context<'_>,
        port: &str,
        id: &str,
    ) -> sdk::Result<()> {
        self.connect(ctx, port, id, |channel| ChannelMsg::OpenConfirm { channel })
    }

    /// `OnConnectChannel`.
    fn connect(
        self,
        ctx: &mut Context<'_>,
        port: &str,
        id: &str,
        msg: impl for<'c> FnOnce(JsonChannel<'c>) -> ChannelMsg<'c>,
    ) -> sdk::Result<()> {
        let reason = "Loading CosmWasm module: ibc-connect-channel";
        self.tell_about(ctx, port, id, msg, reason, |vm, env, msg| {
            cosmwasm_vm::call_ibc_channel_connect_raw(vm, env, msg)
        })
    }

    pub(crate) fn channel_close_init(
        self,
        ctx: &mut Context<'_>,
        port: &str,
        id: &str,
    ) -> sdk::Result<()> {
        self.close(ctx, port, id, |channel| ChannelMsg::CloseInit { channel })
    }

    pub(crate) fn channel_close_confirm(
        self,
        ctx: &mut Context<'_>,
        port: &str,
        id: &str,
    ) -> sdk::Result<()> {
        self.close(ctx, port, id, |channel| ChannelMsg::CloseConfirm {
            channel,
        })
    }

    /// `OnCloseChannel`.
    fn close(
        self,
        ctx: &mut Context<'_>,
        port: &str,
        id: &str,
        msg: impl for<'c> FnOnce(JsonChannel<'c>) -> ChannelMsg<'c>,
    ) -> sdk::Result<()> {
        let reason = "Loading CosmWasm module: ibc-close-channel";
        self.tell_about(ctx, port, id, msg, reason, |vm, env, msg| {
            cosmwasm_vm::call_ibc_channel_close_raw(vm, env, msg)
        })
    }

    /// Tells a contract about one of its channels.
    fn tell_about(
        self,
        ctx: &mut Context<'_>,
        port: &str,
        id: &str,
        msg: impl for<'c> FnOnce(JsonChannel<'c>) -> ChannelMsg<'c>,
        reason: &'static str,
        entry: impl FnOnce(&mut ContractInstance, &[u8], &[u8]) -> cosmwasm_vm::VmResult<Vec<u8>> + Send,
    ) -> sdk::Result<()> {
        let contract = contract_of(port).map_err(|e| e.error.wrap("contract port id"))?;
        let mut stored = || -> sdk::Result<Channel> {
            channel::get_channel(ctx, port, id)?.ok_or_else(|| {
                channel_errors::channel_not_found(format!("port ID ({port}) channel ID ({id})"))
            })
        };
        let channel = stored()?;
        // `GetAppVersion` reads it again.
        let version = stored()?.version;
        let endpoint = Endpoint {
            port_id: port,
            channel_id: id,
        };
        let counterparty = channel.counterparty.unwrap_or_default();
        let hop = channel.connection_hops.first().map_or("", String::as_str);
        let json = JsonChannel::new(endpoint, &counterparty, channel.ordering, &version, hop);
        self.tell(ctx, &contract, &msg(json), reason, entry)
            .map_err(|failure| failure.error)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

    use super::*;

    #[test]
    fn writes_channels_as_go_does() {
        let counterparty = Counterparty {
            port_id: "wasm.b".into(),
            channel_id: "channel-2".into(),
        };
        let proposal = Proposal {
            port: "wasm.a",
            id: "channel-1",
            hop: "connection-3",
            ordering: 1,
            counterparty: &counterparty,
            version: "v",
        };
        let msg = ChannelMsg::OpenTry {
            channel: (&proposal).into(),
            counterparty_version: "v",
        };
        let expected = concat!(
            r#"{"open_try":{"channel":{"endpoint":{"port_id":"wasm.a","channel_id":"channel-1"},"#,
            r#""counterparty_endpoint":{"port_id":"wasm.b","channel_id":"channel-2"},"#,
            r#""order":"ORDER_UNORDERED","version":"v","connection_id":"connection-3"},"#,
            r#""counterparty_version":"v"}}"#
        );
        let json = String::from_utf8(go_json(&msg).unwrap()).unwrap();
        assert_eq!(json, expected);
    }
}
