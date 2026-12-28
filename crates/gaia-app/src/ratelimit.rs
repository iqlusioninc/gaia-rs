//! ibc-apps `x/ratelimit`: quotas for IBC transfers, reset by hourly epochs.
//! Governance sets them.

pub(crate) mod queries;

use celestia_proto::ibc::core::channel::v1::Packet;
use cosmos_sdk_store::prefix_end;
use math::Int;
use prost::{Message, Name};
use protobuf_wkt::{Duration, Timestamp};
use sdk::codec::{key, string_non_terminal};
use sdk::coins::math_err;
use sdk::error::{go_panic, sdk as errors};
use sdk::event::event;
use sdk::{Context, Result, SdkError, time};
use x_ibc::channel;
use x_ibc::router::Acknowledgement;
use x_transfer::relay::{PacketData, acc_address};

use crate::mint::load;
use crate::transfer::{self, Denom};
use crate::wasm::Contracts;
use crate::{ibc, params};

const STORE: &str = "ratelimit";
const EPOCH_KEY: &[u8] = b"hour-epoch";
const RATE_LIMIT: &[u8] = b"rate-limit";
const DENIED_DENOM: &[u8] = b"denom-blacklist";
/// Pairs of sender and receiver without a limit, despite the name.
const EXEMPT_PAIR: &[u8] = b"address-blacklist";
/// Pending packets, by channel, denom and sequence.
const PENDING_SENT: &[u8] = &[0];
const PENDING_RECEIVED: &[u8] = &[1];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    Send,
    Receive,
}

#[derive(Clone, PartialEq, Message)]
struct HourEpoch {
    #[prost(uint64, tag = "1")]
    epoch_number: u64,
    #[prost(message, optional, tag = "2")]
    duration: Option<Duration>,
    #[prost(message, optional, tag = "3")]
    epoch_start_time: Option<Timestamp>,
    #[prost(int64, tag = "4")]
    epoch_start_height: i64,
}

#[derive(Clone, PartialEq, Message)]
struct RateLimit {
    #[prost(message, optional, tag = "1")]
    path: Option<PacketPath>,
    #[prost(message, optional, tag = "2")]
    quota: Option<Quota>,
    #[prost(message, optional, tag = "3")]
    flow: Option<Flow>,
}

#[derive(Clone, PartialEq, Message)]
struct PacketPath {
    #[prost(string, tag = "1")]
    denom: String,
    #[prost(string, tag = "2")]
    channel_or_client_id: String,
}

#[derive(Clone, PartialEq, Message)]
struct Quota {
    #[prost(bytes = "vec", tag = "1")]
    max_percent_send: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    max_percent_recv: Vec<u8>,
    #[prost(uint64, tag = "3")]
    duration_hours: u64,
}

#[derive(Clone, PartialEq, Message)]
struct Flow {
    #[prost(bytes = "vec", tag = "1")]
    inflow: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    outflow: Vec<u8>,
    #[prost(bytes = "vec", tag = "3")]
    channel_value: Vec<u8>,
}

