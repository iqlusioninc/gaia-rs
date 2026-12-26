//! The query that interchain accounts can make.

use celestia_proto::ibc::core::client::v1::{Height, QueryVerifyMembershipResponse};
use grpc_query::error::{invalid_arg, not_found};
use grpc_query::{Code, QResult, QueryError, decode_request};
use kvstore::GasMeter;
use prost::{Message, Name};
use sdk::Context;
use x_ibc::client::{self, Status};
use x_ibc::errors::client as client_errors;
use x_ibc::height;

use super::light_clients::LightClient;
use super::validate::client_identifier;
use super::{parse_identifier, route_any};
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
    if status != Status::Active {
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
