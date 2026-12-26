//! Tokens sent to other chains, and refunded if they were not received.

pub(crate) use celestia_proto::ibc::applications::transfer::v1::MsgTransfer;
use celestia_proto::ibc::applications::transfer::v1::MsgTransferResponse;
use x_ibc::channel::AckResponse;

use super::*;
use crate::ibc;

const CALLBACK: &str = "src_callback";
/// Stands for all that the sender has: 2^256 - 1.
const ENTIRE_BALANCE: &str =
    "115792089237316195423570985008687907853269984665640564039457584007913129639935";

/// The field that ibc-go v10 added to `MsgTransfer`.
#[derive(Clone, PartialEq, Message)]
struct Encoding {
    #[prost(string, tag = "9")]
    encoding: String,
}

/// Stops at a message that has it. Transactions cannot get here with one.
pub(crate) fn check_encoding(msg: &[u8]) -> Result<()> {
    match Encoding::decode(msg) {
        Ok(Encoding { encoding }) if encoding.is_empty() => Ok(()),
        _ => Err(unsupported("a transfer with another encoding")),
    }
}

/// `MsgTransfer.ValidateBasic`.
pub(crate) fn validate_message(msg: &MsgTransfer) -> Result<()> {
    x_ibc::host::port_identifier_validator(&msg.source_port)
        .map_err(|e| e.wrap(format!("invalid source port ID {}", msg.source_port)))?;
    x_ibc::host::channel_identifier_validator(&msg.source_channel)
        .map_err(|e| e.wrap(format!("invalid source channel ID {}", msg.source_channel)))?;
    let token = msg.token.clone().unwrap_or_default();
    let is_valid = Coin::from_proto(&token).is_ok_and(|coin| {
        coin.is_valid()
            && coin.amount.is_positive()
            && relay::validate_ibc_denom(&coin.denom).is_ok()
    });
    if !is_valid {
        return Err(errors::invalid_coins(format!(
            "{}{}",
            token.amount, token.denom
        )));
    }
    if msg.sender.trim().is_empty() {
        return Err(errors::invalid_address("missing sender address"));
    }
    if msg.receiver.trim().is_empty() {
        return Err(errors::invalid_address("missing recipient address"));
    }
    if msg.receiver.len() > relay::MAXIMUM_RECEIVER_LENGTH {
        return Err(errors::invalid_address("recipient address is too long"));
    }
    if msg.memo.len() > relay::MAXIMUM_MEMO_LENGTH {
        return Err(transfer_errors::invalid_memo("memo is too long"));
    }
    Ok(())
}

/// The message server's `Transfer`.
pub(crate) fn transfer(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    msg: &MsgTransfer,
) -> Result<MsgTransferResponse> {
    transfer_with(ctx, msg, send_packet, |ctx, data| {
        send_v2(ctx, router, msg, data)
    })
}

/// `transferV2Packet`, for a channel that does not exist. It fails unless that
/// names a client of IBC v2.
fn send_v2(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    msg: &MsgTransfer,
    data: Vec<u8>,
) -> Result<u64> {
    let (client, timeout) = (&msg.source_channel, msg.timeout_timestamp);
    crate::ibc_v2::send_transfer(ctx, router.contracts, client, timeout, data)
}

/// `Transfer` of the packet-forward middleware's keeper. Gaia copies the
/// keeper before it sets the middlewares for sent packets, so this one sends
/// without them.
pub(super) fn transfer_forwarded(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    msg: &MsgTransfer,
) -> Result<MsgTransferResponse> {
    let send =
        |ctx: &mut Context<'_>, packet, _: &PacketData| Ok(ibc::send_packet(ctx, packet)?.sequence);
    transfer_with(ctx, msg, send, |ctx, data| send_v2(ctx, router, msg, data))
}