macro_rules! messages {
    ($($name:ident { $($field:ident: $type:ty = $kind:tt $tag:literal,)* })*) => {
        $(
            #[derive(Clone, PartialEq, Message)]
            pub(crate) struct $name {
                $(#[prost($kind, tag = $tag)] $field: $type,)*
            }

            impl Name for $name {
                const PACKAGE: &'static str = "ratelimit.v1";
                const NAME: &'static str = stringify!($name);

                fn type_url() -> String {
                    format!("/{}", Self::full_name())
                }
            }
        )*
    };
}

messages! {
    MsgAddRateLimit {
        authority: String = string "1",
        denom: String = string "2",
        channel_or_client_id: String = string "3",
        max_percent_send: String = string "4",
        max_percent_recv: String = string "5",
        duration_hours: u64 = uint64 "6",
    }
    MsgAddRateLimitResponse {}
    MsgUpdateRateLimit {
        authority: String = string "1",
        denom: String = string "2",
        channel_or_client_id: String = string "3",
        max_percent_send: String = string "4",
        max_percent_recv: String = string "5",
        duration_hours: u64 = uint64 "6",
    }
    MsgUpdateRateLimitResponse {}
    MsgRemoveRateLimit {
        authority: String = string "1",
        denom: String = string "2",
        channel_or_client_id: String = string "3",
    }
    MsgRemoveRateLimitResponse {}
    MsgResetRateLimit {
        authority: String = string "1",
        denom: String = string "2",
        channel_or_client_id: String = string "3",
    }
    MsgResetRateLimitResponse {}
}

/// What a message that sets a limit has besides its authority.
struct NewLimit<'a> {
    path: [&'a str; 2],
    percent: [&'a str; 2],
    hours: u64,
}

impl<'a> From<&'a MsgAddRateLimit> for NewLimit<'a> {
    fn from(msg: &'a MsgAddRateLimit) -> Self {
        Self {
            path: [&msg.denom, &msg.channel_or_client_id],
            percent: [&msg.max_percent_send, &msg.max_percent_recv],
            hours: msg.duration_hours,
        }
    }
}

impl<'a> From<&'a MsgUpdateRateLimit> for NewLimit<'a> {
    fn from(msg: &'a MsgUpdateRateLimit) -> Self {
        Self {
            path: [&msg.denom, &msg.channel_or_client_id],
            percent: [&msg.max_percent_send, &msg.max_percent_recv],
            hours: msg.duration_hours,
        }
    }
}

impl NewLimit<'_> {
    fn quota(&self) -> Result<Quota> {
        let percent = |text: &str| Int::parse(text).map(|n| n.marshal()).map_err(math_err);
        Ok(Quota {
            max_percent_send: percent(self.percent[0])?,
            max_percent_recv: percent(self.percent[1])?,
            duration_hours: self.hours,
        })
    }
}

/// The part of `ValidateBasic` that all of these messages have in common.
fn validate_path(authority: &str, [denom, channel]: [&str; 2]) -> Result<()> {
    acc_address(authority)
        .map_err(|e| errors::invalid_address(format!("invalid authority address ({})", e.log)))?;
    if denom.is_empty() {
        return Err(errors::invalid_request("invalid denom ()"));
    }
    let is_channel = channel
        .strip_prefix("channel-")
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|c| c.is_ascii_digit()));
    if !is_channel && ibc::client_type(channel).is_none() {
        return Err(errors::invalid_request(format!(
            "invalid channel or client-id ({channel}), must be of the format 'channel-{{N}}' or \
             a valid client-id"
        )));
    }
    Ok(())
}

fn validate_limit(authority: &str, limit: &NewLimit<'_>) -> Result<()> {
    validate_path(authority, limit.path)?;
    let mut all_zero = true;
    for (text, name) in limit.percent.iter().zip(["send", "recv"]) {
        if text.is_empty() {
            return Err(params::nil_pointer());
        }
        let percent = Int::parse(text).map_err(math_err)?;
        if percent.is_negative() || percent > Int::from_u64(100) {
            return Err(errors::invalid_request(format!(
                "max-percent-{name} percent must be between 0 and 100 (inclusively), Provided: \
                 {percent}"
            )));
        }
        all_zero &= percent.is_zero();
    }
    if all_zero {
        return Err(errors::invalid_request(
            "either the max send or max receive threshold must be greater than 0",
        ));
    }
    if limit.hours == 0 {
        return Err(errors::invalid_request("duration can not be zero"));
    }
    Ok(())
}

pub(crate) fn validate_add(msg: &MsgAddRateLimit) -> Result<()> {
    validate_limit(&msg.authority, &msg.into())
}

pub(crate) fn validate_update(msg: &MsgUpdateRateLimit) -> Result<()> {
    validate_limit(&msg.authority, &msg.into())
}

pub(crate) fn validate_remove(msg: &MsgRemoveRateLimit) -> Result<()> {
    validate_path(&msg.authority, [&msg.denom, &msg.channel_or_client_id])
}

