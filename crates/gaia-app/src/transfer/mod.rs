//! ibc-go v10 `transfer`: tokens sent to and received from other chains.

pub(crate) mod forward;
pub(crate) mod send;

use celestia_proto::cosmos::bank::v1beta1::{DenomUnit, Metadata};
use celestia_proto::ibc::core::channel::v1::Packet;
use math::Int;
use prost::Message;
use sdk::coins::{Coin, Coins};
use sdk::event::event;
use sdk::{Context, Result, SdkError};
use sha2::{Digest, Sha256};
use x_ibc::errors::ibc as errors;
use x_ibc::gojson::escape_string;
use x_ibc::router::Acknowledgement;
use x_transfer::relay::{self, PacketData, errors as transfer_errors};

use crate::unsupported;

pub(crate) const PORT: &str = "transfer";
pub(crate) const VERSION: &str = "ics20-1";
const DENOM_KEY: u8 = 3;
/// `DenomMetadataPrefix` of x/bank.
const BANK_METADATA_KEY: u8 = 1;

/// A token's name on its own chain, and the channels it came through.
#[derive(Clone, PartialEq, Message)]
pub(crate) struct Denom {
    #[prost(string, tag = "1")]
    base: String,
    #[prost(message, repeated, tag = "3")]
    trace: Vec<Hop>,
}

#[derive(Clone, PartialEq, Message)]
struct Hop {
    #[prost(string, tag = "1")]
    port_id: String,
    #[prost(string, tag = "2")]
    channel_id: String,
}

impl Denom {
    /// `ExtractDenomFromPath`.
    pub(crate) fn parse(path: &str) -> Result<Self> {
        let parts: Vec<&str> = path.split('/').collect();
        let mut trace = vec![];
        let mut rest = parts.as_slice();
        while let [port, channel, after @ ..] = rest
            && parts.len() > 2
        {
            // IBC v2 has client IDs in place of channel IDs.
            if !x_ibc::channel::is_valid_channel_id(channel) && !is_client_id(channel) {
                break;
            }
            trace.push(Hop {
                port_id: (*port).to_owned(),
                channel_id: (*channel).to_owned(),
            });
            rest = after;
        }
        Ok(Self {
            base: rest.join("/"),
            trace,
        })
    }

    /// `Denom.Validate`.
    fn validate(&self) -> Result<()> {
        if self.base.trim().is_empty() {
            return Err(transfer_errors::invalid_denom_for_transfer(
                "base denomination cannot be blank",
            ));
        }
        for hop in &self.trace {
            x_ibc::host::port_identifier_validator(&hop.port_id)?;
            x_ibc::host::channel_identifier_validator(&hop.channel_id)?;
        }
        Ok(())
    }

    fn path(&self) -> String {
        let hops = self.trace.iter();
        let hops = hops.map(|hop| format!("{}/{}/", hop.port_id, hop.channel_id));
        hops.chain([self.base.clone()]).collect()
    }

    fn hash(&self) -> [u8; 32] {
        Sha256::digest(self.path()).into()
    }

    /// `IBCDenom`: its name on this chain.
    pub(crate) fn local_name(&self) -> String {
        if self.trace.is_empty() {
            self.base.clone()
        } else {
            format!("ibc/{}", hex::encode_upper(self.hash()))
        }
    }

    /// `HasPrefix`: whether the channel is the last that the token came through.
    fn came_through(&self, port: &str, channel: &str) -> bool {
        let last = self.trace.first();
        last.is_some_and(|hop| hop.port_id == port && hop.channel_id == channel)
    }

    /// The denom of a token on this chain, by its name here.
    fn of_local(ctx: &mut Context<'_>, name: &str) -> Result<Self> {
        let Some(hash) = name.strip_prefix("ibc/") else {
            return Ok(Self {
                base: name.to_owned(),
                trace: vec![],
            });
        };
        let bytes = hex::decode(hash)
            .map_err(|e| transfer_errors::invalid_denom_for_transfer(&e.to_string()))?;
        let key = [&[DENOM_KEY], bytes.as_slice()].concat();
        let denom = ctx.get(x_transfer::STORE_KEY, &key)?;
        let denom = denom
            .filter(|denom| !denom.is_empty())
            .ok_or_else(|| transfer_errors::trace_not_found(hash))?;
        Self::decode(denom.as_slice()).map_err(|e| sdk::error::go_panic(e.to_string()))
    }

    /// The denom of a received packet on this chain, and whether it returns
    /// to this chain.
    pub(crate) fn received(packet: &Packet, path: &str) -> Result<(Self, bool)> {
        let mut denom = Self::parse(path)?;
        let returns = denom.came_through(&packet.source_port, &packet.source_channel);
        if returns {
            denom.trace.remove(0);
        } else {
            denom.trace.insert(
                0,
                Hop {
                    port_id: packet.destination_port.clone(),
                    channel_id: packet.destination_channel.clone(),
                },
            );
        }
        Ok((denom, returns))
    }

