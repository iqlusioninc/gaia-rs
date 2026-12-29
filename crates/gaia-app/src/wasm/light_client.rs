//! 08-wasm v10: light clients that are `CosmWasm` contracts.
//!
//! A contract keeps its client's state in the store of x/ibc. Clients can be
//! created, updated, upgraded, recovered and moved to other code, and prove what
//! the other chain has.

use blst::BLST_ERROR;
use blst::min_pk::{AggregatePublicKey, PublicKey, Signature};
use celestia_proto::Any;
use celestia_proto::ibc::core::client::v1::Height;
pub(crate) use celestia_proto::ibc::lightclients::wasm::v1::ClientMessage;
use celestia_proto::ibc::lightclients::wasm::v1::{ClientState, ConsensusState};
use cosmwasm_std::{Binary, QueryRequest};
use prost::{Message, Name};
use sdk::error::go_panic;
use sdk::{Context, Result, SdkError};
use serde::Serialize;
use x_ibc::client;
use x_ibc::errors::client as client_errors;
use x_ibc::{height, host};

pub(crate) mod code;
pub(crate) mod queries;

use super::request::Request;
use super::response::{self, ContractResult, Response};
use super::vm::{Contracts, Host, Keys, Owner};
use super::{Env, PINNED_INSTANCE_COST, charge, go_json, nanoseconds, query, vm_gas_left};
use crate::go_json::{self as json, Bytes, List, structs};
use crate::ibc::{self, MsgUpgradeClient, Status, check_later, read_as};

pub(crate) const CLIENT_TYPE: &str = "08-wasm";
/// Has the hashes of the codes that clients may use.
pub(super) const STORE: &str = CLIENT_TYPE;

const BLS_DOMAIN: &[u8] = b"BLS_SIG_BLS12381G2_XMD:SHA-256_SSWU_RO_POP_";
const BLS_MESSAGE_LEN: usize = 32;