pub(crate) fn validate_reset(msg: &MsgResetRateLimit) -> Result<()> {
    validate_path(&msg.authority, [&msg.denom, &msg.channel_or_client_id])
}

fn limit_key([denom, channel]: [&str; 2]) -> Vec<u8> {
    key(&[RATE_LIMIT, denom.as_bytes(), channel.as_bytes()])
}

fn find(ctx: &mut Context<'_>, path: [&str; 2]) -> Result<Option<RateLimit>> {
    let Some(limit) = ctx.get(STORE, &limit_key(path))?.filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let limit = RateLimit::decode(limit.as_slice());
    limit.map(Some).map_err(|e| go_panic(e.to_string()))
}

fn not_found() -> SdkError {
    SdkError::new(STORE, 2, "rate limit not found")
}

/// Stores a limit that nothing has counted toward yet.
fn set_new(ctx: &mut Context<'_>, limit: &NewLimit<'_>, channel_value: &Int) -> Result<()> {
    let [denom, channel] = limit.path;
    let stored = RateLimit {
        path: Some(PacketPath {
            denom: denom.to_owned(),
            channel_or_client_id: channel.to_owned(),
        }),
        quota: Some(limit.quota()?),
        flow: Some(Flow {
            inflow: Int::zero().marshal(),
            outflow: Int::zero().marshal(),
            channel_value: channel_value.marshal(),
        }),
    };
    ctx.set(STORE, limit_key(limit.path), stored.encode_to_vec())
}

pub(crate) fn add(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgAddRateLimit,
) -> Result<MsgAddRateLimitResponse> {
    params::check_authority(&msg.authority)?;
    let value = x_bank::get_supply(ctx, &msg.denom)?.amount;
    if value.is_zero() {
        return Err(SdkError::new(STORE, 3, "channel value is zero"));
    }
    let limit = NewLimit::from(msg);
    if find(ctx, limit.path)?.is_some() {
        return Err(SdkError::new(STORE, 1, "ratelimit key duplicated"));
    }
    let channel = &msg.channel_or_client_id;
    // A client that does not exist is not unauthorized if its type is allowed.
    if channel::get_channel(ctx, x_transfer::PORT_ID, channel)?.is_none()
        && ibc::client_status(ctx, contracts, channel)? == ibc::Status::UNAUTHORIZED
    {
        return Err(SdkError::new(STORE, 6, "channel does not exist"));
    }
    set_new(ctx, &limit, &value)?;
    Ok(MsgAddRateLimitResponse {})
}

/// Packets that are pending stay so, although they no longer count.
pub(crate) fn update(
    ctx: &mut Context<'_>,
    msg: &MsgUpdateRateLimit,
) -> Result<MsgUpdateRateLimitResponse> {
    params::check_authority(&msg.authority)?;
    let limit = NewLimit::from(msg);
    if find(ctx, limit.path)?.is_none() {
        return Err(not_found());
    }
    let value = x_bank::get_supply(ctx, &msg.denom)?.amount;
    set_new(ctx, &limit, &value)?;
    Ok(MsgUpdateRateLimitResponse {})
}

pub(crate) fn remove(
    ctx: &mut Context<'_>,
    msg: &MsgRemoveRateLimit,
) -> Result<MsgRemoveRateLimitResponse> {
    params::check_authority(&msg.authority)?;
    let path = [msg.denom.as_str(), &msg.channel_or_client_id];
    if find(ctx, path)?.is_none() {
        return Err(not_found());
    }
    ctx.delete(STORE, &limit_key(path))?;
    Ok(MsgRemoveRateLimitResponse {})
}

pub(crate) fn reset_now(
    ctx: &mut Context<'_>,
    msg: &MsgResetRateLimit,
) -> Result<MsgResetRateLimitResponse> {
    params::check_authority(&msg.authority)?;
    let path = [msg.denom.as_str(), &msg.channel_or_client_id];
    let limit = find(ctx, path)?.ok_or_else(not_found)?;
    reset(ctx, limit)?;
    Ok(MsgResetRateLimitResponse {})
}

