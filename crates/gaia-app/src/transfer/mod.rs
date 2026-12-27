//! ibc-go v10 `transfer`: tokens sent to and received from other chains.

pub(crate) mod callbacks;
pub(crate) mod channels;
pub(crate) mod encoding;
mod format;
pub(crate) mod forward;
pub(crate) mod queries;
pub(crate) mod send;
pub(crate) mod v2;

use celestia_proto::cosmos::bank::v1beta1::Metadata;
use celestia_proto::ibc::applications::transfer::v1::DenomTrace;
use celestia_proto::ibc::core::channel::v1::Packet;
use gojson::Kind;
use kvstore::unwind::{self, Unwind};
use math::Int;
use prost::Message;
use sdk::coins::{Coin, Coins};
use sdk::error::go_panic;
use sdk::event::event;
use sdk::{Context, Result, SdkError};
use sha2::{Digest, Sha256};
use x_ibc::channel::AckResponse;
use x_ibc::errors::ibc as errors;
use x_ibc::gojson::escape_string;
use x_ibc::router::Acknowledgement;
use x_transfer::relay::{self, PacketData, errors as transfer_errors};

use crate::router::Router;
use crate::unsupported;
use crate::wasm::settle_out_of_gas;

pub(crate) use x_transfer::{PORT_ID as PORT, VERSION};
const DENOM_KEY: u8 = 3;
/// `DenomMetadataPrefix` of x/bank.
const BANK_METADATA_KEY: u8 = 1;

/// A token's name on its own chain, and the channels it came through.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Denom {
    base: String,
    trace: Vec<Hop>,
}