fn transfer_with(
    ctx: &mut Context<'_>,
    msg: &MsgTransfer,
    send: fn(&mut Context<'_>, Packet, &PacketData) -> Result<u64>,
    send_v2: impl FnOnce(&mut Context<'_>, Vec<u8>) -> Result<u64>,
) -> Result<MsgTransferResponse> {
    if !x_transfer::get_params(ctx)?.send_enabled {
        return Err(transfer_errors::send_disabled(""));
    }
    let sender = sdk::address::acc_codec_to_bytes(&msg.sender)?;
    let mut coin = Coin::from_proto(&msg.token.clone().unwrap_or_default())?;
    if coin.amount.to_string() == ENTIRE_BALANCE {
        coin.amount = spendable(ctx, &sender, &coin.denom)?;
        if coin.amount.is_zero() {
            return Err(transfer_errors::invalid_amount(&format!(
                "empty spendable balance for {}",
                coin.denom
            )));
        }
    }
    let denom = Denom::of_local(ctx, &coin.denom)?;
    let data = PacketData {
        denom: denom.path(),
        amount: coin.amount.to_string(),
        sender: msg.sender.clone(),
        receiver: msg.receiver.clone(),
        memo: msg.memo.clone(),
    };
    validate(&data).map_err(|e| e.wrap("failed to validate ics20-1 packet data"))?;
    let channel = &msg.source_channel;
    if x_ibc::channel::get_channel(ctx, &msg.source_port, channel)?.is_none() {
        let sequence = send_v2(ctx, data_json(&data))?;
        return Ok(MsgTransferResponse { sequence });
    }

    take_tokens(ctx, channel, &denom, &coin, &sender)?;
    let packet = Packet {
        source_port: PORT.to_owned(),
        source_channel: channel.clone(),
        data: data_json(&data),
        timeout_height: Some(msg.timeout_height.unwrap_or_default()),
        timeout_timestamp: msg.timeout_timestamp,
        ..Packet::default()
    };
    let sequence = send(ctx, packet, &data)?;
    report_transfer(ctx, data);
    Ok(MsgTransferResponse { sequence })
}

/// `OnSendPacket` of IBC v2's middlewares and transfer module.
pub(crate) fn send_tokens_v2(ctx: &mut Context<'_>, packet: &Packet) -> Result<()> {
    let data = packet_data(packet, &[CALLBACK])?;
    let amount = validate(&data)?;
    crate::ratelimit::send_packet(ctx, packet, &data)?;
    if !is_client_id(&packet.source_channel) || !is_client_id(&packet.destination_channel) {
        let log = "client IDs must be in valid format: {string}-{number}: invalid packet";
        return Err(SdkError::new("channelv2", 2, log));
    }
    let sender = sdk::address::acc_codec_to_bytes(&data.sender)?;
    let denom = Denom::parse(&data.denom)?;
    if denom.base.contains('/') {
        return Err(transfer_errors::invalid_denom_for_transfer(&format!(
            "base denomination {} cannot contain slashes for IBC v2 packet",
            denom.base
        )));
    }
    let coin = relay::new_coin(&denom.local_name(), amount)?;
    take_tokens(ctx, &packet.source_channel, &denom, &coin, &sender)?;
    report_transfer(ctx, data);
    Ok(())
}

/// `EmitTransferEvent`.
fn report_transfer(ctx: &mut Context<'_>, data: PacketData) {
    ctx.events.emit_all([
        event(
            "ibc_transfer",
            [
                ("sender", data.sender),
                ("receiver", data.receiver),
                ("denom", data.denom),
                ("amount", data.amount),
                ("memo", data.memo),
            ],
        ),
        event("message", [("module", "transfer")]),
    ]);
}

/// `SpendableCoin`.
fn spendable(ctx: &mut Context<'_>, address: &[u8], denom: &str) -> Result<Int> {
    let balance = x_bank::get_balance(ctx, address, denom)?.amount;
    let locked = x_bank::locked_coins(ctx, address)?.amount_of(denom);
    let rest = balance.checked_sub(&locked).map_err(sdk::coins::math_err)?;
    if rest.is_negative() {
        return Err(sdk::error::go_panic(format!(
            "negative coin amount: {rest}"
        )));
    }
    Ok(rest)
}

/// The packet data's `GetBytes`, which leaves out an empty memo.
fn data_json(data: &PacketData) -> Vec<u8> {
    let mut fields = vec![
        ("denom", &data.denom),
        ("amount", &data.amount),
        ("sender", &data.sender),
        ("receiver", &data.receiver),
    ];
    if !data.memo.is_empty() {
        fields.push(("memo", &data.memo));
    }
    let fields = fields.into_iter();
    let fields = fields.map(|(name, value)| format!(r#""{name}":{}"#, escape_string(value)));
    let fields: Vec<String> = fields.collect();
    format!("{{{}}}", fields.join(",")).into_bytes()
}

/// `SendTransfer`: burns tokens that return to the chain they came from, and
/// keeps others in escrow.
fn take_tokens(
    ctx: &mut Context<'_>,
    channel: &str,
    denom: &Denom,
    coin: &Coin,
    sender: &[u8],
) -> Result<()> {
    if !x_transfer::get_params(ctx)?.send_enabled {
        return Err(transfer_errors::send_disabled(""));
    }
    if x_bank::is_blocked(sender) {
        return Err(errors::unauthorized(format!(
            "{} is not allowed to send funds",
            x_auth::bech32(sender)?
        )));
    }
    let coins = Coins(vec![coin.clone()]);
    x_bank::msgs::is_send_enabled_coins(ctx, &coins)
        .map_err(|e| transfer_errors::send_disabled(&e.log))?;
    if !denom.came_through(PORT, channel) {
        x_bank::send_coins(
            ctx,
            sender,
            &x_transfer::escrow_address(PORT, channel),
            &coins,
        )?;
        return relay::add_escrow(ctx, coin);
    }
    x_bank::send_from_account_to_module(ctx, sender, "transfer", &coins)?;
    x_bank::burn_coins(ctx, "transfer", &coins).map_err(|e| {
        sdk::error::go_panic(format!(
            "cannot burn coins after a successful send to a module account: {}",
            e.log
        ))
    })
}

/// Sends a packet through the callbacks and rate limit middlewares. The
/// packet-forward middleware, which is between them, does nothing.
fn send_packet(ctx: &mut Context<'_>, packet: Packet, data: &PacketData) -> Result<u64> {
    let packet = ibc::send_packet(ctx, packet)?;
    crate::ratelimit::send_packet(ctx, &packet, data)?;
    // As it is sent, so that a memo that Go could read differently stops.
    let data = packet_data(&packet, &[])?;
    callbacks::send_packet(ctx, &packet, &data)?;
    Ok(packet.sequence)
}

/// The middlewares' and the transfer module's `OnAcknowledgementPacket`.
pub(crate) fn acknowledge_packet(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    packet: &Packet,
    acknowledgement: &[u8],
    relayer: &str,
) -> Result<()> {
    let ack = x_ibc::channel::decode_acknowledgement(acknowledgement).map_err(|e| {
        sdk::error::sdk::unknown_request(format!(
            "cannot unmarshal ICS-20 transfer packet acknowledgement: {e}"
        ))
    })?;
    let data = packet_data(packet, &[])?;
    let error = match &ack {
        AckResponse::Result(result) if !result.is_empty() => None,
        AckResponse::Error(error) => Some(error),
        AckResponse::Result(_) | AckResponse::Empty => {
            return Err(x_ibc::errors::channel::invalid_acknowledgement(
                "acknowledgement result cannot be empty",
            ));
        }
    };
    crate::ratelimit::settle_sent_packet(ctx, packet, &data, error.is_none())?;
    if forward::acknowledge_packet(ctx, packet, &data, &ack)? {
        return Ok(());
    }

    let amount = validate(&data).map_err(|e| e.wrap("invalid packet data"))?;
    if error.is_some() {
        refund(ctx, packet, &data, amount)?;
    }
    let outcome = match &ack {
        AckResponse::Result(result) => {
            let result = String::from_utf8(result.clone());
            let result = result.map_err(|_| unsupported("a binary acknowledgement"))?;
            ("success", result)
        }
        AckResponse::Error(error) => ("error", error.clone()),
        AckResponse::Empty => ("error", String::new()),
    };
    let parties = data.clone();
    ctx.events.emit_all([
        event(
            "fungible_token_packet",
            [
                ("sender", parties.sender),
                ("receiver", parties.receiver),
                ("denom", parties.denom),
                ("amount", parties.amount),
                ("memo", parties.memo),
                ("acknowledgement", relay::ack_text(&ack)),
            ],
        ),
        event("message", [("module", "transfer")]),
        event("fungible_token_packet", [outcome]),
    ]);
    callbacks::settle_packet(ctx, router, packet, &data, Some(acknowledgement), relayer)
}

/// The middlewares' and the transfer module's `OnTimeoutPacket`.
pub(crate) fn time_out_packet(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    packet: &Packet,
    relayer: &str,
) -> Result<()> {
    let data = packet_data(packet, &[])?;
    crate::ratelimit::settle_sent_packet(ctx, packet, &data, false)?;
    forward::time_out_packet(ctx, router, packet, &data, relayer)
}

/// The same for a packet of IBC v2, which is not forwarded. The callbacks
/// middleware finds nothing to call, without reading a channel.
pub(crate) fn time_out_packet_v2(ctx: &mut Context<'_>, packet: &Packet) -> Result<()> {
    let data = packet_data(packet, &[CALLBACK])?;
    validate(&data).map_err(|e| e.wrap("invalid packet data"))?;
    crate::ratelimit::settle_sent_packet(ctx, packet, &data, false)?;
    refund_and_report(ctx, packet, &data)
}

/// `OnTimeoutPacket` of the transfer module and the callbacks middleware.
pub(super) fn refund_timed_out(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    packet: &Packet,
    data: &PacketData,
    relayer: &str,
) -> Result<()> {
    refund_and_report(ctx, packet, data)?;
    callbacks::settle_packet(ctx, router, packet, data, None, relayer)
}

fn refund_and_report(ctx: &mut Context<'_>, packet: &Packet, data: &PacketData) -> Result<()> {
    let amount = validate(data).map_err(|e| e.wrap("invalid packet data"))?;
    refund(ctx, packet, data, amount)?;
    let token = format!(
        r#"{{"denom":{},"amount":{}}}"#,
        Denom::parse(&data.denom)?.json(),
        escape_string(&data.amount)
    );
    ctx.events.emit_all([
        event(
            "timeout",
            [
                ("receiver", data.sender.clone()),
                ("refund_tokens", token),
                ("memo", data.memo.clone()),
            ],
        ),
        event("message", [("module", "transfer")]),
    ]);
    Ok(())
}

/// `refundPacketTokens`.
fn refund(ctx: &mut Context<'_>, packet: &Packet, data: &PacketData, amount: Int) -> Result<()> {
    let sender = sdk::address::acc_codec_to_bytes(&data.sender)?;
    if x_bank::is_blocked(&sender) {
        return Err(errors::unauthorized(format!(
            "{} is not allowed to receive funds",
            data.sender
        )));
    }
    let (port, channel) = (&packet.source_port, &packet.source_channel);
    let denom = Denom::parse(&data.denom)?;
    let coin = relay::new_coin(&denom.local_name(), amount)?;
    if denom.came_through(port, channel) {
        mint(ctx, &coin, &sender)
    } else {
        release(ctx, port, channel, &coin, &sender)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use celestia_proto::cosmos::bank::v1beta1::Params as BankParams;
    use celestia_proto::cosmos::base::v1beta1::Coin as ProtoCoin;
    use celestia_proto::ibc::applications::transfer::v1::Params;
    use sdk::store::{Kind, MultiStore};
    use sdk::{ExecMode, Header};

    use super::*;

    const SENDER: [u8; 20] = [1; 20];

    fn stores() -> MultiStore {
        crate::configure_shared_crates().unwrap();
        sdk::version::set_app_version(12);
        let mut stores = MultiStore::new();
        for store in [x_auth::STORE_KEY, x_bank::STORE_KEY, x_transfer::STORE_KEY] {
            stores.mount(store, Kind::Iavl).unwrap();
        }
        stores
    }

    /// A chain on which the sender has 100 of a token.
    fn context<'a>(stores: &'a mut MultiStore, coin: &Coin) -> Context<'a> {
        let mut ctx = Context::new(stores, Header::default(), ExecMode::Finalize);
        let enabled = Params {
            send_enabled: true,
            receive_enabled: true,
        };
        x_transfer::set_params(&mut ctx, &enabled).unwrap();
        let bank = BankParams {
            default_send_enabled: true,
            ..BankParams::default()
        };
        x_bank::set_params(&mut ctx, bank).unwrap();
        x_bank::set_balance(&mut ctx, &SENDER, coin).unwrap();
        x_bank::set_supply(&mut ctx, coin).unwrap();
        ctx
    }

    fn balance(ctx: &mut Context<'_>, address: &[u8], coin: &Coin) -> String {
        let coin = x_bank::get_balance(ctx, address, &coin.denom).unwrap();
        coin.amount.to_string()
    }

    fn data(denom: &Denom) -> PacketData {
        PacketData {
            denom: denom.path(),
            amount: "40".into(),
            sender: x_auth::bech32(&SENDER).unwrap(),
            receiver: "osmo1receiver".into(),
            memo: String::new(),
        }
    }

    fn packet() -> Packet {
        Packet {
            source_port: PORT.into(),
            source_channel: "channel-141".into(),
            ..Packet::default()
        }
    }

    #[test]
    fn keeps_tokens_in_escrow_until_refunded() {
        let stores = &mut stores();
        let coin = Coin::new("uatom", 100);
        let ctx = &mut context(stores, &coin);
        let denom = Denom::of_local(ctx, "uatom").unwrap();
        let escrow = x_transfer::escrow_address(PORT, "channel-141");

        let sent = Coin::new("uatom", 40);
        take_tokens(ctx, "channel-141", &denom, &sent, &SENDER).unwrap();
        assert_eq!(balance(ctx, &SENDER, &coin), "60");
        assert_eq!(balance(ctx, &escrow, &coin), "40");
        let total = x_transfer::get_total_escrow_for_denom(ctx, "uatom").unwrap();
        assert_eq!(total.amount, "40");

        refund(ctx, &packet(), &data(&denom), Int::from_u64(40)).unwrap();
        assert_eq!(balance(ctx, &SENDER, &coin), "100");
        let total = x_transfer::get_total_escrow_for_denom(ctx, "uatom").unwrap();
        assert_eq!(total.amount, "0");
    }

    #[test]
    fn burns_returning_tokens_until_refunded() {
        let denom = Denom::parse("transfer/channel-141/uosmo").unwrap();
        let name = denom.local_name();
        let stores = &mut stores();
        let coin = Coin::new(&name, 100);
        let ctx = &mut context(stores, &coin);
        let key = [&[DENOM_KEY], &denom.hash()[..]].concat();
        assert!(Denom::of_local(ctx, &name).is_err());
        ctx.set(x_transfer::STORE_KEY, key, denom.encode_to_vec())
            .unwrap();
        assert_eq!(Denom::of_local(ctx, &name).unwrap(), denom);

        let sent = Coin::new(&name, 40);
        take_tokens(ctx, "channel-141", &denom, &sent, &SENDER).unwrap();
        assert_eq!(balance(ctx, &SENDER, &coin), "60");
        let supply = x_bank::get_supply(ctx, &name).unwrap();
        assert_eq!(supply.amount, Int::from_u64(60));

        refund(ctx, &packet(), &data(&denom), Int::from_u64(40)).unwrap();
        assert_eq!(balance(ctx, &SENDER, &coin), "100");
        let supply = x_bank::get_supply(ctx, &name).unwrap();
        assert_eq!(supply.amount, Int::from_u64(100));
    }

    #[test]
    fn writes_packet_data_as_go_does() {
        let mut data = PacketData {
            denom: "uatom".into(),
            amount: "1".into(),
            sender: "a".into(),
            receiver: "b".into(),
            memo: String::new(),
        };
        let json = |data: &PacketData| String::from_utf8(data_json(data)).unwrap();
        let start = r#"{"denom":"uatom","amount":"1","sender":"a","receiver":"b""#;
        assert_eq!(json(&data), format!("{start}}}"));
        data.memo = r#"<"&">"#.into();
        let memo = r#","memo":"\u003c\"\u0026\"\u003e"}"#;
        assert_eq!(json(&data), format!("{start}{memo}"));
    }

    #[test]
    fn validates_messages() {
        let valid = MsgTransfer {
            source_port: PORT.into(),
            source_channel: "channel-141".into(),
            token: Some(ProtoCoin {
                denom: "uatom".into(),
                amount: "1".into(),
            }),
            sender: "a".into(),
            receiver: "b".into(),
            ..MsgTransfer::default()
        };
        validate_message(&valid).unwrap();
        let code = |change: fn(&mut MsgTransfer)| {
            let mut message = valid.clone();
            change(&mut message);
            let error = validate_message(&message).unwrap_err();
            (error.codespace, error.code)
        };
        assert_eq!(code(|m| m.token = None), ("ibc", 6));
        assert_eq!(
            code(|m| m.token.as_mut().unwrap().amount = "0".into()),
            ("ibc", 6)
        );
        assert_eq!(
            code(|m| m.token.as_mut().unwrap().denom = "ibc/1".into()),
            ("ibc", 6)
        );
        assert_eq!(code(|m| m.receiver = " ".into()), ("ibc", 5));
        assert_eq!(code(|m| m.memo = "x".repeat(32_769)), ("transfer", 11));
    }
}