/// Starts a new epoch when the current one is over, and resets the limits
/// whose period ends with it.
pub(crate) fn begin_block(ctx: &mut Context<'_>) -> Result<()> {
    let mut epoch: HourEpoch = load(ctx, STORE, EPOCH_KEY)?;
    let end = time::add_duration(
        &epoch.epoch_start_time.unwrap_or_default(),
        &epoch.duration.unwrap_or_default(),
    );
    if !time::after(&ctx.header.time, &end) {
        return Ok(());
    }
    epoch.epoch_number += 1;
    epoch.epoch_start_time = Some(end);
    epoch.epoch_start_height = ctx.header.height;
    ctx.set(STORE, EPOCH_KEY.to_vec(), epoch.encode_to_vec())?;

    let limits = ctx
        .iterator(STORE, Some(RATE_LIMIT), prefix_end(RATE_LIMIT).as_deref())?
        .into_items()?;
    for (_, value) in limits {
        let limit =
            RateLimit::decode(value.as_slice()).map_err(|e| errors::logic(e.to_string()))?;
        let hours = limit.quota.as_ref().map_or(0, |q| q.duration_hours);
        if hours != 0 && epoch.epoch_number.is_multiple_of(hours) {
            reset(ctx, limit)?;
        }
    }
    Ok(())
}

/// The key of a channel's pending packets with a denom, without its prefix.
fn pending_packets(channel: &str, denom: &str) -> Vec<u8> {
    [string_non_terminal(channel), string_non_terminal(denom)].concat()
}

/// The key of a pending packet, or why there cannot be one
/// (`ValidatePendingPacketParts`). Go only checks that when it uses the key.
pub(crate) type PendingKey = Result<Vec<u8>>;

fn pending_key(prefix: &[u8], channel: &str, denom: &str, sequence: u64) -> PendingKey {
    if denom.is_empty() {
        return Err(x_ibc::errors::unregistered(
            "pending packet denom must be specified",
        ));
    }
    if denom.contains('\0') {
        return Err(x_ibc::errors::unregistered(
            "pending packet denom cannot contain 0x00",
        ));
    }
    let key = [
        prefix,
        &pending_packets(channel, denom),
        &sequence.to_be_bytes(),
    ];
    Ok(key.concat())
}

/// The denom, amount and pending key of a packet.
fn packet_info(
    direction: Direction,
    packet: &Packet,
    data: &PacketData,
) -> Result<(String, Int, PendingKey)> {
    let amount = Int::parse(&data.amount).map_err(|_| {
        errors::invalid_request(format!(
            "Unable to cast packet amount '{}' to sdkmath.Int",
            data.amount
        ))
    })?;
    let (prefix, denom) = match direction {
        Direction::Send => (PENDING_SENT, Denom::parse(&data.denom)?.local_name()),
        Direction::Receive => (PENDING_RECEIVED, received_denom(packet, &data.denom)?),
    };
    let channel = own_channel(direction, packet);
    let pending = pending_key(prefix, channel, &denom, packet.sequence);
    Ok((denom, amount, pending))
}

/// `ParseDenomFromRecvPacket`. It has another name than x/transfer for a token
/// without a base, which that refuses.
fn received_denom(packet: &Packet, path: &str) -> Result<String> {
    let prefix = |port: &str, channel: &str| format!("{port}/{channel}/");
    let theirs = prefix(&packet.source_port, &packet.source_channel);
    if let Some(returned) = path.strip_prefix(&theirs) {
        return Ok(Denom::parse(returned)?.local_name());
    }
    let ours = prefix(&packet.destination_port, &packet.destination_channel);
    Ok(Denom::parse(&(ours + path))?.local_name())
}

/// The packet's channel on this chain.
fn own_channel(direction: Direction, packet: &Packet) -> &str {
    match direction {
        Direction::Send => &packet.source_channel,
        Direction::Receive => &packet.destination_channel,
    }
}

