//! ibc-go's callbacks middleware: calls the contract that the memo of a transfer,
//! or of an interchain account's packet, names when the packet is sent,
//! acknowledged, timed out or received.

use gojson::Kind;
use kvstore::GasMeter;
use kvstore::unwind::{self, Unwind};

use super::*;
use crate::wasm;

/// `MaxIBCCallbackGas`.
const MAX_GAS: u64 = 10_000_000;

fn error(code: u32, description: &str) -> SdkError {
    SdkError::new("ibccallbacks", code, description)
}

fn invalid_data() -> SdkError {
    error(8, "invalid callback data")
}

/// `CallbackData`.
#[derive(Debug, PartialEq)]
struct Callback {
    address: String,
    /// What it may use.
    gas_limit: u64,
    /// What it may use if the transaction has that much left.
    full_gas_limit: u64,
}

/// `GetCallbackData`. `None` if the memo does not ask for a callback.
fn find(memo: &str, key: &str, gas_left: u64) -> Result<Option<Callback>> {
    let memo = memo_value(memo);
    let found = memo.as_ref().and_then(|value| value.map_field(key));
    let Some(Kind::Object(callback)) = found.map(|value| &value.kind) else {
        return Ok(None);
    };
    let get = |key| {
        let found = callback.iter().rev().find(|(name, _)| name == key);
        found.map(|(_, value)| &value.kind)
    };
    let address = match get("address") {
        Some(Kind::String(address)) if !address.trim().is_empty() => address.clone(),
        _ => return Err(invalid_data()),
    };
    let mut full_gas_limit = match get("gas_limit") {
        None => 0,
        Some(Kind::String(limit)) if limit.is_empty() => 0,
        Some(Kind::String(limit)) => go_compat_strconv::parse_uint(limit.as_bytes(), 10, 64)
            .map_err(|error| {
                invalid_data().wrap(format!("gas limit must be a valid uint64: {error}"))
            })?,
        Some(other) => {
            let other = match other {
                Kind::Null => "<nil>",
                Kind::Bool(true) => "true",
                Kind::Bool(false) => "false",
                Kind::Number(number) => number,
                // Go has its elements.
                other => other.type_name(),
            };
            return Err(invalid_data().wrap(format!("gas limit [{other}] must be a string")));
        }
    };
    if full_gas_limit == 0 || full_gas_limit > MAX_GAS {
        full_gas_limit = MAX_GAS;
    }
    match get("calldata") {
        None => {}
        Some(Kind::String(data)) => {
            if let Err(error) = go_compat_hex::validate(data.as_bytes()) {
                let log = format!("calldata must be a valid hex string: {error}");
                return Err(invalid_data().wrap(log));
            }
        }
        Some(_) => return Err(invalid_data().wrap("calldata must be a string")),
    }
    Ok(Some(Callback {
        address,
        gas_limit: gas_left.min(full_gas_limit),
        full_gas_limit,
    }))
}

/// What a packet goes through.
#[derive(Clone, Copy)]
pub(crate) enum Path {
    Channels,
    /// As in IBC v2, whose packets have clients in place of channels.
    Clients,
}

/// The callback of a packet with the port and channel on this chain. The
/// middleware reads the channel's version first, to decode the packet.
fn find_in_packet(
    ctx: &mut Context<'_>,
    path: Path,
    (port, channel): (&str, &str),
    data: &PacketData,
    key: &str,
) -> Result<Option<Callback>> {
    if let Path::Clients = path {
        return find(&data.memo, key, ctx.gas.remaining().unwrap_or(u64::MAX));
    }
    let channel = x_ibc::channel::get_channel(ctx, port, channel)?;
    let callback = find(&data.memo, key, ctx.gas.remaining().unwrap_or(u64::MAX));
    if channel.is_some_and(|channel| channel.version == VERSION) {
        return callback;
    }
    if !matches!(callback, Ok(None)) {
        return Err(unsupported("a callback for another version of transfers"));
    }
    Ok(None)
}

