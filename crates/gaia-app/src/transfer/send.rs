//! Tokens sent to other chains, and refunded if they were not received.

use celestia_proto::cosmos::base::v1beta1::Coin as RawCoin;
use celestia_proto::ibc::applications::transfer;
use celestia_proto::ibc::applications::transfer::v1::MsgTransferResponse;
use celestia_proto::ibc::core::client::v1::Height;
use cosmos_sdk_ibc::transfer::{DestinationError, SendAmount, validate_destination};
use prost::Name;

use super::*;
use crate::ibc_v2::{MsgSendPacket, Payload};
use crate::wasm::Contracts;
use crate::{ibc, ibc_v2};

/// v8's has no `encoding`.
#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgTransfer {
    #[prost(string, tag = "1")]
    pub(crate) source_port: String,
    #[prost(string, tag = "2")]
    pub(crate) source_channel: String,
    #[prost(message, optional, tag = "3")]
    pub(crate) token: Option<RawCoin>,
    #[prost(string, tag = "4")]
    pub(crate) sender: String,
    #[prost(string, tag = "5")]
    pub(crate) receiver: String,
    #[prost(message, optional, tag = "6")]
    pub(crate) timeout_height: Option<Height>,
    #[prost(uint64, tag = "7")]
    pub(crate) timeout_timestamp: u64,
    #[prost(string, tag = "8")]
    pub(crate) memo: String,
    /// Only for IBC v2.
    #[prost(string, tag = "9")]
    pub(crate) encoding: String,
}

impl Name for MsgTransfer {
    const PACKAGE: &'static str = "ibc.applications.transfer.v1";
    const NAME: &'static str = "MsgTransfer";
}

impl From<transfer::v1::MsgTransfer> for MsgTransfer {
    fn from(msg: transfer::v1::MsgTransfer) -> Self {
        Self {
            source_port: msg.source_port,
            source_channel: msg.source_channel,
            token: msg.token,
            sender: msg.sender,
            receiver: msg.receiver,
            timeout_height: msg.timeout_height,
            timeout_timestamp: msg.timeout_timestamp,
            memo: msg.memo,
            encoding: String::new(),
        }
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
    validate_destination(
        &gostr::to_go_bytes(&msg.receiver),
        &gostr::to_go_bytes(&msg.memo),
    )
    .map_err(|err| match err {
        DestinationError::MissingReceiver | DestinationError::ReceiverTooLong => {
            errors::invalid_address(err.to_string())
        }
        DestinationError::MemoTooLong => transfer_errors::invalid_memo(&err.to_string()),
    })
}

/// The message server's `Transfer`.
pub(crate) fn transfer(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    msg: &MsgTransfer,
) -> Result<MsgTransferResponse> {
    transfer_with(ctx, router.contracts, msg, send_packet, |ctx, data| {
        send_v2(ctx, router, msg, data)
    })
}

/// `transferV2Packet`, for a channel that does not exist. It fails unless that
/// names a client of IBC v2.
fn send_v2(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    msg: &MsgTransfer,
    data: &PacketData,
) -> Result<u64> {
    let encoding = match msg.encoding.as_str() {
        "" => encoding::JSON,
        other => other,
    };
    let data = encoding::encode(data, encoding)?;
    let msg = MsgSendPacket {
        source_client: msg.source_channel.clone(),
        timeout_timestamp: msg.timeout_timestamp,
        payloads: vec![Payload {
            source_port: PORT.into(),
            destination_port: PORT.into(),
            version: VERSION.into(),
            encoding: encoding.into(),
            value: data,
        }],
        signer: msg.sender.clone(),
    };
    ibc_v2::validate_send(&msg)?;
    Ok(ibc_v2::send_packet(ctx, router.contracts, &msg)?.sequence)
}

/// `Transfer` of the packet-forward middleware's keeper. Gaia copies the
/// keeper before it sets the middlewares for sent packets, so this one sends
/// without them.
pub(super) fn transfer_forwarded(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    msg: &MsgTransfer,
) -> Result<MsgTransferResponse> {
    let send = |ctx: &mut Context<'_>, contracts: &Contracts, packet, _: &PacketData| {
        Ok(ibc::send_packet(ctx, contracts, packet)?.sequence)
    };
    transfer_with(ctx, router.contracts, msg, send, |ctx, data| {
        send_v2(ctx, router, msg, data)
    })
}