/// The middleware's `OnRecvPacket`. `None` if the acknowledgement comes later.
pub(crate) fn receive_packet(
    ctx: &mut Context<'_>,
    router: crate::router::Router<'_>,
    packet: &Packet,
) -> Result<Option<Acknowledgement>> {
    let data = match transfer::packet_data(packet) {
        Ok(data) => data,
        Err(error) => return Ok(Some(Acknowledgement::error(&error))),
    };
    let pending = match admit(ctx, packet, &data)? {
        Ok(pending) => pending,
        Err(error) => return Ok(Some(Acknowledgement::error(&error))),
    };
    let ack = transfer::forward::receive_packet(ctx, router, packet)?;
    if ack.is_some() {
        forget(ctx, pending)?;
    }
    Ok(ack)
}

/// `ReceiveRateLimitedPacket`. Returns the key to [`forget`] once the packet is
/// acknowledged, or why it cannot be received.
pub(crate) fn admit(
    ctx: &mut Context<'_>,
    packet: &Packet,
    data: &PacketData,
) -> Result<Result<PendingKey>> {
    let direction = Direction::Receive;
    if Int::parse(&data.amount).is_err() {
        return Ok(Err(errors::invalid_request("")));
    }
    let (denom, amount, pending) = packet_info(direction, packet, data)?;
    let parties = [data.sender.as_str(), data.receiver.as_str()];
    let channel = own_channel(direction, packet);
    match add_flow(ctx, direction, &denom, channel, &amount, parties) {
        Ok(true) => match &pending {
            Ok(pending) => ctx.set(STORE, pending.clone(), vec![])?,
            Err(error) => return Ok(Err(error.clone())),
        },
        Ok(false) => {}
        Err(error) => return Ok(Err(error)),
    }
    Ok(Ok(pending))
}

/// `RemovePendingReceivePacket`, whose errors the middleware only logs.
pub(crate) fn forget(ctx: &mut Context<'_>, pending: PendingKey) -> Result<()> {
    match pending {
        Ok(pending) => ctx.delete(STORE, &pending),
        Err(_) => Ok(()),
    }
}

/// `SendRateLimitedPacket`, for a packet that was just sent.
pub(crate) fn send_packet(ctx: &mut Context<'_>, packet: &Packet, data: &PacketData) -> Result<()> {
    let direction = Direction::Send;
    let (denom, amount, pending) = packet_info(direction, packet, data)?;
    let parties = [data.sender.as_str(), data.receiver.as_str()];
    let channel = own_channel(direction, packet);
    if add_flow(ctx, direction, &denom, channel, &amount, parties)? {
        ctx.set(STORE, pending?, vec![])?;
    }
    Ok(())
}

/// `AcknowledgeRateLimitedPacket`.
pub(crate) fn settle_sent_packet(
    ctx: &mut Context<'_>,
    packet: &Packet,
    data: &PacketData,
    was_received: bool,
) -> Result<()> {
    settle(ctx, Direction::Send, packet, data, was_received)
}

/// The part of `WriteAcknowledgement` for a packet that `receive_packet` gave
/// no acknowledgement for.
pub(crate) fn settle_received_packet(
    ctx: &mut Context<'_>,
    packet: &Packet,
    was_received: bool,
) -> Result<()> {
    let data = transfer::packet_data(packet)?;
    settle(ctx, Direction::Receive, packet, &data, was_received)
}

/// A packet that was not received no longer counts, if it is from the current
/// period.
fn settle(
    ctx: &mut Context<'_>,
    direction: Direction,
    packet: &Packet,
    data: &PacketData,
    was_received: bool,
) -> Result<()> {
    let (denom, amount, pending) = packet_info(direction, packet, data)?;
    if was_received {
        return ctx.delete(STORE, &pending?);
    }
    let channel = own_channel(direction, packet).as_bytes();
    let limit_key = key(&[RATE_LIMIT, denom.as_bytes(), channel]);
    let Some(limit) = ctx.get(STORE, &limit_key)?.filter(|v| !v.is_empty()) else {
        return ctx.delete(STORE, &pending?);
    };
    let pending = pending?;
    if !ctx.has(STORE, &pending)? {
        return Ok(());
    }
    let mut limit =
        RateLimit::decode(limit.as_slice()).map_err(|e| sdk::error::go_panic(e.to_string()))?;
    let flow = limit.flow.get_or_insert_default();
    let flow = match direction {
        Direction::Send => &mut flow.outflow,
        Direction::Receive => &mut flow.inflow,
    };
    let rest = Int::unmarshal(flow)
        .and_then(|flow| flow.checked_sub(&amount))
        .map_err(math_err)?;
    let rest = if rest.is_negative() {
        Int::zero()
    } else {
        rest
    };
    *flow = rest.marshal();
    ctx.set(STORE, limit_key, limit.encode_to_vec())?;
    ctx.delete(STORE, &pending)
}