impl Callback {
    fn find_source(
        ctx: &mut Context<'_>,
        path: Path,
        packet: &Packet,
        data: &PacketData,
    ) -> Result<Option<Self>> {
        let channel = (&*packet.source_port, &*packet.source_channel);
        find_in_packet(ctx, path, channel, data, "src_callback")
    }

    /// `validateSender`: only the contract that sent the packet is called.
    fn sender(&self, sender: &str) -> Result<Vec<u8>> {
        let contract =
            sdk::address::acc_from_bech32(&self.address).map_err(|e| e.wrap("contract address"))?;
        let sender =
            sdk::address::acc_from_bech32(sender).map_err(|e| e.wrap("packet sender address"))?;
        if contract != sender {
            return Err(wasm::execute_failed(&format!(
                "contract address {} does not match packet sender {}",
                self.address,
                x_auth::bech32(&sender)?
            )));
        }
        Ok(contract)
    }

    fn sent(
        self,
        ctx: &mut Context<'_>,
        packet: &Packet,
        sender: &str,
        version: &str,
    ) -> Result<()> {
        self.sender(sender)?;
        self.report(ctx, packet, version, "send_packet", &Ok(()));
        Ok(())
    }

    fn settled(
        self,
        ctx: &mut Context<'_>,
        router: Router<'_>,
        packet: &Packet,
        (sender, version): (&str, &str),
        acknowledgement: Option<&[u8]>,
        relayer: &str,
    ) -> Result<()> {
        let kind = match acknowledgement {
            Some(_) => "acknowledgement_packet",
            None => "timeout_packet",
        };
        let result = self.process(ctx, kind, |ctx| {
            let contract = self.sender(sender)?;
            router.source_callback(ctx, &contract, packet, acknowledgement, relayer)
        })?;
        self.report(ctx, packet, version, kind, &result);
        Ok(())
    }

