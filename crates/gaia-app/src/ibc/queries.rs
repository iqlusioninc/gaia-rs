//! The queries that interchain accounts and light clients can make, and how
//! those of ibc-go v10 differ from v8, which the shared crate ports.

use celestia_proto::Any;
use celestia_proto::ibc::core::client::v1::{
    Height, QueryClientStateRequest, QueryClientStateResponse, QueryClientStatusRequest,
    QueryClientStatusResponse, QueryConsensusStateRequest, QueryConsensusStateResponse,
    QueryVerifyMembershipResponse,
};
use celestia_proto::ibc::core::connection::v1::{QueryConnectionRequest, QueryConnectionResponse};
use grpc_query::error::{invalid_arg, not_found};
use grpc_query::{Code, QResult, QueryError, decode_request};
use kvstore::GasMeter;
use prost::{Message, Name};
use sdk::Context;
use sdk::error::{go_panic, internal};
use x_ibc::client;
use x_ibc::errors::{channel as channel_errors, client as client_errors};
use x_ibc::{connection, height, host};

use super::light_clients::LightClient;
use super::validate::client_identifier;
use super::{Status, clients};
use super::{parse_identifier, route_any, tendermint_state};
use crate::query::{run, types};
use crate::wasm::{Contracts, settle_out_of_gas};

/// What a byte costs to read, three times, for each byte of a proof.
const PROOF_BYTE_COST: u64 = 9;

#[derive(Clone, PartialEq, Message)]
struct MerklePath {
    #[prost(bytes = "vec", repeated, tag = "1")]
    key_path: Vec<Vec<u8>>,
}

#[derive(Clone, PartialEq, Message)]
struct QueryVerifyMembershipRequest {
    #[prost(string, tag = "1")]
    client_id: String,
    #[prost(bytes = "vec", tag = "2")]
    proof: Vec<u8>,
    #[prost(message, optional, tag = "3")]
    proof_height: Option<Height>,
    #[prost(bytes = "vec", tag = "5")]
    value: Vec<u8>,
    #[prost(uint64, tag = "6")]
    time_delay: u64,
    #[prost(uint64, tag = "7")]
    block_delay: u64,
    #[prost(message, optional, tag = "8")]
    merkle_path: Option<MerklePath>,
}

impl Name for QueryVerifyMembershipRequest {
    /// Not Go's, see the `.proto` file.
    const PACKAGE: &'static str = "ibc.core.client.v10";
    const NAME: &'static str = "QueryVerifyMembershipRequest";
}

/// The answer, if it is such a query.
pub(crate) fn answer(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    path: &str,
    request: &[u8],
) -> Option<QResult<Vec<u8>>> {
    (path == "/ibc.core.client.v1.Query/VerifyMembership")
        .then(|| verify_membership(ctx, contracts, request))
}

types! { "ibc.core.client.v1"
    QueryClientCreatorRequest {
        client_id: String = (string, tag = "1"),
    }
    QueryClientCreatorResponse {
        creator: String = (string, tag = "1"),
    }
}

/// What the queries have in common that are about a client or a channel.
#[derive(Clone, PartialEq, Message)]
struct About {
    /// Or the port.
    #[prost(string, tag = "1")]
    client_id: String,
    #[prost(string, tag = "2")]
    channel_id: String,
}

