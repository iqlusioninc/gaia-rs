//! The queries that interchain accounts and light clients can make.

use celestia_proto::Any;
use celestia_proto::ibc::core::client::v1::{
    Height, QueryClientStateRequest, QueryClientStateResponse, QueryConsensusStateRequest,
    QueryConsensusStateResponse, QueryVerifyMembershipResponse,
};
use celestia_proto::ibc::core::connection::v1::{QueryConnectionRequest, QueryConnectionResponse};
use grpc_query::error::{invalid_arg, not_found};
use grpc_query::{Code, QResult, QueryError, decode_request};
use kvstore::GasMeter;
use prost::{Message, Name};
use sdk::Context;
use sdk::error::{go_panic, internal};
use x_ibc::client;
use x_ibc::errors::client as client_errors;
use x_ibc::{connection, height, host};

use super::Status;
use super::light_clients::LightClient;
use super::validate::client_identifier;
use super::{parse_identifier, route_any, tendermint_state};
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
    let missing = || not_found(format!("a consensus state of {id}"));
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