    /// `ProcessCallback`, other than when a packet is sent. The inner error is
    /// one that does not stop the transaction.
    fn process(
        &self,
        ctx: &mut Context<'_>,
        kind: &str,
        call: impl FnOnce(&mut Context<'_>) -> Result<()>,
    ) -> Result<Result<()>> {
        let events = ctx.events.take();
        let outer = std::mem::replace(&mut ctx.gas, GasMeter::new(self.gas_limit));
        let branch = ctx.branch();
        let depth = ctx.multistore().depth();
        let (result, unwound) = unwind::scope(|| call(ctx));
        while ctx.multistore().depth() > depth {
            ctx.multistore().discard_branch();
        }
        let out_of_gas = matches!(unwound, Some(Unwind::OutOfGas))
            .then(|| wasm::settle_out_of_gas(&mut ctx.gas).0);
        let used = std::mem::replace(&mut ctx.gas, outer).consumed_to_limit();
        let succeeded = unwound.is_none() && result.is_ok();
        if succeeded {
            ctx.write(branch);
        } else {
            ctx.discard(branch);
        }
        let new_events = ctx.events.take();
        ctx.events.emit_all(events);
        if succeeded {
            ctx.events.emit_all(new_events);
        }
        ctx.gas
            .consume(used, "ibc callback")
            .map_err(|_| errors::out_of_gas("ibc callback"))?;

        if let Some(reason) = out_of_gas {
            if reason == wasm::AT_THE_LIMIT {
                // It has used all its gas and no more. Go takes that for any
                // other panic, after which there is no other try.
                let log = format!("ibc {kind} callback panicked with: {{{reason}}}");
                return Ok(Err(error(7, "callback panic").wrap(log)));
            }
            if self.gas_limit < self.full_gas_limit {
                // Everything is undone, so that a relayer can try again with
                // more gas. All that there was is used.
                ctx.gas
                    .consume(1, wasm::AT_THE_LIMIT)
                    .map_err(|_| errors::out_of_gas("ibc callback"))?;
            }
            let log = format!("ibc {kind} callback out of gas");
            return Ok(Err(error(6, "callback out of gas").wrap(log)));
        }
        let panicked = match unwound {
            Some(Unwind::Panic(reason)) => Some(reason),
            _ => result
                .as_ref()
                .err()
                .filter(|e| e.is_panic())
                .map(|e| e.log.clone()),
        };
        if let Some(reason) = panicked {
            let log = format!("ibc {kind} callback panicked with: {reason}");
            return Ok(Err(error(7, "callback panic").wrap(log)));
        }
        Ok(result)
    }

    /// `EmitCallbackEvent`. `version` is the channel's.
    fn report(
        self,
        ctx: &mut Context<'_>,
        packet: &Packet,
        version: &str,
        kind: &str,
        result: &Result<()>,
    ) {
        let mut attributes = vec![
            ("module", "ibccallbacks".to_owned()),
            ("callback_type", kind.to_owned()),
            ("callback_address", self.address),
            ("callback_exec_gas_limit", self.gas_limit.to_string()),
            ("callback_commit_gas_limit", self.full_gas_limit.to_string()),
            ("packet_sequence", packet.sequence.to_string()),
            ("callback_base_application_version", version.to_owned()),
        ];
        let outcome = match result {
            Ok(()) => "success",
            Err(error) => {
                attributes.push(("callback_error", error.log.clone()));
                "failure"
            }
        };
        attributes.push(("callback_result", outcome.to_owned()));
        let name = if kind == RECEIVED {
            attributes.push(("packet_dest_port", packet.destination_port.clone()));
            attributes.push(("packet_dest_channel", packet.destination_channel.clone()));
            "ibc_dest_callback"
        } else {
            attributes.push(("packet_src_port", packet.source_port.clone()));
            attributes.push(("packet_src_channel", packet.source_channel.clone()));
            "ibc_src_callback"
        };
        ctx.events.emit(event(name, attributes));
    }
}

const RECEIVED: &str = "receive_packet";

/// The middleware's `SendPacket`, after the packet was sent. x/wasm only checks
/// that the contract is the sender, and does not call it.
pub(crate) fn send_packet(
    ctx: &mut Context<'_>,
    path: Path,
    packet: &Packet,
    data: &PacketData,
) -> Result<()> {
    let Some(callback) = Callback::find_source(ctx, path, packet, data)? else {
        return Ok(());
    };
    callback.sent(ctx, packet, &data.sender, VERSION)
}

/// `OnAcknowledgementPacket` with an acknowledgement, and `OnTimeoutPacket`
/// without one. A contract that fails does not change what became of the
/// packet.
pub(crate) fn settle_packet(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    path: Path,
    packet: &Packet,
    data: &PacketData,
    acknowledgement: Option<&[u8]>,
    relayer: &str,
) -> Result<()> {
    let Some(callback) = Callback::find_source(ctx, path, packet, data)? else {
        return Ok(());
    };
    let source = (&*data.sender, VERSION);
    callback.settled(ctx, router, packet, source, acknowledgement, relayer)
}

/// The packet of an interchain account that is controlled here.
pub(crate) struct AccountPacket<'a> {
    pub(crate) packet: &'a Packet,
    pub(crate) memo: &'a str,
    pub(crate) owner: &'a str,
    /// The channel's.
    pub(crate) version: &'a str,
}

impl AccountPacket<'_> {
    fn callback(&self, ctx: &Context<'_>) -> Result<Option<Callback>> {
        let gas_left = ctx.gas.remaining().unwrap_or(u64::MAX);
        find(self.memo, "src_callback", gas_left)
    }

    /// As for transfers.
    pub(crate) fn send(&self, ctx: &mut Context<'_>) -> Result<()> {
        match self.callback(ctx)? {
            Some(callback) => callback.sent(ctx, self.packet, self.owner, self.version),
            None => Ok(()),
        }
    }

    /// As for transfers.
    pub(crate) fn settle(
        &self,
        ctx: &mut Context<'_>,
        router: Router<'_>,
        acknowledgement: Option<&[u8]>,
        relayer: &str,
    ) -> Result<()> {
        let Some(callback) = self.callback(ctx)? else {
            return Ok(());
        };
        let source = (self.owner, self.version);
        callback.settled(ctx, router, self.packet, source, acknowledgement, relayer)
    }
}