/// `CheckRateLimitAndUpdateFlow`. Whether a limit applies to the packet.
fn add_flow(
    ctx: &mut Context<'_>,
    direction: Direction,
    denom: &str,
    channel: &str,
    amount: &Int,
    [sender, receiver]: [&str; 2],
) -> Result<bool> {
    let (action, name) = match direction {
        Direction::Send => ("packet_send", "Outflow"),
        Direction::Receive => ("packet_recv", "Inflow"),
    };
    let denied = |ctx: &mut Context<'_>, reason: &str, code, log: String| {
        let error = SdkError::new(STORE, code, log);
        ctx.events.emit(event(
            "transfer_denied",
            [
                ("module", STORE.to_owned()),
                ("reason", reason.to_owned()),
                ("action", action.to_owned()),
                ("denom", denom.to_owned()),
                ("channel_or_client", channel.to_owned()),
                ("amount", amount.to_string()),
                ("error", error.log.clone()),
            ],
        ));
        error
    };
    let denied_key = key(&[DENIED_DENOM, denom.as_bytes()]);
    if ctx.get(STORE, &denied_key)?.is_some_and(|v| !v.is_empty()) {
        let log = format!("denom {denom} is blacklisted: denom is blacklisted");
        return Err(denied(ctx, "blacklisted_denom", 7, log));
    }
    let limit_key = key(&[RATE_LIMIT, denom.as_bytes(), channel.as_bytes()]);
    let Some(limit) = ctx.get(STORE, &limit_key)?.filter(|v| !v.is_empty()) else {
        return Ok(false);
    };
    let mut limit =
        RateLimit::decode(limit.as_slice()).map_err(|e| sdk::error::go_panic(e.to_string()))?;
    let exempt_key = key(&[EXEMPT_PAIR, sender.as_bytes(), receiver.as_bytes()]);
    if ctx.get(STORE, &exempt_key)?.is_some_and(|v| !v.is_empty()) {
        return Ok(false);
    }

    let quota = limit.quota.clone().unwrap_or_default();
    let flow = limit.flow.get_or_insert_default();
    let (same, opposite, percent) = match direction {
        Direction::Send => (&mut flow.outflow, &flow.inflow, &quota.max_percent_send),
        Direction::Receive => (&mut flow.inflow, &flow.outflow, &quota.max_percent_recv),
    };
    let total = Int::unmarshal(same)
        .and_then(|flow| flow.checked_add(amount))
        .map_err(math_err)?;
    let net = Int::unmarshal(opposite)
        .and_then(|opposite| total.checked_sub(&opposite))
        .map_err(math_err)?;
    let value = Int::unmarshal(&flow.channel_value).map_err(math_err)?;
    let percent = Int::unmarshal(percent).map_err(math_err)?;
    if exceeds_quota(&net, &value, &percent).map_err(math_err)? {
        let log = format!(
            "{name} exceeds quota - Net {name}: {net}, Channel Value: {value}, \
             Threshold: {percent}%: quota exceeded"
        );
        return Err(denied(ctx, "rate_limit_exceeded", 4, log));
    }
    *same = total.marshal();
    ctx.set(STORE, limit_key, limit.encode_to_vec())?;
    Ok(true)
}

/// `CheckExceedsQuota`.
fn exceeds_quota(net: &Int, channel_value: &Int, percent: &Int) -> math::Result<bool> {
    if channel_value.is_zero() {
        return Ok(false);
    }
    let threshold = channel_value
        .checked_mul(percent)?
        .checked_quo(&Int::from_u64(100))?;
    Ok(*net > threshold)
}