/// What the gas of such a call is for.
const SUDO: &str = "Loading CosmWasm module: sudo";

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum QueryMsg<'a> {
    Status {},
    TimestampAtHeight { height: JsonHeight },
    VerifyClientMessage(Update<'a>),
    CheckForMisbehaviour(Update<'a>),
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum SudoMsg<'a> {
    UpdateState(Update<'a>),
    UpdateStateOnMisbehaviour(Update<'a>),
    VerifyMembership(Proof),
    VerifyNonMembership(Proof),
    VerifyUpgradeAndUpdateState(Upgrade),
    MigrateClientStore {},
}

/// `VerifyUpgradeAndUpdateStateMsg`. Go writes states without data as null.
#[derive(Serialize)]
struct Upgrade {
    upgrade_client_state: Option<Binary>,
    upgrade_consensus_state: Option<Binary>,
    proof_upgrade_client: Binary,
    proof_upgrade_consensus_state: Binary,
}

/// `InstantiateMessage`.
#[derive(Serialize)]
struct Create {
    client_state: Binary,
    consensus_state: Binary,
    checksum: Binary,
}

#[derive(Serialize)]
struct Update<'a> {
    client_message: &'a Binary,
}

/// `VerifyMembershipMsg`, or `VerifyNonMembershipMsg` without a value.
#[derive(Serialize)]
struct Proof {
    height: JsonHeight,
    delay_time_period: u64,
    delay_block_period: u64,
    proof: Binary,
    merkle_path: MerklePath,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<Binary>,
}

#[derive(Serialize)]
struct MerklePath {
    key_path: Vec<Binary>,
}

structs! {
    QueryResult = "types.QueryResult" {
        ok: Bytes,
        error: String,
    }
    TimestampResult = "types.TimestampAtHeightResult" {
        timestamp: u64,
    }
    StatusResult = "types.StatusResult" {
        status: String,
    }
    MisbehaviourResult = "types.CheckForMisbehaviourResult" {
        found_misbehaviour: bool,
    }
    UpdateResult = "types.UpdateStateResult" {
        heights: List<UpdatedHeight>,
    }
    UpdatedHeight = "types.Height" {
        revision_number: u64,
        revision_height: u64,
    }
    /// The query of `blsverifier.CustomQuerier`.
    CustomQuery = "blsverifier.CustomQuery" {
        aggregate_verify: Option<AggregateVerify>,
        aggregate: Option<Aggregate>,
    }
    Aggregate = "blsverifier.QueryAggregate" {
        public_keys: List<Bytes>,
    }
    AggregateVerify = "blsverifier.QueryAggregateVerify" {
        public_keys: List<Bytes>,
        signature: Bytes,
        message: Bytes,
    }
}

#[derive(Serialize)]
struct JsonHeight {
    revision_number: u64,
    revision_height: u64,
}

impl From<&Height> for JsonHeight {
    fn from(height: &Height) -> Self {
        Self {
            revision_number: height.revision_number,
            revision_height: height.revision_height,
        }
    }
}

fn description(code: u32) -> &'static str {
    match code {
        4 => "invalid checksum",
        7 => "empty wasm code",
        8 => "wasm code too large",
        9 => "wasm code already exists",
        10 => "wasm checksum not found",
        11 => "execution of sub messages is not allowed",
        12 => "returning events from a contract is not allowed",
        13 => "returning attributes from a contract is not allowed",
        14 => "wasm contract call failed",
        15 => "wasm contract returned invalid response data",
        16 => "wasm contract made invalid state modifications",
        17 => "wasm VM error",
        3 => "invalid data",
        _ => "08-wasm",
    }
}

fn error(code: u32, log: &str) -> SdkError {
    SdkError::new(CLIENT_TYPE, code, format!("{log}: {}", description(code)))
}

/// What a contract that may change its client returned: only data is allowed.
fn check_response(result: ContractResult<Response>, state: &ClientState) -> Result<Vec<u8>> {
    let response = result.map_err(|e| error(14, &e))?.ok_or_else(|| {
        go_panic("runtime error: invalid memory address or nil pointer dereference")
    })?;
    for (code, is_empty) in [
        (11, response.messages.0.is_empty()),
        (12, response.events.0.is_empty()),
        (13, response.attributes.0.is_empty()),
    ] {
        if !is_empty {
            let checksum = hex::encode(&state.checksum);
            return Err(error(code, &format!("checksum ({checksum})")));
        }
    }
    Ok(response.data.into_vec())
}

pub(crate) fn is_state(any: &Any) -> bool {
    any.type_url == ClientState::type_url()
}

/// The module's `GetClientState`.
fn client_state(ctx: &mut Context<'_>, id: &str) -> Result<Option<ClientState>> {
    let Some(any) = client::get_client_state(ctx, id)? else {
        return Ok(None);
    };
    if !is_state(&any) {
        // The Tendermint module's client, as a substitute for one of this module.
        let log = "cannot convert *tendermint.ClientState into *types.ClientState";
        return Err(go_panic(log));
    }
    ClientState::decode(any.value.as_slice())
        .map(Some)
        .map_err(|e| go_panic(e.to_string()))
}

/// A client that runs in a contract.
#[derive(Clone, Copy)]
pub(crate) struct WasmClient<'a> {
    pub(crate) contracts: &'a Contracts,
    pub(crate) id: &'a str,
}

/// What a contract returned, or why it failed. The error may be one that Go
/// ignores, unlike one of the outer result.
type Called<T> = Result<core::result::Result<T, SdkError>>;

/// How wasmvm reads what a contract returned.
type Read<R> = fn(&[u8]) -> json::Result<R>;

