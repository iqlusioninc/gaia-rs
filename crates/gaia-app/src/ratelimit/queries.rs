use celestia_proto::ibc::lightclients::tendermint::v1::ClientState;
use grpc_query::QResult;
use prost::Message;
use sdk::error::go_panic;
use sdk::{Context, Result, SdkError};
use x_ibc::{channel, client, connection};

use super::{DENIED_DENOM, EXEMPT_PAIR, RATE_LIMIT, RateLimit, STORE, find};
use crate::query::{run, types};

types! { "ratelimit.v1"
    QueryAllRateLimitsRequest {}
    QueryRateLimitRequest {
        denom: String = (string, tag = "1"),
        channel_or_client_id: String = (string, tag = "2"),
    }
    QueryRateLimitResponse {
        rate_limit: Option<RateLimit> = (message, optional, tag = "1"),
    }
    QueryRateLimitsByChainIdRequest {
        chain_id: String = (string, tag = "1"),
    }
    QueryRateLimitsByChannelOrClientIdRequest {
        channel_or_client_id: String = (string, tag = "1"),
    }
    // The response of the three queries for several.
    QueryAllRateLimitsResponse {
        rate_limits: Vec<RateLimit> = (message, repeated, tag = "1"),
    }
    QueryAllBlacklistedDenomsRequest {}
    QueryAllBlacklistedDenomsResponse {
        denoms: Vec<String> = (string, repeated, tag = "1"),
    }
    QueryAllWhitelistedAddressesRequest {}
    WhitelistedAddressPair {
        sender: String = (string, tag = "1"),
        receiver: String = (string, tag = "2"),
    }
    QueryAllWhitelistedAddressesResponse {
        address_pairs: Vec<WhitelistedAddressPair> = (message, repeated, tag = "1"),
    }
}

/// The answer, if it is a query for this module.
pub(crate) fn answer(
    ctx: &mut Context<'_>,
    path: &str,
    request: &[u8],
) -> Option<QResult<Vec<u8>>> {
    Some(match path.strip_prefix("/ratelimit.v1.Query/")? {
        "AllRateLimits" => run(ctx, request, |ctx, _: QueryAllRateLimitsRequest| {
            let rate_limits = all(ctx, RATE_LIMIT)?;
            Ok(QueryAllRateLimitsResponse { rate_limits })
        }),
        "RateLimit" => run(ctx, request, |ctx, query: QueryRateLimitRequest| {
            let rate_limit = find(ctx, [&query.denom, &query.channel_or_client_id])?;
            Ok(QueryRateLimitResponse { rate_limit })
        }),
        "RateLimitsByChainId" => run(ctx, request, by_chain),
        "RateLimitsByChannelOrClientId" => run(ctx, request, by_channel),
        "AllBlacklistedDenoms" => run(ctx, request, |ctx, _: QueryAllBlacklistedDenomsRequest| {
            let mut denoms = vec![];
            let mut stored = ctx.prefix_iter(STORE, DENIED_DENOM)?;
            while let Some((key, _)) = stored.next(ctx)? {
                let denom = gostr::from_go_bytes(&key[DENIED_DENOM.len()..]);
                denoms.push(denom.into_owned());
            }
            Ok(QueryAllBlacklistedDenomsResponse { denoms })
        }),
        "AllWhitelistedAddresses" => run(
            ctx,
            request,
            |ctx, _: QueryAllWhitelistedAddressesRequest| {
                let address_pairs = all(ctx, EXEMPT_PAIR)?;
                Ok(QueryAllWhitelistedAddressesResponse { address_pairs })
            },
        ),
        _ => return None,
    })
}

fn all<T: Message + Default>(ctx: &mut Context<'_>, prefix: &[u8]) -> Result<Vec<T>> {
    let mut all = vec![];
    let mut stored = ctx.prefix_iter(STORE, prefix)?;
    while let Some((_, value)) = stored.next(ctx)? {
        all.push(T::decode(value.as_slice()).map_err(|e| go_panic(e.to_string()))?);
    }
    Ok(all)
}

/// The channel or client that a limit is for.
fn place(limit: &RateLimit) -> &str {
    let path = limit.path.as_ref();
    path.map_or("", |path| &path.channel_or_client_id)
}

fn by_channel(
    ctx: &mut Context<'_>,
    query: QueryRateLimitsByChannelOrClientIdRequest,
) -> QResult<QueryAllRateLimitsResponse> {
    let mut rate_limits = all(ctx, RATE_LIMIT)?;
    rate_limits.retain(|limit| place(limit) == query.channel_or_client_id);
    Ok(QueryAllRateLimitsResponse { rate_limits })
}

fn by_chain(
    ctx: &mut Context<'_>,
    query: QueryRateLimitsByChainIdRequest,
) -> QResult<QueryAllRateLimitsResponse> {
    let mut rate_limits = vec![];
    for limit in all(ctx, RATE_LIMIT)? {
        if chain(ctx, place(&limit))?.is_some_and(|chain| chain == query.chain_id) {
            rate_limits.push(limit);
        }
    }
    Ok(QueryAllRateLimitsResponse { rate_limits })
}

/// The chain that a channel or client leads to, if its client is one of
/// 07-tendermint.
fn chain(ctx: &mut Context<'_>, id: &str) -> Result<Option<String>> {
    let mut state = None;
    if let Some(client) = client_of(ctx, id)? {
        state = client::get_client_state(ctx, &client)?;
    }
    if state.is_none() {
        state = client::get_client_state(ctx, id)?;
    }
    let state = state.ok_or_else(|| {
        let log = "Unable to fetch client state from channel or client Id: \
                   unable to determine client state from channelId";
        SdkError::new(STORE, 5, log)
    })?;
    let state = state.unpack::<ClientState>().transpose();
    let state = state.map_err(|e| go_panic(e.to_string()))?;
    Ok(state.map(|state| state.chain_id))
}

fn client_of(ctx: &mut Context<'_>, channel: &str) -> Result<Option<String>> {
    let channel = channel::get_channel(ctx, x_transfer::PORT_ID, channel)?;
    let Some(hop) = channel.and_then(|channel| channel.connection_hops.into_iter().next()) else {
        return Ok(None);
    };
    let connection = connection::get_connection(ctx, &hop)?;
    Ok(connection.map(|connection| connection.client_id))
}