/// `ResetRateLimit`.
fn reset(ctx: &mut Context<'_>, mut limit: RateLimit) -> Result<()> {
    let path = limit.path.clone().unwrap_or_default();
    limit.flow = Some(Flow {
        inflow: Int::zero().marshal(),
        outflow: Int::zero().marshal(),
        channel_value: x_bank::get_supply(ctx, &path.denom)?.amount.marshal(),
    });
    let (denom, channel) = (path.denom.as_bytes(), path.channel_or_client_id.as_bytes());
    ctx.set(
        STORE,
        key(&[RATE_LIMIT, denom, channel]),
        limit.encode_to_vec(),
    )?;

    let packets = pending_packets(&path.channel_or_client_id, &path.denom);
    for prefix in [PENDING_SENT, PENDING_RECEIVED] {
        let start = key(&[prefix, &packets]);
        let mut packets = ctx.iterator(STORE, Some(&start), prefix_end(&start).as_deref())?;
        let mut keys = vec![];
        while let Some((key, _)) = packets.next(ctx)? {
            keys.push(key);
        }
        for key in keys {
            ctx.delete(STORE, &key)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use sdk::store::{Kind, MultiStore};
    use sdk::{ExecMode, Header};

    use super::*;

    fn limit(denom: &str, hours: u64) -> (Vec<u8>, RateLimit) {
        let limit = RateLimit {
            path: Some(PacketPath {
                denom: denom.into(),
                channel_or_client_id: "channel-1".into(),
            }),
            quota: Some(Quota {
                duration_hours: hours,
                ..Quota::default()
            }),
            flow: Some(Flow {
                inflow: b"7".to_vec(),
                ..Flow::default()
            }),
        };
        (key(&[RATE_LIMIT, denom.as_bytes(), b"channel-1"]), limit)
    }

    #[test]
    fn limits_the_net_flow() {
        let exceeds = |net, value| {
            let [net, value, percent] = [net, value, 10].map(Int::from_u64);
            exceeds_quota(&net, &value, &percent).unwrap()
        };
        assert!(!exceeds(100, 1000));
        assert!(exceeds(101, 1000));
        // Nothing to protect.
        assert!(!exceeds(101, 0));
    }

    #[test]
    fn counts_sent_packets_until_they_fail() {
        let mut stores = MultiStore::new();
        stores.mount(STORE, Kind::Iavl).unwrap();
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        let (limit_key, mut limit) = limit("uatom", 24);
        limit.quota = Some(Quota {
            max_percent_send: b"10".to_vec(),
            ..Quota::default()
        });
        limit.flow = Some(Flow {
            inflow: b"5".to_vec(),
            outflow: b"0".to_vec(),
            channel_value: b"1000".to_vec(),
        });
        ctx.set(STORE, limit_key.clone(), limit.encode_to_vec())
            .unwrap();
        let outflow = |ctx: &mut Context<'_>| {
            let limit: RateLimit = load(ctx, STORE, &limit_key).unwrap();
            limit.flow.unwrap().outflow
        };
        let packet = |sequence| Packet {
            sequence,
            source_channel: "channel-1".into(),
            ..Packet::default()
        };
        let data = |amount: &str| PacketData {
            denom: "uatom".into(),
            amount: amount.into(),
            ..PacketData::default()
        };

        // 10% of 1000, and the 5 that came in.
        send_packet(ctx, &packet(1), &data("60")).unwrap();
        send_packet(ctx, &packet(2), &data("45")).unwrap();
        let error = send_packet(ctx, &packet(3), &data("1")).unwrap_err();
        assert_eq!((error.codespace, error.code), (STORE, 4));
        assert_eq!(outflow(ctx), b"105");

        settle_sent_packet(ctx, &packet(1), &data("60"), true).unwrap();
        assert_eq!(outflow(ctx), b"105");
        settle_sent_packet(ctx, &packet(2), &data("45"), false).unwrap();
        assert_eq!(outflow(ctx), b"60");
        // Packets of an earlier period no longer count.
        settle_sent_packet(ctx, &packet(2), &data("45"), false).unwrap();
        assert_eq!(outflow(ctx), b"60");
    }

    #[test]
    fn forgets_received_packets_that_were_forwarded_in_vain() {
        let mut stores = MultiStore::new();
        stores.mount(STORE, Kind::Iavl).unwrap();
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        let data = PacketData {
            denom: "uluna".into(),
            amount: "3".into(),
            ..PacketData::default()
        };
        let mut packet = Packet {
            source_port: "transfer".into(),
            source_channel: "channel-9".into(),
            destination_port: "transfer".into(),
            destination_channel: "channel-1".into(),
            data: data.marshal_unsorted(),
            ..Packet::default()
        };
        let (denom, _, _) = packet_info(Direction::Receive, &packet, &data).unwrap();
        let (limit_key, limit) = limit(&denom, 24);
        ctx.set(STORE, limit_key.clone(), limit.encode_to_vec())
            .unwrap();
        for sequence in [1, 2] {
            packet.sequence = sequence;
            let (_, _, pending) = packet_info(Direction::Receive, &packet, &data).unwrap();
            ctx.set(STORE, pending.unwrap(), vec![]).unwrap();
        }
        // Only the second fails, and is settled only once.
        for (sequence, was_received, inflow) in [
            (1, true, b"7"),
            (1, false, b"7"),
            (2, false, b"4"),
            (2, false, b"4"),
        ] {
            packet.sequence = sequence;
            settle_received_packet(ctx, &packet, was_received).unwrap();
            let limit: RateLimit = load(ctx, STORE, &limit_key).unwrap();
            assert_eq!(limit.flow.unwrap().inflow, inflow);
        }
    }

    #[test]
    fn resets_limits_whose_period_ends() {
        let mut stores = MultiStore::new();
        for store in [STORE, x_bank::STORE_KEY] {
            stores.mount(store, Kind::Iavl).unwrap();
        }
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        let epoch = HourEpoch {
            epoch_number: 5,
            duration: Some(time::duration_from_nanos(3_600_000_000_000)),
            epoch_start_time: Some(Timestamp::default()),
            epoch_start_height: 1,
        };
        ctx.set(STORE, EPOCH_KEY.to_vec(), epoch.encode_to_vec())
            .unwrap();
        for (denom, hours) in [("a", 3), ("b", 4), ("c", 0)] {
            let (key, limit) = limit(denom, hours);
            ctx.set(STORE, key, limit.encode_to_vec()).unwrap();
        }
        let packet = |denom: &str| [b"\x00channel-1\x00", denom.as_bytes(), b"\x00seq"].concat();
        for denom in ["a", "b"] {
            ctx.set(STORE, packet(denom), vec![]).unwrap();
        }
        let flow = |ctx: &mut Context<'_>, denom: &str| {
            let limit: RateLimit = load(ctx, STORE, &limit(denom, 0).0).unwrap();
            limit.flow.unwrap().inflow
        };

        // An epoch lasts until after its end.
        ctx.header.time.seconds = 3600;
        begin_block(ctx).unwrap();
        assert_eq!(flow(ctx, "a"), b"7");

        ctx.header.time.seconds = 3601;
        ctx.header.height = 9;
        begin_block(ctx).unwrap();
        // Epoch 6 ends a period of 3 hours, not of 4; 0 never ends.
        assert_eq!(flow(ctx, "a"), b"0");
        assert_eq!(flow(ctx, "b"), b"7");
        assert_eq!(flow(ctx, "c"), b"7");
        assert!(ctx.get(STORE, &packet("a")).unwrap().is_none());
        assert!(ctx.get(STORE, &packet("b")).unwrap().is_some());
        let epoch: HourEpoch = load(ctx, STORE, EPOCH_KEY).unwrap();
        assert_eq!((epoch.epoch_number, epoch.epoch_start_height), (6, 9));
        assert_eq!(epoch.epoch_start_time.unwrap().seconds, 3600);
    }
}