impl WasmClient<'_> {
    pub(crate) fn state(self, ctx: &mut Context<'_>) -> Result<ClientState> {
        client_state(ctx, self.id)?.ok_or_else(|| client_errors::client_not_found(self.id))
    }

    /// Calls the contract's `entry` with a JSON message.
    fn call<R>(
        self,
        ctx: &mut Context<'_>,
        state: &ClientState,
        message: &impl Serialize,
        entry: (&'static str, Entry),
        read: Read<R>,
    ) -> Called<R> {
        let message = go_json(message).map_err(|failure| failure.error)?;
        self.call_raw(ctx, state, &message, entry, read)
    }

    fn call_raw<R>(
        self,
        ctx: &mut Context<'_>,
        state: &ClientState,
        message: &[u8],
        entry: (&'static str, Entry),
        read: Read<R>,
    ) -> Called<R> {
        let keys = Keys::of_client(self.id);
        self.call_with(ctx, state, message, entry, keys, read)
    }

    /// Calls the contract with other storage.
    fn call_with<R>(
        self,
        ctx: &mut Context<'_>,
        state: &ClientState,
        message: &[u8],
        (reason, entry): (&'static str, Entry),
        keys: Keys,
        read: Read<R>,
    ) -> Called<R> {
        // Unlike in wasmd, this is before the cost of loading the contract.
        let gas_limit = vm_gas_left(ctx)?;
        if nanoseconds(ctx) < 0 {
            return Err(go_panic("block (unix) time must never be negative "));
        }
        let env = Env::new(ctx, None, self.id.to_owned());
        let env = go_json(&env).map_err(|failure| failure.error)?;
        charge(ctx, PINNED_INSTANCE_COST, reason)?;
        let result = Host::new(ctx, Owner::LightClient(self.contracts), keys).run(
            &state.checksum,
            gas_limit,
            |vm| match entry {
                Entry::Create => {
                    let info = br#"{"sender":"","funds":[]}"#;
                    cosmwasm_vm::call_instantiate_raw(vm, &env, info, message)
                }
                Entry::Query => cosmwasm_vm::call_query_raw(vm, &env, message),
                Entry::Sudo => cosmwasm_vm::call_sudo_raw(vm, &env, message),
                Entry::Migrate => cosmwasm_vm::call_migrate_raw(vm, &env, message),
            },
            read,
        )?;
        Ok(result.map_err(|e| error(17, &e)))
    }

    /// `WasmQuery`.
    fn query(
        self,
        ctx: &mut Context<'_>,
        state: &ClientState,
        message: &QueryMsg<'_>,
    ) -> Called<Vec<u8>> {
        const REASON: &str = "Loading CosmWasm module: query";
        let answer = match self.call(
            ctx,
            state,
            message,
            (REASON, Entry::Query),
            json::read_as::<QueryResult>,
        )? {
            Ok(answer) => answer,
            Err(e) => return Ok(Err(e)),
        };
        if !answer.error.is_empty() {
            return Ok(Err(error(14, &answer.error)));
        }
        Ok(Ok(answer.ok.into_vec()))
    }

    /// `WasmSudo`.
    fn sudo(
        self,
        ctx: &mut Context<'_>,
        state: &ClientState,
        message: &SudoMsg<'_>,
    ) -> Result<Vec<u8>> {
        let result = self.call(ctx, state, message, (SUDO, Entry::Sudo), response::read)??;
        self.finish(ctx, state, result)
    }

    /// `VerifyUpgradeAndUpdateState`: the contract checks that the old chain has
    /// the new states, and takes them over.
    pub(crate) fn upgrade(self, ctx: &mut Context<'_>, msg: &MsgUpgradeClient) -> Result<()> {
        let new: ClientState =
            read_as(msg.client_state.as_ref()).map_err(client_errors::invalid_client)?;
        let consensus: ConsensusState =
            read_as(msg.consensus_state.as_ref()).map_err(client_errors::invalid_consensus)?;
        let state = self.state(ctx)?;
        let [latest, last] = [&new, &state].map(|state| state.latest_height.unwrap_or_default());
        check_later(&latest, &last)?;
        let optional = |data: Vec<u8>| (!data.is_empty()).then(|| Binary::new(data));
        let message = SudoMsg::VerifyUpgradeAndUpdateState(Upgrade {
            upgrade_client_state: optional(new.data),
            upgrade_consensus_state: optional(consensus.data),
            proof_upgrade_client: Binary::from(msg.proof_upgrade_client.as_slice()),
            proof_upgrade_consensus_state: Binary::from(
                msg.proof_upgrade_consensus_state.as_slice(),
            ),
        });
        self.sudo(ctx, &state, &message).map(drop)
    }

    /// The light client module's `RecoverClient`: the contract goes on from the
    /// state of another client, which it can read.
    pub(crate) fn recover(self, ctx: &mut Context<'_>, substitute: &str) -> Result<()> {
        let state = self.state(ctx)?;
        let other = client_state(ctx, substitute)?
            .ok_or_else(|| client_errors::client_not_found(substitute))?;
        if state.checksum != other.checksum {
            let [ours, theirs] = [&state, &other].map(|state| hex::encode(&state.checksum));
            return Err(client_errors::invalid_client(format!(
                "expected checksums to be equal: expected {ours}, got {theirs}"
            )));
        }
        let message = go_json(&SudoMsg::MigrateClientStore {}).map_err(|failure| failure.error)?;
        let keys = Keys::for_recovery(self.id, substitute);
        let entry = (SUDO, Entry::Sudo);
        let result = self.call_with(ctx, &state, &message, entry, keys, response::read)??;
        self.finish(ctx, &state, result).map(drop)
    }

    /// The light client module's `Initialize`, after its checks that the router
    /// made already.
    pub(crate) fn create(self, ctx: &mut Context<'_>, state: &Any, consensus: &Any) -> Result<()> {
        const REASON: &str = "Loading CosmWasm module: instantiate";
        let state: ClientState = crate::router::decode(state)?;
        let consensus: ConsensusState = crate::router::decode(consensus)?;
        if !code::is_stored(ctx, &state.checksum)? {
            let checksum = hex::encode(&state.checksum);
            let log = format!("checksum ({checksum}) has not been previously stored");
            return Err(error(4, &log));
        }
        let message = Create {
            client_state: Binary::from(state.data.as_slice()),
            consensus_state: Binary::from(consensus.data),
            checksum: Binary::from(state.checksum.as_slice()),
        };
        let result = self.call(
            ctx,
            &state,
            &message,
            (REASON, Entry::Create),
            response::read,
        )??;
        self.finish(ctx, &state, result).map(drop)
    }

    /// Checks what a contract returned and did to its client.
    fn finish(
        self,
        ctx: &mut Context<'_>,
        state: &ClientState,
        result: ContractResult<Response>,
    ) -> Result<Vec<u8>> {
        let data = check_response(result, state)?;
        let after = self.state_after_call(ctx)?;
        if after.checksum != state.checksum {
            let [before, after] = [state, &after].map(|state| hex::encode(&state.checksum));
            let log = format!("expected checksum {before}, got {after}");
            return Err(error(16, &log));
        }
        Ok(data)
    }

    /// `validatePostExecutionClientState`.
    fn state_after_call(self, ctx: &mut Context<'_>) -> Result<ClientState> {
        let key = host::full_client_state_key(self.id);
        let state = ctx.get(x_ibc::STORE_KEY, &key)?.unwrap_or_default();
        if state.is_empty() {
            return Err(error(16, "light client not found"));
        }
        let any: Any = read_state("google.protobuf.Any", &state)?;
        if any.type_url != ClientState::type_url() {
            let expected = "expected client state type *types.ClientState, got";
            let log = match any.type_url.as_str() {
                "" => format!("{expected} <nil>"),
                tendermint @ "/ibc.lightclients.tendermint.v1.ClientState" => {
                    txdecode::gogo_unmarshal(tendermint.trim_start_matches('/'), &any.value)
                        .map_err(|e| error(16, &e))?;
                    format!("{expected} *tendermint.ClientState")
                }
                // Gaia does not know solo machines either.
                other => format!(
                    "no concrete type registered for type URL {other} against interface \
                     *exported.ClientState"
                ),
            };
            return Err(error(16, &log));
        }
        read_state(ClientState::type_url().trim_start_matches('/'), &any.value)
    }

    pub(crate) fn status(self, ctx: &mut Context<'_>) -> Result<Status> {
        let Some(state) = client_state(ctx, self.id)? else {
            return Ok(Status::UNKNOWN);
        };
        if !code::is_stored(ctx, &state.checksum)? {
            return Ok(Status::UNAUTHORIZED);
        }
        let Ok(answer) = self.query(ctx, &state, &QueryMsg::Status {})? else {
            return Ok(Status::UNKNOWN);
        };
        let Ok(result) = json::read_as::<StatusResult>(&answer) else {
            return Ok(Status::UNKNOWN);
        };
        Ok(Status::new(result.status))
    }

    /// `GetClientLatestHeight`.
    pub(crate) fn latest_height(self, ctx: &mut Context<'_>) -> Result<Height> {
        ibc::route_to(ctx, self.id, CLIENT_TYPE)?;
        self.stored_height(ctx)
    }

    /// The light client module's `LatestHeight`.
    pub(crate) fn stored_height(self, ctx: &mut Context<'_>) -> Result<Height> {
        let state = client_state(ctx, self.id)?;
        Ok(state.and_then(|s| s.latest_height).unwrap_or_default())
    }

    /// `GetClientTimestampAtHeight`, in nanoseconds.
    pub(crate) fn timestamp_at_height(self, ctx: &mut Context<'_>, height: &Height) -> Result<u64> {
        ibc::route_to(ctx, self.id, CLIENT_TYPE)?;
        let state = self.state(ctx)?;
        let message = QueryMsg::TimestampAtHeight {
            height: height.into(),
        };
        let answer = self
            .query(ctx, &state, &message)?
            .map_err(|e| e.wrap(format!("height ({})", height::to_string(height))))?;
        let result: TimestampResult = json::read_as(&answer).map_err(|e| {
            let log = format!(
                "failed to unmarshal result of wasm query: {}",
                e.into_text()
            );
            error(15, &log)
        })?;
        Ok(result.timestamp)
    }

    /// Checks that the client is active, before `doing` something with it.
    pub(crate) fn check(self, ctx: &mut Context<'_>, doing: &str) -> Result<()> {
        ibc::route_to(ctx, self.id, CLIENT_TYPE)?;
        let status = self.status(ctx)?;
        ibc::check_active(doing, self.id, &status)
    }

    /// The light client module's `VerifyMembership`: proves that the other
    /// chain has `value` at `path`, or nothing (`VerifyNonMembership`). The
    /// delays are for the contract to check.
    pub(crate) fn prove(
        self,
        ctx: &mut Context<'_>,
        (delay, block_delay): (u64, u64),
        (proof, height): (&[u8], &Height),
        path: Vec<Vec<u8>>,
        value: Option<&[u8]>,
    ) -> Result<()> {
        let state = self.state(ctx)?;
        let latest = state.latest_height.unwrap_or_default();
        if height::lt(&latest, height) {
            return Err(x_ibc::errors::ibc::invalid_height(format!(
                "client state height < proof height ({} < {}), please ensure the client has \
                 been updated",
                height::go_fmt_d(&latest),
                height::go_fmt_d(height)
            )));
        }
        let is_present = value.is_some();
        let proof = Proof {
            height: height.into(),
            delay_time_period: delay,
            delay_block_period: block_delay,
            proof: Binary::from(proof),
            merkle_path: MerklePath {
                key_path: path.into_iter().map(Binary::new).collect(),
            },
            value: value.map(Binary::from),
        };
        let message = if is_present {
            SudoMsg::VerifyMembership(proof)
        } else {
            SudoMsg::VerifyNonMembership(proof)
        };
        self.sudo(ctx, &state, &message).map(drop)
    }

    /// `VerifyClientMessage`.
    pub(crate) fn verify_message(
        self,
        ctx: &mut Context<'_>,
        message: &ClientMessage,
    ) -> Result<()> {
        let state = self.state(ctx)?;
        let client_message = &Binary::from(&*message.data);
        let verify = QueryMsg::VerifyClientMessage(Update { client_message });
        self.query(ctx, &state, &verify)?.map(drop)
    }

    /// `UpdateState`, which panics for any error.
    pub(crate) fn update_state(
        self,
        ctx: &mut Context<'_>,
        message: &ClientMessage,
    ) -> Result<Vec<Height>> {
        let state = self.state(ctx).map_err(panics)?;
        let client_message = &Binary::from(&*message.data);
        let update = SudoMsg::UpdateState(Update { client_message });
        let result = self.sudo(ctx, &state, &update).map_err(panics)?;
        let result: UpdateResult =
            json::read_as(&result).map_err(|e| panics(error(15, &e.into_text())))?;
        let heights = result.heights.0.into_iter().map(|h| Height {
            revision_number: h.revision_number,
            revision_height: h.revision_height,
        });
        Ok(heights.collect())
    }

    /// Verifies a client message and updates the client. Returns the new
    /// heights, or `None` if the message proves misbehaviour.
    pub(crate) fn update(
        self,
        ctx: &mut Context<'_>,
        message: &ClientMessage,
    ) -> Result<Option<Vec<Height>>> {
        // Go loads the state again for each step, which costs gas.
        self.verify_message(ctx, message)?;

        let client_message = &Binary::from(&*message.data);
        let state = self.state(ctx)?;
        let check = QueryMsg::CheckForMisbehaviour(Update { client_message });
        let misbehaves = match self.query(ctx, &state, &check)? {
            Ok(answer) => json::read_as::<MisbehaviourResult>(&answer)
                .is_ok_and(|result| result.found_misbehaviour),
            Err(_) => false,
        };

        if misbehaves {
            let state = self.state(ctx)?;
            let update = SudoMsg::UpdateStateOnMisbehaviour(Update { client_message });
            self.sudo(ctx, &state, &update).map_err(panics)?;
            return Ok(None);
        }
        self.update_state(ctx, message).map(Some)
    }
}

/// An error that Go panics with.
fn panics(e: SdkError) -> SdkError {
    if e.is_panic() {
        return e;
    }
    go_panic(format!("{} [{MODULE}/{}]", e.log, place(&e)))
}

#[derive(Clone, Copy)]
enum Entry {
    Create,
    Query,
    Sudo,
    Migrate,
}

/// ibc-go's module for these clients, where Go says that an error is from.
const MODULE: &str = "cosmos/ibc-go/modules/light-clients/08-wasm/v10@v10.5.0";

/// Where ibc-go makes an error of a contract that updates its client. It panics
/// with some of them, and then this is in the text.
fn place(error: &SdkError) -> &'static str {
    match error.code {
        14 => "keeper/contract_keeper.go:151",
        15 => "light_client_module.go:189",
        16 if error.log.starts_with("expected checksum ") => "keeper/contract_keeper.go:165",
        16 if error.log.starts_with("light client not found: ") => "keeper/contract_keeper.go:226",
        16 if error.log.starts_with("expected client state type ") => {
            "keeper/contract_keeper.go:236"
        }
        16 => "keeper/contract_keeper.go:231",
        17 => "keeper/contract_keeper.go:148",
        _ => "keeper/contract_keeper.go:155",
    }
}

/// Reads a part of what a contract stored as its client.
fn read_state<M: Message + Default>(name: &str, state: &[u8]) -> Result<M> {
    let state = txdecode::gogo_unmarshal(name, state).map_err(|e| error(16, &e))?;
    M::decode(state.as_slice()).map_err(|e| error(16, &e.to_string()))
}

fn check_data(data: &[u8]) -> Result<()> {
    if data.is_empty() {
        return Err(error(3, "data cannot be empty"));
    }
    Ok(())
}

/// `ClientState.Validate`.
pub(crate) fn validate_state(state: &Any) -> Result<()> {
    let state: ClientState = crate::router::decode(state)?;
    check_data(&state.data)?;
    code::validate_checksum(&state.checksum)
}

/// `ConsensusState.ValidateBasic`.
pub(crate) fn validate_consensus(state: &Any) -> Result<()> {
    let state: ConsensusState = crate::router::decode(state)?;
    check_data(&state.data)
}

/// The message of 08-wasm in a `MsgUpdateClient`, with its `ValidateBasic`.
pub(crate) fn client_message(any: Option<&Any>) -> Result<Option<ClientMessage>> {
    let Some(any) = any.filter(|any| any.type_url == ClientMessage::type_url()) else {
        return Ok(None);
    };
    let message: ClientMessage = crate::router::decode(any)?;
    check_data(&message.data)?;
    Ok(Some(message))
}

/// `QueryPlugins.HandleQuery`, with Gaia's plugins.
pub(super) fn answer(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    request: Request,
) -> super::Result<Vec<u8>> {
    match request.map(|query| query.request) {
        Ok(QueryRequest::Custom(request)) => verify_bls(&request),
        #[expect(deprecated, reason = "wasmvm still names it so")]
        Ok(QueryRequest::Stargate { path, data }) => {
            let answer = ibc::queries::answer_client(ctx, contracts, &path, &data);
            answer.unwrap_or_else(|| {
                Err(query::not_allowed(format!(
                    "'{path}' path is not allowed from the contract"
                )))
            })
        }
        _ => Err(query::not_allowed("Unsupported query request".into())),
    }
}

/// `blsverifier.CustomQuerier`. Contracts see only that there is an error.
fn verify_bls(query: &[u8]) -> super::Result<Vec<u8>> {
    let failed = || sdk::error::internal("a query about BLS signatures failed");
    let query: CustomQuery = json::read_as(query).map_err(|_| failed())?;
    if let Some(query) = query.aggregate {
        let key = aggregate(query.public_keys).ok_or_else(failed)?;
        return go_json(&Binary::from(&key.compress()));
    }
    let query = query.aggregate_verify.ok_or_else(failed)?;
    let message = query.message.into_vec();
    if message.len() != BLS_MESSAGE_LEN {
        return Err(failed().into());
    }
    let key = aggregate(query.public_keys).ok_or_else(failed)?;
    let signature = Signature::uncompress(&query.signature.into_vec())
        .and_then(|signature| signature.validate(false).map(|()| signature))
        .map_err(|_| failed())?;
    let result = signature.verify(false, &message, BLS_DOMAIN, &[], &key, false);
    go_json(&(result == BLST_ERROR::BLST_SUCCESS))
}

/// Prysm's `AggregatePublicKeys`.
fn aggregate(keys: List<Bytes>) -> Option<PublicKey> {
    let mut valid = vec![];
    for key in keys.0 {
        let key = PublicKey::uncompress(&key.into_vec()).ok()?;
        key.validate().ok()?;
        valid.push(key);
    }
    let keys: Vec<&PublicKey> = valid.iter().collect();
    let aggregate = AggregatePublicKey::aggregate(&keys, false).ok()?;
    Some(aggregate.to_public_key())
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

    use blst::min_pk::{AggregateSignature, SecretKey};
    use cosmwasm_std::SystemError;
    use sdk::store::{Kind, MultiStore};
    use sdk::{ExecMode, Header};
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};

    use super::super::FailureKind;
    use super::*;

    pub(crate) const ID: &str = "08-wasm-7";

    fn keys() -> Vec<SecretKey> {
        let key = |n| SecretKey::key_gen(&[n; 32], &[]).unwrap();
        vec![key(1), key(2), key(3)]
    }

    fn public_keys(keys: &[SecretKey]) -> Vec<Binary> {
        let public = |key: &SecretKey| Binary::from(&key.sk_to_pk().compress());
        keys.iter().map(public).collect()
    }

    fn ask(query: Value) -> super::super::Result<Vec<u8>> {
        verify_bls(&serde_json::to_vec(&query).unwrap())
    }

    #[test]
    fn verifies_aggregate_signatures() {
        let keys = keys();
        let message = [9; 32];
        let signatures: Vec<_> = keys
            .iter()
            .map(|key| key.sign(&message, BLS_DOMAIN, &[]))
            .collect();
        let signatures: Vec<_> = signatures.iter().collect();
        let signature = AggregateSignature::aggregate(&signatures, true).unwrap();
        let signature = Binary::from(&signature.to_signature().compress());
        let query = |keys: &[SecretKey], message: &[u8]| {
            ask(json!({"aggregate_verify": {
                "public_keys": public_keys(keys),
                "signature": signature,
                "message": Binary::from(message),
            }}))
        };
        assert_eq!(query(&keys, &message).unwrap(), b"true");
        assert_eq!(query(&keys, &[8; 32]).unwrap(), b"false");
        assert_eq!(query(&keys[..2], &message).unwrap(), b"false");

        // Contracts see the same for every error.
        for failure in [
            query(&keys, &[9; 31]).unwrap_err(),
            query(&[], &message).unwrap_err(),
        ] {
            assert_eq!(failure.into_text(), "codespace: undefined, code: 1");
        }
    }

    #[test]
    fn aggregates_public_keys() {
        let one = public_keys(&keys()[..1]);
        let answer = ask(json!({"aggregate": {"public_keys": one}})).unwrap();
        assert_eq!(answer, serde_json::to_vec(&one[0]).unwrap());
        let mut infinity = [0; 48];
        infinity[0] = 0xc0;
        let keys = [Binary::from(&infinity)];
        ask(json!({"aggregate": {"public_keys": keys}})).unwrap_err();
    }

    #[test]
    fn refuses_other_queries() {
        let request = json!({"bank": {"supply": {"denom": "uatom"}}});
        let request = Ok(super::super::request::Query {
            request: serde_json::from_value(request).unwrap(),
            is_without_key: false,
        });
        let refused = with_client("", |ctx, client, _| answer(ctx, client.contracts, request));
        let failure = refused.unwrap_err();
        let kind = "Unsupported query request".to_owned();
        assert!(matches!(
            failure.kind,
            FailureKind::System(SystemError::UnsupportedRequest { kind: k }) if k == kind
        ));
    }

    /// Runs `check` on a client whose contract gives `response` to every call.
    fn with_client<T>(
        response: &str,
        check: impl FnOnce(&mut Context<'_>, WasmClient<'_>, &ClientState) -> T,
    ) -> T {
        with_code(&super::super::tests::code(response), check)
    }

    /// A chain with a client that has this code and the height 1-9.
    pub(crate) fn with_code<T>(
        code: &[u8],
        check: impl FnOnce(&mut Context<'_>, WasmClient<'_>, &ClientState) -> T,
    ) -> T {
        crate::configure_shared_crates().unwrap();
        sdk::version::set_app_version(12);
        let checksum = Sha256::digest(code).to_vec();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(STORE)).unwrap();
        let file = dir.path().join(STORE).join(hex::encode(&checksum));
        std::fs::write(file, code).unwrap();

        let mut stores = MultiStore::new();
        let stores_used = [
            STORE,
            x_ibc::STORE_KEY,
            x_auth::STORE_KEY,
            x_bank::STORE_KEY,
            x_transfer::STORE_KEY,
            "ratelimit",
        ];
        for store in stores_used {
            stores.mount(store, Kind::Iavl).unwrap();
        }
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        let state = ClientState {
            checksum: checksum.clone(),
            latest_height: Some(Height {
                revision_number: 1,
                revision_height: 9,
            }),
            ..ClientState::default()
        };
        let stored = celestia_proto::Any::pack(&state).encode_to_vec();
        ctx.set(x_ibc::STORE_KEY, host::full_client_state_key(ID), stored)
            .unwrap();
        ctx.set(STORE, [&[0], checksum.as_slice()].concat(), vec![])
            .unwrap();
        let contracts = &Contracts::new(dir.path().to_owned());
        check(ctx, WasmClient { contracts, id: ID }, &state)
    }

    /// Go's JSON of these messages.
    #[test]
    fn proofs_are_sent_as_go_does() {
        let proof = |revision_number, value: Option<&[u8]>| Proof {
            height: JsonHeight {
                revision_number,
                revision_height: 8,
            },
            delay_time_period: 0,
            delay_block_period: 0,
            proof: Binary::from(&[1]),
            merkle_path: MerklePath {
                key_path: vec![Binary::from(b"ibc"), Binary::from(&[255])],
            },
            value: value.map(Binary::from),
        };
        let json = |message| serde_json::to_string(&message).unwrap();
        assert_eq!(
            json(SudoMsg::VerifyMembership(proof(0, Some(&[2, 3])))),
            concat!(
                r#"{"verify_membership":{"height":{"revision_number":0,"revision_height":8},"delay_time_period":0,"delay_block_period":0,"#,
                r#""proof":"AQ==","merkle_path":{"key_path":["aWJj","/w=="]},"value":"AgM="}}"#
            )
        );
        assert_eq!(
            json(SudoMsg::VerifyNonMembership(proof(1, None))),
            concat!(
                r#"{"verify_non_membership":{"height":{"revision_number":1,"revision_height":8},"delay_time_period":0,"delay_block_period":0,"#,
                r#""proof":"AQ==","merkle_path":{"key_path":["aWJj","/w=="]}}}"#
            )
        );
    }

    fn update(response: &str) -> Result<Vec<u8>> {
        let client_message = &Binary::new(vec![1]);
        let message = SudoMsg::UpdateState(Update { client_message });
        with_client(response, |ctx, client, state| {
            client.sudo(ctx, state, &message)
        })
    }

    #[test]
    fn reads_the_status() {
        let active = Binary::new(br#"{"status":"Active"}"#.to_vec());
        let response = json!({ "ok": active }).to_string();
        with_client(&response, |ctx, client, state| {
            assert_eq!(client.status(ctx).unwrap(), Status::ACTIVE);
            let key = [&[0], state.checksum.as_slice()].concat();
            ctx.delete(STORE, &key).unwrap();
            assert_eq!(client.status(ctx).unwrap(), Status::UNAUTHORIZED);
        });
        with_client(r#"{"error":"broken"}"#, |ctx, client, _| {
            assert_eq!(client.status(ctx).unwrap(), Status::UNKNOWN);
        });
    }

    #[test]
    fn allows_only_data_in_a_response() {
        let with = |field: &str, value: Value| {
            let mut response =
                json!({"messages": [], "attributes": [], "events": [], "data": "AQ=="});
            response[field] = value;
            update(&json!({ "ok": response }).to_string())
        };
        assert_eq!(with("data", json!("AQ==")).unwrap(), [1]);
        let events = json!([{"type": "event", "attributes": []}]);
        assert_eq!(with("events", events).unwrap_err().code, 12);
        let attributes = json!([{"key": "a", "value": "b"}]);
        assert_eq!(with("attributes", attributes).unwrap_err().code, 13);
        let error = update(r#"{"error":"broken"}"#).unwrap_err();
        assert_eq!((error.codespace, error.code), (CLIENT_TYPE, 14));
        assert_eq!(error.log, "broken: wasm contract call failed");
    }

    #[test]
    fn answers_as_go_does() {
        let fixtures = include_str!("../../testdata/light_client_queries.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }

    #[test]
    fn clients_answer_oddly_as_in_gaia() {
        let fixtures = include_str!("../../testdata/contract_clients.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }
}