/// `OnRecvPacket`, after the tokens were received. An error is for the other
/// chain, and undoes that.
pub(crate) fn receive_packet(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    path: Path,
    packet: &Packet,
    data: &PacketData,
    acknowledgement: &[u8],
) -> Result<Result<()>> {
    let channel = (&*packet.destination_port, &*packet.destination_channel);
    let callback = match find_in_packet(ctx, path, channel, data, "dest_callback") {
        Ok(Some(callback)) => callback,
        Ok(None) => return Ok(Ok(())),
        Err(error) if error.codespace == "ibccallbacks" => return Ok(Err(error)),
        Err(error) => return Err(error),
    };
    let result = callback.process(ctx, RECEIVED, |ctx| {
        let contract = sdk::address::acc_from_bech32(&callback.address)?;
        router.destination_callback(ctx, &contract, packet, acknowledgement)
    })?;
    callback.report(ctx, packet, VERSION, RECEIVED, &result);
    Ok(result)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use super::*;

    fn callback(json: &str, gas_left: u64) -> Result<Option<Callback>> {
        find(
            &format!(r#"{{"src_callback":{json}}}"#),
            "src_callback",
            gas_left,
        )
    }

    #[test]
    fn reads_callbacks() {
        let limits = |json: &str, gas_left| {
            let callback = callback(json, gas_left).unwrap().unwrap();
            assert_eq!(callback.address, "a");
            (callback.gas_limit, callback.full_gas_limit)
        };
        // From mainnet block 34449817.
        let json = r#"{"address":"a","gas_limit":"1000000"}"#;
        assert_eq!(limits(json, 267_334), (267_334, 1_000_000));
        assert_eq!(limits(json, 2_000_000), (1_000_000, 1_000_000));
        for json in [
            r#"{"address":"a"}"#,
            r#"{"address":"a","gas_limit":""}"#,
            r#"{"address":"a","gas_limit":"0"}"#,
            r#"{"address":"a","gas_limit":"10000001","calldata":"0aFF"}"#,
        ] {
            assert_eq!(limits(json, u64::MAX), (MAX_GAS, MAX_GAS), "{json}");
        }
    }

    /// A base-ten gas limit can overflow before the first non-digit.
    #[test]
    fn callback_gas_uses_go_uint64_errors() {
        let value = callback(r#"{"address":"a","gas_limit":"18446744073709551615"}"#, 9)
            .unwrap()
            .unwrap();
        assert_eq!(value.gas_limit, 9);
        assert_eq!(value.full_gas_limit, MAX_GAS);
        for (text, reason) in [
            ("0x10", "invalid syntax"),
            ("+1", "invalid syntax"),
            ("18446744073709551615x", "invalid syntax"),
            ("18446744073709551616x", "value out of range"),
        ] {
            let json = format!(r#"{{"address":"a","gas_limit":"{text}"}}"#);
            let error = callback(&json, 10).unwrap_err();
            assert_eq!(error.code, 8);
            assert_eq!(
                error.log,
                format!(
                    r#"gas limit must be a valid uint64: strconv.ParseUint: parsing "{text}": {reason}: invalid callback data"#
                )
            );
        }
    }

    #[test]
    fn tells_invalid_callbacks_from_none() {
        for none in ["null", "1", r#""a""#, "[]"] {
            assert_eq!(callback(none, 1).unwrap(), None, "{none}");
        }
        for memo in ["", "text", "{}", r#"{"dest_callback":{"address":"a"}}"#] {
            assert_eq!(find(memo, "src_callback", 1).unwrap(), None, "{memo}");
        }
        for invalid in [
            "{}",
            r#"{"address":" "}"#,
            r#"{"address":1}"#,
            r#"{"address":"a","gas_limit":5}"#,
            r#"{"address":"a","gas_limit":"+5"}"#,
            r#"{"address":"a","gas_limit":"18446744073709551616"}"#,
            r#"{"address":"a","calldata":"0"}"#,
            r#"{"address":"a","calldata":null}"#,
        ] {
            assert_eq!(callback(invalid, 1).unwrap_err().code, 8, "{invalid}");
        }
    }
}