/// The answer of v10 to a query from outside of the chain. `shared` gives that
/// of v8.
pub(crate) fn answer_outside(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    path: &str,
    request: &[u8],
    shared: impl Fn(&mut Context<'_>, &[u8]) -> QResult<Vec<u8>>,
) -> Option<QResult<Vec<u8>>> {
    match path {
        "/ibc.core.client.v1.Query/ClientCreator" => Some(run(ctx, request, client_creator)),
        "/ibc.core.client.v1.Query/ClientState" => Some(find_client_state(ctx, request)),
        "/ibc.core.client.v1.Query/ConsensusState" => {
            Some(find_consensus_state(ctx, contracts, request))
        }
        "/ibc.core.client.v1.Query/ClientStatus" => Some(client_status(ctx, contracts, request)),
        "/ibc.core.client.v1.Query/ConsensusStates"
        | "/ibc.core.client.v1.Query/ConsensusStateHeights"
        | "/ibc.core.connection.v1.Query/ClientConnections" => Some(shared(ctx, request)),
        "/ibc.core.channel.v1.Query/PacketCommitment"
        | "/ibc.core.channel.v1.Query/PacketCommitments"
        | "/ibc.core.channel.v1.Query/PacketReceipt"
        | "/ibc.core.channel.v1.Query/PacketAcknowledgement"
        | "/ibc.core.channel.v1.Query/PacketAcknowledgements"
        | "/ibc.core.channel.v1.Query/UnreceivedAcks" => {
            Some(of_channel(ctx, path, request, shared))
        }
        _ => answer(ctx, contracts, path, request),
    }
}

/// Unlike in v8, the channel must exist.
fn of_channel(
    ctx: &mut Context<'_>,
    path: &str,
    request: &[u8],
    shared: impl Fn(&mut Context<'_>, &[u8]) -> QResult<Vec<u8>>,
) -> QResult<Vec<u8>> {
    let result = shared(ctx, request);
    if matches!(result, Err(QueryError::Decode(_))) {
        return result;
    }
    let Ok(about) = About::decode(request) else {
        return result;
    };
    let (port, channel) = (&about.client_id, &about.channel_id);
    if host::port_identifier_validator(port).is_err()
        || host::channel_identifier_validator(channel).is_err()
        || ctx.has(super::STORE, &host::channel_key(port, channel))?
    {
        return result;
    }
    // A query for one packet checks its number first.
    let is_checked = !path.ends_with("/UnreceivedAcks");
    if is_checked && matches!(result, Err(QueryError::Status(Code::InvalidArgument, _))) {
        return result;
    }
    let log = format!("port ID ({port}) channel ID ({channel})");
    Err(not_found(channel_errors::channel_not_found(log).log))
}

fn client_creator(
    ctx: &mut Context<'_>,
    query: QueryClientCreatorRequest,
) -> QResult<QueryClientCreatorResponse> {
    client_identifier(&query.client_id).map_err(|e| invalid_arg(e.log))?;
    let creator = clients::creator(ctx, &query.client_id)?;
    let creator = clients::text(&creator)?;
    Ok(QueryClientCreatorResponse { creator })
}

fn client_status(ctx: &mut Context<'_>, contracts: &Contracts, request: &[u8]) -> QResult<Vec<u8>> {
    let request: QueryClientStatusRequest = decode_request(request)?;
    let id = request.client_id.as_str();
    client_identifier(id).map_err(|e| invalid_arg(e.log))?;
    let status = LightClient { contracts, id }.status(ctx)?;
    let status = status.as_str().to_owned();
    Ok(QueryClientStatusResponse { status }.encode_to_vec())
}

/// The same for a light client that is a contract. It can also ask about
/// clients and connections.
pub(crate) fn answer_client(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    path: &str,
    request: &[u8],
) -> Option<crate::wasm::Result<Vec<u8>>> {
    let answer = match path {
        "/ibc.core.client.v1.Query/ClientState" => find_client_state(ctx, request),
        "/ibc.core.client.v1.Query/ConsensusState" => find_consensus_state(ctx, contracts, request),
        "/ibc.core.connection.v1.Query/Connection" => find_connection(ctx, request),
        _ => answer(ctx, contracts, path, request)?,
    };
    // The contract sees the code only, and a status has none.
    Some(answer.map_err(|e| {
        let error = match e {
            QueryError::Sdk(error) => error,
            QueryError::Panic(log) => go_panic(log),
            QueryError::Status(_, log) | QueryError::Plain(log) | QueryError::Decode(log) => {
                internal(log)
            }
        };
        error.into()
    }))
}

fn find_client_state(ctx: &mut Context<'_>, request: &[u8]) -> QResult<Vec<u8>> {
    let request: QueryClientStateRequest = decode_request(request)?;
    let id = request.client_id.as_str();
    client_identifier(id).map_err(|e| invalid_arg(e.log))?;
    let state = client::get_client_state(ctx, id)?;
    let state = state.ok_or_else(|| not_found(client_errors::client_not_found(id).log))?;
    let response = QueryClientStateResponse {
        client_state: Some(state),
        proof: vec![],
        proof_height: Some(client::get_self_height(ctx)?),
    };
    Ok(response.encode_to_vec())
}

fn find_consensus_state(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    request: &[u8],
) -> QResult<Vec<u8>> {
    let request: QueryConsensusStateRequest = decode_request(request)?;
    let id = request.client_id.as_str();
    client_identifier(id).map_err(|e| invalid_arg(e.log))?;
    let missing = || {
        let (revision, height) = (request.revision_number, request.revision_height);
        let log = format!("client-id: {id}, height: {revision}-{height}");
        not_found(client_errors::consensus_state_not_found(log).log)
    };
    let height = if request.latest_height {
        // Go does not tell what is wrong with the client.
        route_any(ctx, id).map_err(|_| missing())?;
        stored_height(ctx, contracts, id)?
    } else if request.revision_height == 0 {
        return Err(invalid_arg("consensus state height cannot be 0"));
    } else {
        Height {
            revision_number: request.revision_number,
            revision_height: request.revision_height,
        }
    };
    let state = ctx.get(super::STORE, &host::full_consensus_state_key(id, &height))?;
    let state = state
        .filter(|state| !state.is_empty())
        .ok_or_else(missing)?;
    let state = Any::decode(state.as_slice()).map_err(|e| go_panic(e.to_string()))?;
    let response = QueryConsensusStateResponse {
        consensus_state: Some(state),
        proof: vec![],
        proof_height: Some(client::get_self_height(ctx)?),
    };
    Ok(response.encode_to_vec())
}

/// `LatestHeight` of the client's module: zero if there is no such client.
fn stored_height(ctx: &mut Context<'_>, contracts: &Contracts, id: &str) -> QResult<Height> {
    let client = LightClient { contracts, id };
    if let Some(client) = client.in_wasm() {
        return Ok(client.stored_height(ctx)?);
    }
    if client.is_localhost() {
        return Ok(client::get_self_height(ctx)?);
    }
    let state = tendermint_state(ctx, id)?;
    Ok(state
        .and_then(|state| state.latest_height)
        .unwrap_or_default())
}

fn find_connection(ctx: &mut Context<'_>, request: &[u8]) -> QResult<Vec<u8>> {
    let request: QueryConnectionRequest = decode_request(request)?;
    let id = request.connection_id.as_str();
    host::connection_identifier_validator(id).map_err(|e| invalid_arg(e.log))?;
    let connection = connection::get_connection(ctx, id)?;
    let response = QueryConnectionResponse {
        connection: Some(connection.ok_or_else(|| not_found(format!("{id}: not found")))?),
        proof: vec![],
        proof_height: Some(client::get_self_height(ctx)?),
    };
    Ok(response.encode_to_vec())
}

fn verify_membership(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    request: &[u8],
) -> QResult<Vec<u8>> {
    let request: QueryVerifyMembershipRequest = decode_request(request)?;
    let id = request.client_id.as_str();
    client_identifier(id).map_err(|e| invalid_arg(e.log))?;
    let client_type = parse_identifier(id).map_err(|e| invalid_arg(e.log))?;
    if [client::LOCALHOST, client::SOLOMACHINE].contains(&client_type) {
        let log = format!(
            "verify membership is disabled for client types [{} {}]",
            client::LOCALHOST,
            client::SOLOMACHINE
        );
        return Err(invalid_arg(client_errors::invalid_client_type(log).log));
    }
    if request.proof.is_empty() {
        return Err(invalid_arg("empty proof"));
    }
    if height::is_zero(&request.proof_height.unwrap_or_default()) {
        return Err(invalid_arg("proof height must be non-zero"));
    }
    if (request.merkle_path.as_ref()).is_none_or(|path| path.key_path.is_empty()) {
        return Err(invalid_arg("empty merkle path"));
    }
    if request.value.is_empty() {
        return Err(invalid_arg("empty value"));
    }

    let branch = ctx.branch();
    let is_proven = prove(ctx, contracts, &request);
    ctx.discard(branch);
    count_twice(ctx)?;
    let success = is_proven?;
    Ok(QueryVerifyMembershipResponse { success }.encode_to_vec())
}

/// Go counts what the branch consumed, also when that ran out of gas. The branch
/// has the same gas meter, so all of the transaction's gas until here counts
/// twice.
fn count_twice(ctx: &mut Context<'_>) -> sdk::Result<()> {
    let mut gas = ctx.gas.consumed();
    if ctx.gas.first_out_of_gas().is_some()
        && let Some(limit) = ctx.gas.limit()
    {
        gas = 2 * settle_out_of_gas(&mut ctx.gas).1;
        ctx.gas = GasMeter::new(limit);
    }
    charge(ctx, gas)
}

fn charge(ctx: &mut Context<'_>, gas: u64) -> sdk::Result<()> {
    const REASON: &str = "verify membership query";
    let charged = ctx.gas.consume(gas, REASON);
    charged.map_err(|_| sdk::error::sdk::out_of_gas(REASON))
}

fn prove(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    request: &QueryVerifyMembershipRequest,
) -> QResult<bool> {
    let id = request.client_id.as_str();
    route_any(ctx, id).map_err(|e| not_found(e.log))?;
    let client = LightClient { contracts, id };
    let status = client.status(ctx)?;
    if status != Status::ACTIVE {
        let log = format!(
            "cannot verify membership using client ({id}) with status {}",
            status.as_str()
        );
        let log = client_errors::client_not_active(log).log;
        return Err(QueryError::Status(Code::FailedPrecondition, log));
    }
    charge(ctx, PROOF_BYTE_COST * request.proof.len() as u64)?;
    let path = request.merkle_path.clone().unwrap_or_default().key_path;
    let verified = client.prove(
        ctx,
        (request.time_delay, request.block_delay),
        (&request.proof, &request.proof_height.unwrap_or_default()),
        path,
        Some(&request.value),
    );
    match verified {
        Ok(()) => Ok(true),
        Err(e) if e.is_panic() || ctx.gas.first_out_of_gas().is_some() => Err(e.into()),
        Err(_) => Ok(false),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use sdk::store::{Kind, MultiStore};
    use sdk::{ExecMode, Header};

    use super::*;

    fn ask(path: &str, request: &About, number: Option<u8>) -> QResult<Vec<u8>> {
        let mut stores = MultiStore::new();
        stores.mount(crate::ibc::STORE, Kind::Iavl).unwrap();
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Check);
        let key = host::channel_key("transfer", "channel-1");
        ctx.set(crate::ibc::STORE, key, vec![1]).unwrap();
        for (id, path) in [("ab-2", "connection-7"), ("ab-2.....", "connection-9")] {
            connection::set_client_connection_paths(ctx, id, &[path.into()]).unwrap();
        }
        let contracts = Contracts::new("nowhere".into());
        let handler = crate::query::shared_router().route(path);
        let mut request = request.encode_to_vec();
        request.extend(number.into_iter().flat_map(|n| [0x18, n]));
        let shared = |ctx: &mut Context<'_>, request: &[u8]| handler.unwrap()(ctx, request);
        answer_outside(ctx, &contracts, path, &request, shared).unwrap()
    }

    fn log(answer: QResult<Vec<u8>>) -> String {
        match answer {
            Err(QueryError::Status(_, log)) => log,
            other => format!("{other:?}"),
        }
    }

    fn about(id: &str, channel: &str) -> About {
        About {
            client_id: id.into(),
            channel_id: channel.into(),
        }
    }

    #[test]
    fn identifiers_can_have_four_characters() {
        let connections = "/ibc.core.connection.v1.Query/ClientConnections";
        assert_eq!(
            log(ask(connections, &about("x", ""), None)),
            "identifier x has invalid length: 1, must be between 4-64 characters: \
             invalid identifier"
        );
        let missing = log(ask(connections, &about("ab-1", ""), None));
        assert!(missing.starts_with("ab-1: "), "{missing}");
        let states = "/ibc.core.client.v1.Query/ConsensusStates";
        assert!(ask(states, &about("ab-1", ""), None).is_ok());
    }

    #[test]
    fn short_client_queries_read_the_original_key() {
        use celestia_proto::ibc::core::connection::v1::QueryClientConnectionsResponse;
        let path = "/ibc.core.connection.v1.Query/ClientConnections";
        for (id, value) in [("ab-2", "connection-7"), ("ab-2.....", "connection-9")] {
            let bytes = ask(path, &about(id, ""), None).unwrap();
            let response = QueryClientConnectionsResponse::decode(bytes.as_slice()).unwrap();
            assert_eq!(response.connection_paths, [value]);
        }
    }

    #[test]
    fn client_errors_preserve_dots_in_the_supplied_identifier() {
        let error = client_identifier("a.....!").unwrap_err();
        assert_eq!(error.codespace, "host");
        assert_eq!(error.code, 2);
        assert!(
            error
                .log
                .starts_with("identifier a.....! must contain only")
        );
    }

    #[test]
    fn packets_need_a_channel() {
        let path = |name| format!("/ibc.core.channel.v1.Query/{name}");
        let missing = "port ID (transfer) channel ID (channel-2): channel not found";
        for name in ["PacketReceipt", "PacketCommitment", "PacketAcknowledgement"] {
            let asked = |channel, n| log(ask(&path(name), &about("transfer", channel), Some(n)));
            assert_eq!(asked("channel-2", 1), missing);
            assert_eq!(asked("channel-2", 0), "packet sequence cannot be 0");
            assert_ne!(asked("channel-1", 1), missing);
        }
        for name in ["PacketCommitments", "PacketAcknowledgements"] {
            let asked = |channel| ask(&path(name), &about("transfer", channel), None);
            assert_eq!(log(asked("channel-2")), missing);
            assert!(asked("channel-1").is_ok());
        }
    }
}