    /// Go's JSON, in which a denom without channels has no empty list.
    fn json(&self) -> String {
        if self.trace.is_empty() {
            return format!(r#"{{"base":{},"trace":null}}"#, escape_string(&self.base));
        }
        let hops = self.trace.iter().map(|hop| {
            format!(
                r#"{{"port_id":{},"channel_id":{}}}"#,
                escape_string(&hop.port_id),
                escape_string(&hop.channel_id)
            )
        });
        let hops: Vec<String> = hops.collect();
        format!(
            r#"{{"base":{},"trace":[{}]}}"#,
            escape_string(&self.base),
            hops.join(",")
        )
    }

    fn metadata(&self) -> Metadata {
        let path = self.path();
        Metadata {
            description: format!("IBC token from {path}"),
            denom_units: vec![DenomUnit {
                denom: self.base.clone(),
                ..DenomUnit::default()
            }],
            base: self.local_name(),
            name: format!("{path} IBC token"),
            display: path,
            symbol: self.base.to_uppercase(),
            ..Metadata::default()
        }
    }
}

/// `IsValidClientID`.
fn is_client_id(id: &str) -> bool {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let Some((name, number)) = id.rsplit_once('-') else {
        return false;
    };
    id == "09-localhost"
        || name.starts_with(is_word)
            && name.ends_with(is_word)
            && name.chars().all(|c| is_word(c) || c == '-')
            && number.len() <= 20
            && number.chars().all(|c| c.is_ascii_digit())
            && number.parse::<u64>().is_ok()
}

/// What the callbacks middleware looks for in the memo of a received packet.
const CALLBACK: &str = "dest_callback";

/// Packet data that Go's various decoders could read differently, or whose memo
/// has one of the `instructions`, is not supported.
pub(crate) fn packet_data(packet: &Packet, instructions: &[&str]) -> Result<PacketData> {
    let data = PacketData::decode(&packet.data)
        .map_err(|e| unsupported(&format!("transfer packet data ({e})")))?;
    if data.memo.trim_start().starts_with('{') {
        let memo: Option<serde_json::Value> = serde_json::from_str(&data.memo).ok();
        let plain = memo.is_some_and(|memo| {
            let mut instructions = instructions.iter();
            instructions.all(|instruction| memo.get(instruction).is_none())
        });
        if !plain {
            return Err(unsupported("a transfer with instructions in its memo"));
        }
    }
    Ok(data)
}

/// `FungibleTokenPacketData.ValidateBasic`.
fn validate(data: &PacketData) -> Result<Int> {
    let amount = Int::parse(&data.amount)
        .map_err(|_| transfer_errors::invalid_amount("unable to parse transfer amount"))?;
    if !amount.is_positive() {
        return Err(transfer_errors::invalid_amount(
            "amount must be strictly positive",
        ));
    }
    if data.sender.trim().is_empty() || data.receiver.trim().is_empty() {
        return Err(errors::invalid_address("address cannot be blank"));
    }
    Denom::parse(&data.denom)?.validate()?;
    Ok(amount)
}

/// The transfer module's `OnRecvPacket`, with the callbacks middleware's.
pub(crate) fn receive_packet(ctx: &mut Context<'_>, packet: &Packet) -> Result<Acknowledgement> {
    let data = packet_data(packet, &[CALLBACK])?;
    let result = match validate(&data) {
        Ok(amount) => {
            receive_tokens(ctx, packet, &data, amount).map_err(|error| (error, data.clone()))
        }
        // The event then has no packet data.
        Err(error) => Err((error.wrap("invalid packet data"), PacketData::default())),
    };
    let (ack, data, error) = match result {
        Ok(()) => (Acknowledgement::result(&[1]), data, None),
        Err((error, data)) => (Acknowledgement::error(&error), data, Some(error)),
    };
    let mut attributes = vec![
        ("sender", data.sender),
        ("receiver", data.receiver),
        ("denom", data.denom),
        ("amount", data.amount),
        ("memo", data.memo),
        ("success", ack.success.to_string()),
    ];
    if let Some(SdkError { log, .. }) = error {
        attributes.push(("error", log));
    }
    ctx.events.emit_all([
        event("fungible_token_packet", attributes),
        event("message", [("module", "transfer")]),
    ]);
    if ack.success {
        // The callbacks middleware reads the channel's version to decode the
        // packet, before it finds nothing to call.
        let (port, id) = (&packet.destination_port, &packet.destination_channel);
        x_ibc::channel::get_channel(ctx, port, id)?;
    }
    Ok(ack)
}

/// The keeper's `OnRecvPacket`.
fn receive_tokens(
    ctx: &mut Context<'_>,
    packet: &Packet,
    data: &PacketData,
    amount: Int,
) -> Result<()> {
    if !x_transfer::get_params(ctx)?.receive_enabled {
        return Err(transfer_errors::receive_disabled(""));
    }
    let receiver = relay::acc_address(&data.receiver)
        .map_err(|_| errors::invalid_address("failed to decode receiver address"))?;
    // The accounts for which this differs in Gaia are rejected in `tx`.
    if x_bank::is_blocked(&receiver) {
        return Err(errors::unauthorized(format!(
            "{} is not allowed to receive funds",
            data.receiver
        )));
    }

    let (denom, returns) = Denom::received(packet, &data.denom)?;
    let coin = relay::new_coin(&denom.local_name(), amount)?;
    if returns {
        let (port, id) = (&packet.destination_port, &packet.destination_channel);
        return release(ctx, port, id, &coin, &receiver);
    }

    let key = [&[DENOM_KEY], &denom.hash()[..]].concat();
    if !ctx.has(x_transfer::STORE_KEY, &key)? {
        ctx.set(x_transfer::STORE_KEY, key, denom.encode_to_vec())?;
    }
    let key = [&[BANK_METADATA_KEY], coin.denom.as_bytes()].concat();
    if !ctx.has(x_bank::STORE_KEY, &key)? {
        x_bank::set_denom_metadata(ctx, &denom.metadata())?;
    }
    ctx.events.emit(event(
        "denomination",
        [
            ("denom_hash", hex::encode_upper(denom.hash())),
            ("denom", denom.json()),
        ],
    ));
    mint(ctx, &coin, &receiver)
}

/// `UnescrowCoin`.
fn release(
    ctx: &mut Context<'_>,
    port: &str,
    channel: &str,
    coin: &Coin,
    receiver: &[u8],
) -> Result<()> {
    let escrow = x_transfer::escrow_address(port, channel);
    x_bank::send_coins(ctx, &escrow, receiver, &Coins(vec![coin.clone()]))
        .map_err(|e| e.wrap("unable to unescrow tokens"))?;
    relay::sub_escrow(ctx, coin)
}

fn mint(ctx: &mut Context<'_>, coin: &Coin, receiver: &[u8]) -> Result<()> {
    let coins = Coins(vec![coin.clone()]);
    x_bank::mint_coins(ctx, "transfer", &coins).map_err(|e| e.wrap("failed to mint IBC tokens"))?;
    x_bank::send_coins(ctx, &x_auth::module_address("transfer"), receiver, &coins)
        .map_err(|e| e.wrap("failed to send coins to receiver"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use super::*;

    fn packet() -> Packet {
        Packet {
            source_port: "transfer".into(),
            source_channel: "channel-6".into(),
            destination_port: "transfer".into(),
            destination_channel: "channel-969".into(),
            ..Packet::default()
        }
    }

    #[test]
    fn names_received_tokens() {
        // From mainnet block 34394008.
        let (denom, returns) = Denom::received(&packet(), "ulava").unwrap();
        assert!(!returns);
        assert_eq!(
            denom.local_name(),
            "ibc/DA8A15E8BC3962CC433F2B4CA0B3233723DE4A1A68B17DB85C63ECC5B0F83F65"
        );
        assert_eq!(
            denom.json(),
            r#"{"base":"ulava","trace":[{"port_id":"transfer","channel_id":"channel-969"}]}"#
        );
    }

    #[test]
    fn removes_the_channel_of_returning_tokens() {
        let (denom, returns) = Denom::received(&packet(), "transfer/channel-6/uatom").unwrap();
        assert!(returns);
        assert_eq!(denom.local_name(), "uatom");
    }

    #[test]
    fn keeps_slashes_in_the_base() {
        let denom = Denom::parse("transfer/channel-1/factory/osmo1abc/token").unwrap();
        assert_eq!(denom.trace.len(), 1);
        assert_eq!(denom.base, "factory/osmo1abc/token");
        assert_eq!(Denom::parse("gamm/pool/1").unwrap().trace, []);
    }

    #[test]
    fn reads_paths_with_clients_of_ibc_v2() {
        let hops = |path: &str| Denom::parse(path).unwrap().trace.len();
        // From mainnet block 34395025.
        assert_eq!(hops("transfer/channel-0/transfer/08-wasm-1369/0x2260"), 2);
        assert_eq!(hops("transfer/09-localhost/uatom"), 1);
        for id in [
            "wasm",
            "-1",
            "a--1",
            "a b-1",
            "a-+1",
            "a-",
            "a-99999999999999999999",
        ] {
            assert_eq!(hops(&format!("transfer/{id}/uatom")), 0, "{id}");
        }
    }

    #[test]
    fn stops_at_instructions_in_the_memo() {
        let data = |memo: &str| {
            let mut packet = packet();
            packet.data = PacketData {
                memo: memo.into(),
                ..PacketData::default()
            }
            .marshal_unsorted();
            packet_data(&packet, &[CALLBACK])
        };
        for memo in ["", "forward", r#"{"note":"forward"}"#] {
            assert!(data(memo).is_ok(), "{memo}");
        }
        for memo in [r#"{"dest_callback":{}}"#, "{"] {
            assert!(data(memo).is_err(), "{memo}");
        }
    }
}