fn transfer_with(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgTransfer,
    send: fn(&mut Context<'_>, &Contracts, Packet, &PacketData) -> Result<u64>,
    send_v2: impl FnOnce(&mut Context<'_>, &PacketData) -> Result<u64>,
) -> Result<MsgTransferResponse> {
    if !x_transfer::get_params(ctx)?.send_enabled {
        return Err(transfer_errors::send_disabled(""));
    }
    let sender = sdk::address::acc_codec_to_bytes(&msg.sender)?;
    let coin = Coin::from_proto(&msg.token.clone().unwrap_or_default())?;
    let coin = resolve_coin(ctx, &sender, coin)?;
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
        let sequence = send_v2(ctx, &data)?;
        return Ok(MsgTransferResponse { sequence });
    }

    take_tokens(ctx, channel, &denom, coin.amount, &sender)?;
    let packet = Packet {
        source_port: PORT.to_owned(),
        source_channel: channel.clone(),
        data: data_json(&data),
        timeout_height: Some(msg.timeout_height.unwrap_or_default()),
        timeout_timestamp: msg.timeout_timestamp,
        ..Packet::default()
    };
    let sequence = send(ctx, contracts, packet, &data)?;
    report_transfer(ctx, data);
    Ok(MsgTransferResponse { sequence })
}

/// `EmitTransferEvent`.
pub(super) fn report_transfer(ctx: &mut Context<'_>, data: PacketData) {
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

// Resolve the limit before building either packet format. Fixed amounts
// still go through the bank's usual spend checks at debit time.
fn resolve_coin(ctx: &mut Context<'_>, sender: &[u8], mut coin: Coin) -> Result<Coin> {
    if crate::ibc::HOST.send_amount(&coin.amount.to_string()) == SendAmount::SpendableBalance {
        coin.amount = x_bank::spendable_coin(ctx, sender, &coin.denom)?.amount;
        if coin.amount.is_zero() {
            return Err(transfer_errors::invalid_amount(&format!(
                "empty spendable balance for {}",
                coin.denom
            )));
        }
    }
    Ok(coin)
}

/// The packet data's `GetBytes`, which leaves out an empty memo.
pub(super) fn data_json(data: &PacketData) -> Vec<u8> {
    crate::ibc::HOST.packet_bytes(&cosmos_sdk_ibc::transfer::PacketData {
        denom: &gostr::to_go_bytes(&data.denom),
        amount: &gostr::to_go_bytes(&data.amount),
        sender: &gostr::to_go_bytes(&data.sender),
        receiver: &gostr::to_go_bytes(&data.receiver),
        memo: &gostr::to_go_bytes(&data.memo),
    })
}

/// `SendTransfer`: burns tokens that return to the chain they came from, and
/// keeps others in escrow.
pub(super) fn take_tokens(
    ctx: &mut Context<'_>,
    channel: &str,
    denom: &Denom,
    amount: Int,
    sender: &[u8],
) -> Result<()> {
    if !x_transfer::get_params(ctx)?.send_enabled {
        return Err(transfer_errors::send_disabled(""));
    }
    let coin = crate::ibc::HOST.check_send(
        ctx,
        |ctx| {
            let coin = relay::new_coin(&denom.local_name(), amount)?;
            let coins = Coins(vec![coin.clone()]);
            x_bank::msgs::is_send_enabled_coins(ctx, &coins)
                .map_err(|e| transfer_errors::send_disabled(&e.log))?;
            Ok(coin)
        },
        |_| {
            if is_blocked(sender) {
                return Err(errors::unauthorized(format!(
                    "{} is not allowed to send funds",
                    x_auth::bech32(sender)?
                )));
            }
            Ok(())
        },
    )?;
    let first = denom
        .trace
        .first()
        .map(|hop| (hop.port_id.as_str(), hop.channel_id.as_str()));
    let action = relay::SendAction::from_v10_hop(PORT, channel, first);
    relay::take_tokens(ctx, sender, &coin, action)
}

/// Sends a packet through the callbacks and rate limit middlewares. The
/// packet-forward middleware, which is between them, does nothing.
fn send_packet(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    packet: Packet,
    data: &PacketData,
) -> Result<u64> {
    let packet = ibc::send_packet(ctx, contracts, packet)?;
    crate::ratelimit::send_packet(ctx, &packet, data)?;
    // As it is sent, so that a memo that Go could read differently stops.
    let data = packet_data(&packet)?;
    callbacks::send_packet(ctx, callbacks::Path::Channels, &packet, &data)?;
    Ok(packet.sequence)
}

/// `CheckAcknowledementSucceeded`, for the acknowledgement of a channel's packet.
pub(super) fn decode_acknowledgement(bytes: &[u8]) -> Result<AckResponse> {
    let ack = x_ibc::channel::decode_acknowledgement(bytes).map_err(|e| {
        sdk::error::sdk::unknown_request(format!(
            "cannot unmarshal ICS-20 transfer packet acknowledgement: {e}"
        ))
    })?;
    match &ack {
        AckResponse::Error(_) => Ok(ack),
        AckResponse::Result(result) if !result.is_empty() => Ok(ack),
        AckResponse::Result(_) => Err(x_ibc::errors::channel::invalid_acknowledgement(
            "acknowledgement result cannot be empty",
        )),
        AckResponse::Empty => Err(x_ibc::errors::channel::invalid_acknowledgement(
            "unsupported acknowledgement response field type <nil>",
        )),
    }
}

/// The middlewares' and the transfer module's `OnAcknowledgementPacket`.
pub(crate) fn acknowledge_packet(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    packet: &Packet,
    acknowledgement: &[u8],
    relayer: &str,
) -> Result<()> {
    let ack = decode_acknowledgement(acknowledgement)?;
    let data = packet_data(packet)?;
    let is_success = matches!(ack, AckResponse::Result(_));
    crate::ratelimit::settle_sent_packet(ctx, packet, &data, is_success)?;
    if forward::acknowledge_packet(ctx, packet, &data, &ack)? {
        return Ok(());
    }

    let amount = validate(&data).map_err(|e| e.wrap("invalid packet data"))?;
    if !is_success {
        refund(ctx, packet, &data, amount)?;
    }
    report_acknowledged(ctx, &data, &ack);
    let path = callbacks::Path::Channels;
    let acknowledgement = Some(acknowledgement);
    callbacks::settle_packet(ctx, router, path, packet, &data, acknowledgement, relayer)
}

/// `EmitOnAcknowledgementPacketEvent`.
pub(super) fn report_acknowledged(ctx: &mut Context<'_>, data: &PacketData, ack: &AckResponse) {
    let outcome = match ack {
        AckResponse::Result(result) => ("success", gostr::from_go_vec(result.clone())),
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
                ("acknowledgement", relay::ack_text(ack)),
            ],
        ),
        event("message", [("module", "transfer")]),
        event("fungible_token_packet", [outcome]),
    ]);
}