/// The name may be any bytes.
#[derive(Clone, PartialEq, Message)]
struct StoredDenom {
    #[prost(bytes = "vec", tag = "1")]
    base: Vec<u8>,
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
        let mut base = path;
        let mut trace = vec![];
        // Consume only recognized hops. A factory denomination can have
        // many slashes of its own and the suffix must be preserved verbatim.
        while let Some((port, rest)) = base.split_once('/') {
            let (channel, after) = match rest.split_once('/') {
                Some(pair) => pair,
                // ibc-go checks the component count of the original path.
                // A final hop after an earlier one can leave a blank base.
                None if !trace.is_empty() => (rest, ""),
                None => break,
            };
            // IBC v2 has client IDs in place of channel IDs.
            if !x_ibc::channel::is_valid_channel_id(channel) && !is_client_id(channel) {
                break;
            }
            trace.push(Hop {
                port_id: port.to_owned(),
                channel_id: channel.to_owned(),
            });
            base = after;
        }
        Ok(Self {
            base: base.to_owned(),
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

    fn stored(&self) -> Vec<u8> {
        let stored = StoredDenom {
            base: gostr::to_go_bytes(&self.base).into_owned(),
            trace: self.trace.clone(),
        };
        stored.encode_to_vec()
    }

    fn hash(&self) -> [u8; 32] {
        Sha256::digest(gostr::to_go_bytes(&self.path())).into()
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
        let stored = StoredDenom::decode(denom.as_slice())
            .map_err(|e| sdk::error::go_panic(e.to_string()))?;
        Ok(Self {
            base: gostr::from_go_vec(stored.base),
            trace: stored.trace,
        })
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
        let hops = self.trace.iter();
        let hops: Vec<String> = hops
            .map(|hop| format!("{}/{}", hop.port_id, hop.channel_id))
            .collect();
        let shared = x_transfer::denom_metadata(&DenomTrace {
            path: hops.join("/"),
            base_denom: self.base.clone(),
        });
        // The shared name has another hash if the base is not UTF-8.
        Metadata {
            base: self.local_name(),
            ..shared
        }
    }
}

/// `IsValidClientID`.
pub(crate) fn is_client_id(id: &str) -> bool {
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

/// What a memo has under a key, if it is a JSON object as `encoding/json` reads
/// one into a map. Others are plain text.
fn instruction(memo: &str, key: &str) -> Option<gojson::Value> {
    let memo = memo.as_bytes();
    gojson::on_large_stack(memo.len(), || {
        let mut memo = gojson::parse(memo).ok()?;
        let is_float = |n: &str| n.parse::<f64>().is_ok_and(f64::is_finite);
        if !memo.all(|v| !matches!(&v.kind, Kind::Number(n) if !is_float(n))) {
            return None;
        }
        let Kind::Object(members) = &mut memo.kind else {
            return None;
        };
        let found = members.iter().rposition(|(name, _)| name == key)?;
        Some(members.swap_remove(found).1)
    })
}

/// `FungibleTokenPacketData.UnmarshalJSON`: what `encoding/json` reads, but only
/// with fields that it knows.
pub(crate) fn packet_data(packet: &Packet) -> Result<PacketData> {
    decode_packet_data(&packet.data).map_err(x_ibc::errors::unregistered)
}

fn held_by_go(text: &str) -> String {
    gostr::from_go_bytes(text.as_bytes()).into_owned()
}

fn decode_packet_data(json: &[u8]) -> std::result::Result<PacketData, String> {
    let parsed = gojson::on_large_stack(json.len(), || gojson::parse(json))?;
    let mut data = PacketData::default();
    let members = match &parsed.kind {
        Kind::Object(members) => members.as_slice(),
        Kind::Null => &[][..],
        other => return Err(format!("json: cannot unmarshal {}", other.type_name())),
    };
    for (name, value) in members {
        let is = |field: &str| name == field || gostr::equal_fold(&held_by_go(name), field);
        let field = if is("denom") {
            &mut data.denom
        } else if is("amount") {
            &mut data.amount
        } else if is("sender") {
            &mut data.sender
        } else if is("receiver") {
            &mut data.receiver
        } else if is("memo") {
            &mut data.memo
        } else {
            return Err(format!("json: unknown field {name:?}"));
        };
        match &value.kind {
            Kind::String(value) => *field = held_by_go(value),
            Kind::Null => {}
            other => {
                let kind = other.type_name();
                return Err(format!("json: cannot unmarshal {kind} into {name}"));
            }
        }
    }
    Ok(data)
}

/// `FungibleTokenPacketData.ValidateBasic`.
fn validate(data: &PacketData) -> Result<Int> {
    let amount = Int::parse(&data.amount).map_err(|_| {
        let log = format!(
            "unable to parse transfer amount ({}) into math.Int",
            data.amount
        );
        transfer_errors::invalid_amount(&log)
    })?;
    if !amount.is_positive() {
        // Go adds where the number is in its memory.
        return Err(transfer_errors::invalid_amount(
            "amount must be strictly positive",
        ));
    }
    if data.sender.trim().is_empty() {
        return Err(errors::invalid_address("sender address cannot be blank"));
    }
    if data.receiver.trim().is_empty() {
        return Err(errors::invalid_address("receiver address cannot be blank"));
    }
    Denom::parse(&data.denom)?.validate()?;
    Ok(amount)
}

/// The transfer module's `OnRecvPacket`, with the callbacks middleware's.
pub(crate) fn receive_packet(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    packet: &Packet,
) -> Result<Acknowledgement> {
    let packet_data = packet_data(packet)?;
    let data = packet_data.clone();
    let result = match validate(&data) {
        Ok(amount) => {
            let (received, unwound) = unwind::scope(|| receive_tokens(ctx, packet, &data, amount));
            if let Some(unwound) = unwound {
                // While Go unwinds, also because gas ran out, it reports the
                // acknowledgement that there is not yet, and so panics again.
                if matches!(unwound, Unwind::OutOfGas) {
                    settle_out_of_gas(&mut ctx.gas);
                }
                return Err(go_panic(
                    "runtime error: invalid memory address or nil pointer dereference",
                ));
            }
            received.map_err(|error| (error, data.clone()))
        }
        // The event then has no packet data.
        Err(error) => Err((error.wrap("invalid packet data"), PacketData::default())),
    };
    let (ack, data, error) = match result {
        Ok(()) => (Acknowledgement::result(&[1]), data, None),
        Err((error, data)) => (Acknowledgement::error(&error), data, Some(error)),
    };
    report_received(ctx, data, &ack, error.as_ref());
    if ack.success {
        let path = callbacks::Path::Channels;
        let called =
            callbacks::receive_packet(ctx, router, path, packet, &packet_data, &ack.bytes)?;
        if let Err(error) = called {
            return Ok(Acknowledgement::error(&error));
        }
    }
    Ok(ack)
}

/// `EmitOnRecvPacketEvent`.
fn report_received(
    ctx: &mut Context<'_>,
    data: PacketData,
    ack: &Acknowledgement,
    error: Option<&SdkError>,
) {
    let mut attributes = vec![
        ("sender", data.sender),
        ("receiver", data.receiver),
        ("denom", data.denom),
        ("amount", data.amount),
        ("memo", data.memo),
        ("success", ack.success.to_string()),
    ];
    if let Some(error) = error {
        attributes.push(("error", error.log.clone()));
    }
    ctx.events.emit_all([
        event("fungible_token_packet", attributes),
        event("message", [("module", "transfer")]),
    ]);
}

/// The keeper's `OnRecvPacket`.
fn receive_tokens(
    ctx: &mut Context<'_>,
    packet: &Packet,
    data: &PacketData,
    amount: Int,
) -> Result<()> {
    if gostr::go_len(&data.memo) > relay::MAXIMUM_MEMO_LENGTH {
        let log = format!(
            "error validating ICS-20 transfer packet data: memo must not exceed {} bytes: invalid memo",
            relay::MAXIMUM_MEMO_LENGTH
        );
        return Err(SdkError::new("transfer", 11, log));
    }
    if !x_transfer::get_params(ctx)?.receive_enabled {
        return Err(transfer_errors::receive_disabled(""));
    }
    let receiver = relay::acc_address(&data.receiver).map_err(|_| {
        let receiver = &data.receiver;
        errors::invalid_address(format!("failed to decode receiver address: {receiver}"))
    })?;
    if is_blocked(&receiver) {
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
        ctx.set(x_transfer::STORE_KEY, key, denom.stored())?;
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
    x_bank::send_coins(ctx, &escrow, receiver, &Coins(vec![coin.clone()])).map_err(|e| {
        e.wrap(
            "unable to unescrow tokens, this may be caused by a malicious counterparty module \
                 or a bug: please open an issue on counterparty module",
        )
    })?;
    relay::sub_escrow(ctx, coin)
}

/// `IsBlockedAddr`: unlike other modules' accounts, this one's may send and
/// receive.
fn is_blocked(address: &[u8]) -> bool {
    x_auth::module_address(x_transfer::MODULE_NAME) != address && x_bank::is_blocked(address)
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

    #[test]
    fn receives_unusual_packets_as_go_does() {
        let fixtures = include_str!("../../testdata/transfer_packets.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }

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
    fn receives_the_return_packet_committed_by_osmosis() {
        // osmosis-1 height 79255111, transfer/channel-0. Check the v8
        // sender's bytes with the v10 receiver before removing its hop.
        let packet = Packet {
            sequence: 4_667_860,
            source_channel: "channel-0".into(),
            destination_channel: "channel-141".into(),
            data: concat!(
                r#"{"denom":"transfer/channel-0/uatom","amount":"4299408","#,
                r#""sender":"osmo1m8wg4vxkefhs374qxmmqpyusgz289wmulex5qdwpfx7jnrxzer5s9cv83q","#,
                r#""receiver":"cosmos1m50uqddrhnkjv2gna5h6yxwhns8churry0udkf"}"#,
            )
            .as_bytes()
            .to_vec(),
            timeout_height: Some(Default::default()),
            timeout_timestamp: 1_798_466_495_198_840_600,
            ..packet()
        };
        assert_eq!(
            hex::encode(x_ibc::channel::commit_packet(&packet)),
            "a818af6a4f667e9243f1f7d838a5fdd4ea497b4a57287bcd9a4ecc580161bff0"
        );
        let data = packet_data(&packet).unwrap();
        assert_eq!(validate(&data).unwrap(), Int::from_u64(4_299_408));
        let outgoing = Denom::parse(&data.denom).unwrap();
        assert_eq!(
            outgoing.local_name(),
            "ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2"
        );
        let (denom, returns) = Denom::received(&packet, &data.denom).unwrap();
        assert!(returns);
        assert_eq!(denom.local_name(), "uatom");
    }

    #[test]
    fn preserves_unparsed_suffixes_and_checks_empty_bases() {
        let short = Denom::parse("transfer/channel-1").unwrap();
        assert!(short.trace.is_empty());
        assert_eq!(short.base, "transfer/channel-1");
        let empty = Denom::parse("transfer/channel-1/transfer/channel-2").unwrap();
        assert_eq!(empty.trace.len(), 2);
        assert!(empty.validate().is_err());
        let token = Denom::parse("transfer/channel-1/factory/a///b/").unwrap();
        assert_eq!(token.base, "factory/a///b/");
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
    fn finds_instructions_in_the_memo() {
        let has_one = |memo: &str| {
            let found = instruction(memo, "dest_callback");
            found.is_some_and(|value| matches!(value.kind, Kind::Object(_)))
        };
        let nested = |depth: usize, inner: &str| {
            format!(
                r#"{{"a":{}{},"dest_callback":{inner}}}"#,
                "[".repeat(depth),
                "]".repeat(depth)
            )
        };
        for memo in [
            "",
            "forward",
            "{",
            r#"{"note":"forward"}"#,
            r#"{"dest_callback":{}} x"#,
            r#"{"dest_callback":{},"a":1e400}"#,
            r#"{"dest_callback":{},"dest_callback":null}"#,
            r#"{"DEST_CALLBACK":{}}"#,
            &nested(10_000, "{}"),
        ] {
            assert!(!has_one(memo), "{memo}");
        }
        for memo in [
            r#"{"dest_callback":{}}"#,
            r#"{"dest_callback":null,"dest_callback":{},"a":"\ud800"}"#,
            &nested(9_999, "{}"),
        ] {
            assert!(has_one(memo), "{memo}");
        }
    }
}
