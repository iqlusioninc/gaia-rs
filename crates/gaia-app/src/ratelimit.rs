//! ibc-apps `x/ratelimit`: hourly epochs that reset IBC transfer quotas.

use math::Int;
use prost::Message;
use protobuf_wkt::{Duration, Timestamp};
use sdk::codec::{key, string_non_terminal};
use sdk::context::prefix_end;
use sdk::error::sdk as errors;
use sdk::{Context, Result, time};

use crate::mint::load;

const STORE: &str = "ratelimit";
const EPOCH_KEY: &[u8] = b"hour-epoch";
const RATE_LIMIT: &[u8] = b"rate-limit";
/// Pending sent and received packets, by channel, denom and sequence.
const PENDING_PACKETS: [&[u8]; 2] = [&[0], &[1]];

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

    let packets = [
        string_non_terminal(&path.channel_or_client_id),
        string_non_terminal(&path.denom),
    ]
    .concat();
    for prefix in PENDING_PACKETS {
        let start = key(&[prefix, &packets]);
        let packets = ctx.iterator(STORE, Some(&start), prefix_end(&start).as_deref())?;
        for (key, _) in packets.into_items()? {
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