/// The middlewares' and the transfer module's `OnTimeoutPacket`.
pub(crate) fn time_out_packet(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    packet: &Packet,
    relayer: &str,
) -> Result<()> {
    let data = packet_data(packet)?;
    crate::ratelimit::settle_sent_packet(ctx, packet, &data, false)?;
    forward::time_out_packet(ctx, router, packet, &data, relayer)
}

/// `OnTimeoutPacket` of the transfer module and the callbacks middleware.
pub(super) fn refund_timed_out(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    packet: &Packet,
    data: &PacketData,
    relayer: &str,
) -> Result<()> {
    let amount = validate(data).map_err(|e| e.wrap("invalid packet data"))?;
    refund_and_report(ctx, packet, data, amount)?;
    callbacks::settle_packet(
        ctx,
        router,
        callbacks::Path::Channels,
        packet,
        data,
        None,
        relayer,
    )
}

pub(super) fn refund_and_report(
    ctx: &mut Context<'_>,
    packet: &Packet,
    data: &PacketData,
    amount: Int,
) -> Result<()> {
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
pub(super) fn refund(
    ctx: &mut Context<'_>,
    packet: &Packet,
    data: &PacketData,
    amount: Int,
) -> Result<()> {
    let sender = sdk::address::acc_codec_to_bytes(&data.sender)?;
    let (port, channel) = (&packet.source_port, &packet.source_channel);
    let local = crate::ibc::HOST.refund_denom((port, channel), &data.denom);
    let credit = Credit {
        host: crate::ibc::HOST,
        flow: Flow::Refund,
        action: local.action,
    };
    if relay::credit_blocked(credit, &sender) {
        return Err(errors::unauthorized(format!(
            "{} is not allowed to receive funds",
            data.sender
        )));
    }
    let denom = Denom::from_trace(local.trace());
    let coin = relay::new_coin(&denom.local_name(), amount)?;
    relay::credit_tokens(ctx, credit, (port, channel), &sender, &data.sender, &coin)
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
    fn full_transfer_respects_vesting_while_exact_amounts_stay_literal() {
        use celestia_proto::cosmos::auth::v1beta1::BaseAccount;
        use celestia_proto::cosmos::vesting::v1beta1::{BaseVestingAccount, DelayedVestingAccount};

        let mut state = stores();
        let ctx = &mut context(&mut state, &Coin::new("uatom", 100));
        let base = BaseAccount {
            address: x_auth::bech32(&SENDER).unwrap(),
            ..Default::default()
        };
        let lock = |amount| {
            x_auth::Account::DelayedVesting(DelayedVestingAccount {
                base_vesting_account: Some(BaseVestingAccount {
                    base_account: Some(base.clone()),
                    end_time: i64::MAX,
                    original_vesting: vec![Coin::new("uatom", amount).to_proto()],
                    ..Default::default()
                }),
            })
        };
        let mut all = Coin::new("uatom", 1);
        all.amount = Int::parse(
            "115792089237316195423570985008687907853269984665640564039457584007913129639935",
        )
        .unwrap();
        x_auth::set_account(ctx, &lock(17)).unwrap();
        assert_eq!(
            resolve_coin(ctx, &SENDER, all.clone()).unwrap().amount,
            Int::from_u64(83)
        );
        x_auth::set_account(ctx, &lock(100)).unwrap();
        let err = resolve_coin(ctx, &SENDER, all.clone()).unwrap_err();
        assert!(
            err.to_string()
                .contains("empty spendable balance for uatom"),
            "{err}"
        );
        x_auth::set_account(ctx, &lock(101)).unwrap();
        let error = sdk::error::recover(|| resolve_coin(ctx, &SENDER, all)).unwrap_err();
        assert!(error.is_panic());
        assert_eq!(error.log, "negative coin amount");
        let exact = Coin::new("uatom", 7);
        assert_eq!(resolve_coin(ctx, &SENDER, exact.clone()).unwrap(), exact);
    }

    #[test]
    fn transfer_module_can_receive_credits() {
        crate::configure_shared_crates().unwrap();
        sdk::version::set_app_version(12);
        let transfer = x_auth::module_address(x_transfer::MODULE_NAME);
        assert!(x_bank::is_blocked(&transfer));
        let credit = Credit {
            host: crate::ibc::HOST,
            flow: Flow::Receipt,
            action: ReceiveAction::Mint,
        };
        assert!(!relay::credit_blocked(credit, &transfer));
    }

    // Inject an ordinary keeper error on the recipient's balance read. An
    // arithmetic panic would bypass Go's receiver-specific wrapping.
    fn fail_recipient_read(ctx: &mut Context<'_>, recipient: &[u8], denom: &str) {
        ctx.set(
            x_bank::STORE_KEY,
            x_bank::balance_key(recipient, denom),
            vec![0xff],
        )
        .unwrap();
    }

    fn maximum_balance(denom: &str) -> Coin {
        let max = Int::parse(
            "115792089237316195423570985008687907853269984665640564039457584007913129639935",
        )
        .unwrap();
        Coin::with_amount(denom, max)
    }

    #[test]
    fn receipt_send_error_preserves_the_original_receiver_text() {
        let stores = &mut stores();
        let coin = Coin::new("uatom", 100);
        let ctx = &mut context(stores, &coin);
        let recipient = [2; 20];
        let receiver_text = x_auth::bech32(&recipient).unwrap().to_uppercase();
        fail_recipient_read(ctx, &recipient, "ibc/ABC");
        let credit = Credit {
            host: crate::ibc::HOST,
            flow: Flow::Receipt,
            action: ReceiveAction::Mint,
        };
        let error = relay::credit_tokens(
            ctx,
            credit,
            (PORT, "channel-141"),
            &recipient,
            &receiver_text,
            &Coin::new("ibc/ABC", 1),
        )
        .unwrap_err();
        assert!(error.log.contains(&receiver_text), "{}", error.log);
        assert!(
            error.log.contains("failed to send coins to receiver"),
            "{}",
            error.log
        );
    }

    // The v10 keeper checks the sender before trying the bank.
    #[test]
    fn blocked_sender_precedes_disabled_bank_sends() {
        let stores = &mut stores();
        let ctx = &mut context(stores, &Coin::new("uatom", 100));
        let denom = Denom::of_local(ctx, "uatom").unwrap();
        let collector = x_auth::module_address(x_auth::FEE_COLLECTOR);
        x_bank::set_params(
            ctx,
            BankParams {
                default_send_enabled: false,
                ..BankParams::default()
            },
        )
        .unwrap();
        let error =
            take_tokens(ctx, "channel-141", &denom, Int::from_u64(7), &collector).unwrap_err();
        assert!(
            error.log.contains("is not allowed to send funds"),
            "{error}"
        );
        let error = take_tokens(ctx, "channel-141", &denom, Int::from_u64(7), &SENDER).unwrap_err();
        assert!(error.log.contains("disabled"), "{error}");
    }

    #[test]
    fn keeps_tokens_in_escrow_until_refunded() {
        let stores = &mut stores();
        let coin = Coin::new("uatom", 100);
        let ctx = &mut context(stores, &coin);
        let denom = Denom::of_local(ctx, "uatom").unwrap();
        let escrow = x_transfer::escrow_address(PORT, "channel-141");

        let sent = Coin::new("uatom", 40);
        take_tokens(ctx, "channel-141", &denom, sent.amount.clone(), &SENDER).unwrap();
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
    fn outgoing_opaque_base_uses_the_stored_trace() {
        // The v10 keeper sees an empty trace on an unprefixed bank name,
        // even when the base looks like a path through this very channel.
        let name = "transfer/channel-141/uatom";
        let stores = &mut stores();
        let coin = Coin::new(name, 100);
        let ctx = &mut context(stores, &coin);
        let denom = Denom::of_local(ctx, name).unwrap();
        assert!(denom.trace.is_empty());
        take_tokens(ctx, "channel-141", &denom, Int::from_u64(40), &SENDER).unwrap();
        let escrow = x_transfer::escrow_address(PORT, "channel-141");
        assert_eq!(balance(ctx, &escrow, &coin), "40");
        assert_eq!(balance(ctx, &SENDER, &coin), "60");
        let total = x_transfer::get_total_escrow_for_denom(ctx, name).unwrap();
        assert_eq!(total.amount, "40");
        let supply = x_bank::get_supply(ctx, name).unwrap();
        assert_eq!(supply.amount, Int::from_u64(100));
    }

    #[test]
    fn refund_keeps_the_full_voucher_trace_on_another_channel() {
        let denom = Denom::parse("transfer/channel-5/transfer/channel-141/uatom").unwrap();
        let name = denom.local_name();
        let stores = &mut stores();
        let coin = Coin::new(&name, 100);
        let ctx = &mut context(stores, &coin);
        let escrow = x_transfer::escrow_address(PORT, "channel-141");
        take_tokens(ctx, "channel-141", &denom, Int::from_u64(40), &SENDER).unwrap();
        assert_eq!(balance(ctx, &escrow, &coin), "40");
        refund(ctx, &packet(), &data(&denom), Int::from_u64(40)).unwrap();
        assert_eq!(balance(ctx, &SENDER, &coin), "100");
        assert_eq!(balance(ctx, &escrow, &coin), "0");
        let total = x_transfer::get_total_escrow_for_denom(ctx, &name).unwrap();
        assert_eq!(total.amount, "0");
        let supply = x_bank::get_supply(ctx, &name).unwrap();
        assert_eq!(supply.amount, Int::from_u64(100));
    }

    #[test]
    fn failed_minted_refund_send_preserves_go_panic_behavior() {
        let denom = Denom::parse("transfer/channel-141/uosmo").unwrap();
        let name = denom.local_name();
        let stores = &mut stores();
        let coin = Coin::new(&name, 100);
        let ctx = &mut context(stores, &coin);
        fail_recipient_read(ctx, &SENDER, &name);
        let mut packet_data = data(&denom);
        packet_data.sender = x_auth::bech32(&SENDER).unwrap();
        let error = refund(ctx, &packet(), &packet_data, Int::from_u64(40)).unwrap_err();
        assert!(error.is_panic());
        assert!(
            error
                .log
                .contains("unable to send coins from module to account")
        );
    }

    #[test]
    fn minted_refund_does_not_rewrap_a_bank_panic() {
        let denom = Denom::parse("transfer/channel-141/uosmo").unwrap();
        let name = denom.local_name();
        let stores = &mut stores();
        let ctx = &mut context(stores, &Coin::new(&name, 100));
        x_bank::set_balance(ctx, &SENDER, &maximum_balance(&name)).unwrap();
        let error =
            sdk::error::recover(|| refund(ctx, &packet(), &data(&denom), Int::from_u64(40)))
                .unwrap_err();
        assert!(error.is_panic());
        assert_eq!(error.log, "integer overflow");
    }

    #[test]
    fn burns_returning_tokens_until_refunded() {
        let denom = Denom::parse("transfer/channel-141/uosmo").unwrap();
        let name = denom.local_name();
        let stores = &mut stores();
        let coin = Coin::new(&name, 100);
        let ctx = &mut context(stores, &coin);
        let key = crate::ibc::HOST.denom_key(&denom.hash());
        assert!(Denom::of_local(ctx, &name).is_err());
        ctx.set(x_transfer::STORE_KEY, key, denom.stored()).unwrap();
        assert_eq!(Denom::of_local(ctx, &name).unwrap(), denom);

        let sent = Coin::new(&name, 40);
        take_tokens(ctx, "channel-141", &denom, sent.amount.clone(), &SENDER).unwrap();
        assert_eq!(balance(ctx, &SENDER, &coin), "60");
        let supply = x_bank::get_supply(ctx, &name).unwrap();
        assert_eq!(supply.amount, Int::from_u64(60));

        refund(ctx, &packet(), &data(&denom), Int::from_u64(40)).unwrap();
        assert_eq!(balance(ctx, &SENDER, &coin), "100");
        let supply = x_bank::get_supply(ctx, &name).unwrap();
        assert_eq!(supply.amount, Int::from_u64(100));
    }

    #[test]
    fn acknowledgement_codec_reports_offsets_before_v10_validation() {
        let invalid = decode_acknowledgement(br#"{"result":"A Q=="}"#).unwrap_err();
        assert!(
            invalid.log.contains("illegal base64 data at input byte 1"),
            "{}",
            invalid.log
        );
        let empty = decode_acknowledgement(br#"{"result":null}"#).unwrap_err();
        assert!(empty.log.contains("acknowledgement result cannot be empty"));
        let result = decode_acknowledgement(br#"{"result":"AR=="}"#).unwrap();
        assert_eq!(result, AckResponse::Result(vec![1]));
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
        // The string adapter expands invalid Go bytes in memory. Count
        // the wire bytes even when both fields are exactly at the limit.
        let mut limit = valid.clone();
        limit.receiver = gostr::from_go_bytes(&[0xff; 2048]).into_owned();
        limit.memo = gostr::from_go_bytes(&vec![0xff; 32_768]).into_owned();
        validate_message(&limit).unwrap();
        limit.memo.push('m');
        let memo_error = validate_message(&limit).unwrap_err();
        assert_eq!(memo_error.code, 11);
        limit.receiver.push('r');
        let receiver_error = validate_message(&limit).unwrap_err();
        assert_eq!(receiver_error.code, 5);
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
