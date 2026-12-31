//! ABCI `Query`: what wallets, relayers and light clients read from the state
//! of a committed height.
//!
//! A query has two parts. [`App::prepare_query`] needs the app, and is short.
//! [`Query::answer`] does the work on a view of the state that does not change,
//! so that no block has to wait for it.

mod types;

pub(crate) use types::{run, types};

use std::collections::HashSet;
use std::path::Path;
use std::sync::{LazyLock, Mutex, PoisonError};

use celestia_core_proto::abci::{RequestQuery, ResponseQuery};
use celestia_core_proto::tendermint::crypto::{ProofOp, ProofOps};
use celestia_proto::Any;
use celestia_proto::cosmos::base::abci::v1beta1::{GasInfo, Result as TxResult, TxMsgData};
use celestia_proto::cosmos::gov;
use celestia_proto::cosmos::tx::v1beta1::SimulateResponse;
use grpc_query::util::decode;
use grpc_query::{Code, QResult, QueryError};
use kvstore::unwind::{self, Unwind};
use multistore::VersionPin;
use prost::Message;
use protobuf_wkt::Timestamp;
use sdk::error::sdk as errors;
use sdk::store::MultiStore;
use sdk::{Context, ExecMode, Header, Result, SdkError};

use crate::wasm::{self, Contracts};
use crate::{
    App, CODESPACE, Checks, SHARED_MODULE_RULES, UNSUPPORTED, evidence, feemarket, ibc, ibc_v2,
    interchain, liquid, mint, ratelimit, sdk_messages, tokenfactory, transfer,
};

/// Interchain accounts, contracts and external callers use the same host.
pub(crate) fn shared_router() -> &'static grpc_query::Router {
    grpc_query::router_with_ibc_host(ibc::HOST)
}

/// The services of the shared crates that answer as Gaia does.
const SHARED: &[&str] = &[
    "/cosmos.auth.v1beta1.Query/",
    "/cosmos.authz.v1beta1.Query/",
    "/cosmos.bank.v1beta1.Query/",
    "/cosmos.consensus.v1.Query/",
    "/cosmos.distribution.v1beta1.Query/",
    "/cosmos.feegrant.v1beta1.Query/",
    "/cosmos.gov.v1.Query/",
    "/cosmos.gov.v1beta1.Query/",
    "/cosmos.slashing.v1beta1.Query/",
    "/cosmos.staking.v1beta1.Query/",
    "/cosmos.upgrade.v1beta1.Query/",
    "/ibc.applications.interchain_accounts.host.v1.Query/",
    "/ibc.core.channel.v1.Query/",
    "/ibc.core.client.v1.Query/",
    "/ibc.core.connection.v1.Query/",
];

/// The queries that a node of Gaia knows, from `testdata/query_paths_test.go`.
static KNOWN: LazyLock<HashSet<&str>> =
    LazyLock::new(|| include_str!("query/paths.txt").lines().collect());

types! { "cosmwasm.wasm.v1"
    QueryWasmLimitsConfigRequest {}
    QueryWasmLimitsConfigResponse {
        config: String = (string, tag = "1"),
    }
}

/// Estimates the gas of a transaction.
const SIMULATE: &str = "/cosmos.tx.v1beta1.Service/Simulate";

/// `time.Time{}`, the year 1. A height from a snapshot has it in Go.
const NO_TIME: Timestamp = Timestamp {
    seconds: cosmos_sdk_types::time::GO_ZERO_UNIX_SECONDS,
    nanos: 0,
};

/// What answers queries apart from the state: the contracts' code.
#[derive(Debug)]
pub struct Queries {
    contracts: Mutex<Contracts>,
}

impl Queries {
    /// `dir` is that of the state.
    #[must_use]
    pub fn new(dir: &Path) -> Self {
        Self {
            contracts: Mutex::new(Contracts::new(dir.to_owned())),
        }
    }
}

/// A query that [`App::prepare_query`] has looked at.
#[derive(Debug)]
pub struct Query {
    request: RequestQuery,
    work: Work,
    /// Keeps the height from being pruned.
    _pin: Option<VersionPin>,
}

#[derive(Debug)]
enum Work {
    Done(ResponseQuery),
    /// For a module.
    Module(Box<View>),
    /// For the mempool's state, whatever height is asked for.
    Simulate(Checks),
    /// `/key` in a store.
    Key(Box<KeyQuery>),
    /// `/subspace` in a store: all keys with a prefix, of the last height.
    Subspace(iavl::ImmutableTree),
}

/// The state at a height.
#[derive(Debug)]
struct View {
    stores: MultiStore,
    header: Header,
}

#[derive(Debug)]
struct KeyQuery {
    store: String,
    /// Without one if the store does not have the height.
    tree: Option<iavl::ImmutableTree>,
    /// If a proof is wanted.
    commit: Option<multistore::CommitInfo>,
}

/// `kv.Pairs`.
#[derive(Clone, PartialEq, Message)]
struct Pairs {
    #[prost(message, repeated, tag = "1")]
    pairs: Vec<Pair>,
}

#[derive(Clone, PartialEq, Message)]
struct Pair {
    #[prost(bytes = "vec", tag = "1")]
    key: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    value: Vec<u8>,
}

/// `QueryResult`.
fn failed(error: &SdkError) -> ResponseQuery {
    ResponseQuery {
        code: error.code,
        codespace: error.codespace.to_owned(),
        log: error.log.clone(),
        ..ResponseQuery::default()
    }
}

/// An answer that only gaia-rs gives.
fn refused(log: String) -> SdkError {
    SdkError::new(CODESPACE, 1, log)
}

/// The errors of cosmossdk.io/store.
fn store_error(code: u32, log: &str, description: &str) -> SdkError {
    SdkError::new("store", code, format!("{log}: {description}"))
}

fn unknown_to_store(log: &str) -> SdkError {
    store_error(4, log, "unknown request")
}

fn broken(error: impl core::fmt::Display) -> SdkError {
    store_error(5, &error.to_string(), "internal logic error")
}

fn check_proof_height(height: i64) -> Result<()> {
    if height <= 1 {
        return Err(errors::invalid_request(
            "cannot query with proof when height <= 1; please provide a valid height",
        ));
    }
    Ok(())
}

impl App {
    /// The part of `Query` that needs the app. Only contracts and light clients
    /// see the `chain_id`.
    #[must_use]
    pub fn prepare_query(&self, chain_id: &str, mut request: RequestQuery) -> Query {
        if request.height == 0 {
            request.height = self.height();
        }
        let (work, height) = match self.find(chain_id, &request) {
            Ok(work) => (work, Some(request.height)),
            Err(error) => (Work::Done(failed(&error)), None),
        };
        Query {
            request,
            work,
            _pin: height.map(|height| self.stores.root().pin_version(height)),
        }
    }

    fn find(&self, chain_id: &str, request: &RequestQuery) -> Result<Work> {
        let height = request.height;
        if ["", "/"].contains(&&*request.path) {
            return Err(errors::unknown_request(if request.path.is_empty() {
                "no query path provided"
            } else {
                "unknown query path"
            }));
        }
        if KNOWN.contains(&*request.path) {
            let view = self.view(chain_id, request)?;
            return Ok(if request.path == SIMULATE {
                Work::Simulate(self.checks()?)
            } else {
                Work::Module(Box::new(view))
            });
        }
        let path = request.path.strip_prefix('/').unwrap_or(&request.path);
        let mut parts = path.split('/');
        match parts.next().unwrap_or_default() {
            "app" => match parts.next() {
                Some("version") => Ok(Work::Done(ResponseQuery {
                    codespace: "sdk".into(),
                    height,
                    value: concat!("gaia-rs ", env!("CARGO_PKG_VERSION")).into(),
                    ..ResponseQuery::default()
                })),
                Some("simulate") => Err(refused(format!("not implemented: use {SIMULATE}"))),
                Some(_) => Err(errors::unknown_request(format!(
                    "unknown query: [{}]",
                    path.replace('/', " ")
                ))),
                None => Err(errors::unknown_request(
                    "expected second parameter to be either 'simulate' or 'version', \
                     neither was present",
                )),
            },
            "store" => {
                if request.prove {
                    check_proof_height(height)?;
                }
                let name = parts.next().unwrap_or_default();
                let rest = parts.fold(String::new(), |rest, part| rest + "/" + part);
                self.find_in_store(name, &rest, request)
            }
            "p2p" => match parts.collect::<Vec<_>>()[..] {
                // Gaia has no filters.
                ["filter", _, _, ..] => Ok(Work::Done(ResponseQuery::default())),
                [_, _, _, ..] => Err(errors::unknown_request(
                    "expected second parameter to be 'filter'",
                )),
                _ => Err(errors::unknown_request(
                    "path should be p2p filter <addr|id> <parameter>",
                )),
            },
            _ => Err(errors::unknown_request("unknown query path")),
        }
    }

    /// `CreateQueryContext`.
    fn view(&self, chain_id: &str, request: &RequestQuery) -> Result<View> {
        let (height, last) = (request.height, self.height());
        if height < 0 {
            return Err(errors::invalid_request(
                "cannot query with height < 0; please provide a valid height",
            ));
        }
        if last == 0 {
            return Err(errors::invalid_height(
                "GaiaApp is not ready; please wait for first block",
            ));
        }
        if height > last {
            return Err(errors::invalid_height(
                "cannot query with height in the future; please provide a valid height",
            ));
        }
        if request.prove {
            check_proof_height(height)?;
        }
        let missing = |error: String| {
            errors::not_found(format!(
                "failed to load state at height {height}; {error} (latest height: {last})"
            ))
        };
        let stores = self
            .stores
            .view_at(height)
            .map_err(|e| missing(e.to_string()))?;
        let commit = self.stores.root().get_commit_info(height);
        let time = commit.map_err(|e| missing(e.to_string()))?.timestamp;
        // Go has the header of the last block here, except for these.
        let header = Header {
            chain_id: chain_id.to_owned(),
            height,
            time: time.map_or(NO_TIME, |time| Timestamp {
                seconds: time.seconds,
                nanos: time.nanos,
            }),
            ..self.committed.clone().unwrap_or_default()
        };
        Ok(View { stores, header })
    }

    /// `rootmulti.Store.Query`, up to reading from the store.
    fn find_in_store(&self, name: &str, rest: &str, request: &RequestQuery) -> Result<Work> {
        let root = self.stores.root();
        let store = root
            .get_store(name)
            .map_err(|_| unknown_to_store(&format!("no such store: {name}")))?;
        if request.data.is_empty() {
            return Err(if request.prove && rest == "/key" {
                no_proof()
            } else {
                store_error(3, "query cannot be zero length", "tx parse error")
            });
        }
        let tree = store.tree();
        match rest {
            "/key" => {
                let exists = tree.version_exists(request.height);
                let commit = (exists && request.prove)
                    .then(|| root.get_commit_info(request.height).map_err(broken));
                let view = exists.then(|| tree.get_immutable(request.height).map_err(broken));
                Ok(Work::Key(Box::new(KeyQuery {
                    store: name.to_owned(),
                    tree: view.transpose()?,
                    commit: commit.transpose()?,
                })))
            }
            "/subspace" => {
                let last = tree.get_immutable(self.height()).map_err(broken)?;
                Ok(Work::Subspace(last))
            }
            _ => Err(unknown_to_store(&format!("unexpected query path: {rest}"))),
        }
    }
}

fn is_plain(error: &SdkError) -> bool {
    (error.codespace, error.code) == ("undefined", 1)
}

fn no_proof() -> SdkError {
    store_error(
        7,
        "proof is unexpectedly empty; ensure height has not been pruned",
        "invalid request",
    )
}

impl Query {
    /// The part that takes long.
    #[must_use]
    pub fn answer(self, queries: &Queries) -> ResponseQuery {
        let Self { request, work, .. } = &self;
        let answer = match work {
            Work::Done(answer) => return answer.clone(),
            Work::Module(_) => return self.ask_module(queries),
            Work::Simulate(checks) => return simulate(checks, request),
            Work::Key(query) => query.answer(request),
            Work::Subspace(tree) => read_all(tree, &request.data),
        };
        match answer {
            Ok(answer) => ResponseQuery {
                height: request.height,
                key: request.data.clone(),
                ..answer
            },
            Err(error) => failed(&error),
        }
    }

    /// `handleQueryGRPC`.
    fn ask_module(self, queries: &Queries) -> ResponseQuery {
        let RequestQuery {
            path, data, height, ..
        } = self.request;
        let Work::Module(view) = self.work else {
            return ResponseQuery::default();
        };
        let View { mut stores, header } = *view;
        // Nothing in there is left half done by a panic.
        let contracts = queries.contracts.lock();
        let contracts = &*contracts.unwrap_or_else(PoisonError::into_inner);
        UNSUPPORTED.take();
        sdk::version::set_app_version(SHARED_MODULE_RULES);
        let ctx = &mut Context::new(&mut stores, header, ExecMode::Check);
        let answer = match unwind::scope(|| answer(ctx, contracts, &path, &data)) {
            (answer, None) => answer,
            (_, Some(Unwind::Panic(log))) => Some(Err(QueryError::Panic(log))),
            // There is no limit, other than those that are caught.
            (_, Some(Unwind::OutOfGas)) => Some(Err(QueryError::Panic("out of gas".into()))),
        };
        if let Some(what) = UNSUPPORTED.take() {
            return failed(&refused(format!("not implemented: {what}")));
        }
        match answer {
            None => failed(&refused(format!("the query {path} is not implemented"))),
            Some(Ok(value)) => ResponseQuery {
                height,
                value,
                ..ResponseQuery::default()
            },
            // `Query` recovers from it, and then does not have the height.
            Some(Err(error)) if error.is_panic() => failed(&error.to_sdk()),
            Some(Err(error)) => failed_at(height, error),
        }
    }
}

/// `gRPCErrorToSDKError`.
pub(crate) fn to_sdk(error: QueryError) -> SdkError {
    match error {
        // An error that the SDK does not know, such as `errors.New`. Go tells
        // it from one that has no code of its own.
        QueryError::Sdk(error) if is_plain(&error) => QueryError::Plain(error.log).to_sdk(),
        error => error.to_sdk(),
    }
}

/// `SimulateRequest`, with the transaction as it was sent. Go tells apart what
/// is empty and what is not there.
#[derive(Clone, PartialEq, Message)]
struct SimulateRequest {
    #[prost(bytes = "vec", optional, tag = "1")]
    tx: Option<Vec<u8>>,
    #[prost(bytes = "vec", optional, tag = "2")]
    tx_bytes: Option<Vec<u8>>,
}

/// x/auth's `Service/Simulate`.
fn simulate(checks: &Checks, request: &RequestQuery) -> ResponseQuery {
    let answer = SimulateRequest::decode(&*request.data)
        .map_err(|e| QueryError::Decode(e.to_string()))
        .and_then(|request| {
            let empty = || grpc_query::error::invalid_arg("empty txBytes is not allowed");
            request.tx_bytes.or(request.tx).ok_or_else(empty)
        });
    let result = match answer.map(|tx| checks.simulate(&tx)) {
        Ok(Ok(Ok(result))) => result,
        Ok(Ok(Err(log))) => return failed(&refused(log)),
        Ok(Err(error)) => return failed(&error),
        Err(error) => return failed_at(request.height, error),
    };
    if result.code != 0 {
        let log = format!("{} with gas used: '{}'", result.log, result.gas_used);
        return failed_at(request.height, QueryError::Status(Code::Unknown, log));
    }
    let responses = TxMsgData::decode(&*result.data).unwrap_or_default();
    #[allow(deprecated, reason = "Go still fills it")]
    let value = SimulateResponse {
        gas_info: Some(GasInfo {
            gas_wanted: result.gas_wanted.cast_unsigned(),
            gas_used: result.gas_used.cast_unsigned(),
        }),
        result: Some(TxResult {
            data: result.data,
            log: String::new(),
            events: result.events,
            msg_responses: responses.msg_responses,
        }),
    };
    ResponseQuery {
        height: request.height,
        value: value.encode_to_vec(),
        ..ResponseQuery::default()
    }
}

/// The error of a service, with the height.
fn failed_at(height: i64, error: QueryError) -> ResponseQuery {
    ResponseQuery {
        height,
        ..failed(&to_sdk(error))
    }
}

/// The modules' answer, if it is a query that they know.
pub(crate) fn answer(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    path: &str,
    request: &[u8],
) -> Option<QResult<Vec<u8>>> {
    wasm::queries::answer(ctx, contracts, path, request)
        .or_else(|| wasm::query::answer_smart(ctx, contracts, path, request))
        .or_else(|| wasm_limits(ctx, path, request))
        .or_else(|| wasm::light_client::queries::answer(ctx, contracts, path, request))
        .or_else(|| evidence::queries::answer(ctx, path, request))
        .or_else(|| feemarket::queries::answer(ctx, path, request))
        .or_else(|| ibc_v2::queries::answer(ctx, path, request))
        .or_else(|| interchain::accounts::answer(ctx, path, request))
        .or_else(|| liquid::queries::answer_outside(ctx, path, request))
        .or_else(|| mint::queries::answer(ctx, path, request))
        .or_else(|| ratelimit::queries::answer(ctx, path, request))
        .or_else(|| tokenfactory::queries::answer(ctx, path, request))
        .or_else(|| transfer::queries::answer(ctx, path, request))
        .or_else(|| {
            let is_shared = SHARED.iter().any(|service| path.starts_with(service));
            let handler = is_shared.then(|| shared_router().route(path)).flatten();
            let shared = |ctx: &mut Context<'_>, request: &[u8]| match handler {
                Some(handler) => handler(ctx, request),
                None => Err(errors::unknown_request("unknown query path").into()),
            };
            ibc::queries::answer_outside(ctx, contracts, path, request, shared)
                .or_else(|| Some(as_in_gaia(path, handler?(ctx, request))))
        })
}

/// Gaia leaves wasmvm's limits as they are, and reports none.
fn wasm_limits(ctx: &mut Context<'_>, path: &str, request: &[u8]) -> Option<QResult<Vec<u8>>> {
    (path == "/cosmwasm.wasm.v1.Query/WasmLimitsConfig").then(|| {
        run(ctx, request, |_, _: QueryWasmLimitsConfigRequest| {
            let config = "{}".into();
            Ok(QueryWasmLimitsConfigResponse { config })
        })
    })
}

/// The answer of Gaia's version of the SDK for that of Celestia's.
fn as_in_gaia(path: &str, answer: QResult<Vec<u8>>) -> QResult<Vec<u8>> {
    match (path, answer) {
        ("/cosmos.distribution.v1beta1.Query/DelegationRewards", Err(QueryError::Sdk(error)))
            if error == x_distribution::errors::no_delegation_exists() =>
        {
            Err(x_staking::errors::no_delegation().into())
        }
        ("/cosmos.gov.v1.Query/Proposal", Ok(answer)) => {
            let mut response: gov::v1::QueryProposalResponse = decode(&answer)?;
            if let Some(proposal) = &mut response.proposal {
                proposal.messages.iter_mut().for_each(empty_removed);
            }
            Ok(response.encode_to_vec())
        }
        ("/cosmos.gov.v1.Query/Proposals", Ok(answer)) => {
            let mut response: gov::v1::QueryProposalsResponse = decode(&answer)?;
            for proposal in &mut response.proposals {
                proposal.messages.iter_mut().for_each(empty_removed);
            }
            Ok(response.encode_to_vec())
        }
        ("/cosmos.gov.v1beta1.Query/Proposal", Ok(answer)) => {
            let mut response: gov::v1beta1::QueryProposalResponse = decode(&answer)?;
            if let Some(proposal) = &mut response.proposal {
                proposal.content.iter_mut().for_each(empty_removed);
            }
            Ok(response.encode_to_vec())
        }
        ("/cosmos.gov.v1beta1.Query/Proposals", Ok(answer)) => {
            let mut response: gov::v1beta1::QueryProposalsResponse = decode(&answer)?;
            for proposal in &mut response.proposals {
                proposal.content.iter_mut().for_each(empty_removed);
            }
            Ok(response.encode_to_vec())
        }
        (_, answer) => answer,
    }
}

/// Gaia does not know what the messages of the interchain security contained,
/// and leaves it out.
fn empty_removed(message: &mut Any) {
    if sdk_messages::is_removed(&message.type_url) {
        message.value.clear();
    } else if let Some(Ok(mut legacy)) = message.unpack::<gov::v1::MsgExecLegacyContent>()
        && let Some(content) = legacy.content.as_mut()
        && sdk_messages::is_removed(&content.type_url)
    {
        content.value.clear();
        message.value = legacy.encode_to_vec();
    }
}

impl KeyQuery {
    /// `iavl.Store.Query`, with the proof of the store in the app hash.
    fn answer(&self, request: &RequestQuery) -> Result<ResponseQuery> {
        let Some(tree) = &self.tree else {
            if request.prove {
                return Err(no_proof());
            }
            return Ok(ResponseQuery {
                log: "version does not exist".into(),
                ..ResponseQuery::default()
            });
        };
        let key = &request.data;
        let mut answer = ResponseQuery {
            value: tree.get(key).map_err(broken)?.unwrap_or_default(),
            ..ResponseQuery::default()
        };
        if let Some(commit) = &self.commit {
            let proof = tree.get_with_proof(key).map_err(broken)?;
            let proof = proof.ok_or_else(no_proof)?;
            let mut ops: Vec<_> = proof
                .ops()
                .iter()
                .map(|op| ProofOp {
                    r#type: cosmos_sdk_proofs::PROOF_OP_IAVL_COMMITMENT.into(),
                    key: op.key().to_vec(),
                    data: op.data().to_vec(),
                })
                .collect();
            let store = commit.proof_op(&self.store).map_err(broken)?;
            ops.push(ProofOp {
                r#type: store.field_type,
                key: store.key,
                data: store.data,
            });
            answer.proof_ops = Some(ProofOps { ops });
        }
        Ok(answer)
    }
}

fn read_all(tree: &iavl::ImmutableTree, prefix: &[u8]) -> Result<ResponseQuery> {
    let end = cosmos_sdk_store::prefix_end(prefix);
    let mut pairs = vec![];
    for entry in tree.iter(Some(prefix), end.as_deref()) {
        let entry = entry.map_err(broken)?;
        pairs.push(Pair {
            key: entry.key,
            value: entry.value,
        });
    }
    Ok(ResponseQuery {
        value: Pairs { pairs }.encode_to_vec(),
        ..ResponseQuery::default()
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use cosmos_sdk_proofs::{CommitmentOp, ProofOp as Op};
    use sdk::store::Kind;

    use super::*;

    /// An app with two heights, where `bank` has `a = 1`, then `a = 2`.
    fn app(dir: &Path) -> App {
        let mut app = App::open(dir, &["bank", "gov"]).unwrap();
        for value in [b"1", b"2"] {
            let header = Header::default();
            let ctx = &mut Context::new(&mut app.stores, header, ExecMode::Finalize);
            ctx.set("bank", b"a".to_vec(), value.to_vec()).unwrap();
            ctx.set("bank", b"b".to_vec(), vec![]).unwrap();
            ctx.set("bank", b"c".to_vec(), b"3".to_vec()).unwrap();
            app.stores.flush().unwrap();
            app.stores.commit().unwrap();
        }
        assert_eq!(app.stores.kind("bank").unwrap(), Kind::Iavl);
        app
    }

    fn ask(app: &App, path: &str, data: &[u8], height: i64, prove: bool) -> ResponseQuery {
        let request = RequestQuery {
            path: path.into(),
            data: data.to_vec(),
            height,
            prove,
        };
        let dir = tempfile::tempdir().unwrap();
        app.prepare_query("test", request)
            .answer(&Queries::new(dir.path()))
    }

    #[test]
    fn leaves_out_what_removed_messages_contain() {
        let removed = Any {
            type_url: format!("{}MsgRemoveConsumer", sdk_messages::REMOVED),
            value: vec![1],
        };
        let empty = Any {
            value: vec![],
            ..removed.clone()
        };
        let legacy = |content: &Any| {
            Any::pack(&gov::v1::MsgExecLegacyContent {
                content: Some(content.clone()),
                authority: "gov".into(),
            })
        };
        let other = Any {
            type_url: "/other".into(),
            value: vec![1],
        };
        let answer = |messages| {
            let proposal = gov::v1::Proposal {
                id: 7,
                messages,
                ..gov::v1::Proposal::default()
            };
            let proposal = Some(proposal);
            gov::v1::QueryProposalResponse { proposal }.encode_to_vec()
        };
        let before = answer(vec![removed.clone(), legacy(&removed), other.clone()]);
        let after = answer(vec![empty.clone(), legacy(&empty), other]);
        let path = "/cosmos.gov.v1.Query/Proposal";
        assert_eq!(as_in_gaia(path, Ok(before)), Ok(after));
    }

    #[test]
    fn knows_no_queries_of_ibc_v8() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path());
        for path in [
            "/ibc.core.channel.v1.Query/ChannelParams",
            "/ibc.core.channel.v1.Query/Upgrade",
            "/ibc.core.channel.v1.Query/UpgradeError",
        ] {
            let answer = ask(&app, path, b"", 0, false);
            assert_eq!((answer.code, answer.height), (6, 0));
            assert_eq!(answer.log, "unknown query path: unknown request");
        }
    }

    #[test]
    fn answers_as_gaia_does() {
        let fixtures = include_str!("../testdata/module_queries.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }

    #[test]
    fn proves_what_is_stored() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path());
        let hash = app.app_hash().unwrap();
        for (key, value) in [(&b"a"[..], &b"2"[..]), (b"c", b"3"), (b"nothing", b"")] {
            let answer = ask(&app, "/store/bank/key", key, 0, true);
            assert_eq!((&*answer.value, answer.height), (value, 2));
            let ops = answer.proof_ops.unwrap().ops;
            let [leaf, store] = ops.try_into().unwrap();
            let run = |op: ProofOp, args: &[&[u8]]| {
                let op = Op {
                    field_type: op.r#type,
                    key: op.key,
                    data: op.data,
                };
                CommitmentOp::from_proof_op(op).unwrap().run(args).unwrap()
            };
            let args = if value.is_empty() {
                vec![]
            } else {
                vec![value]
            };
            let root = run(leaf, &args);
            let root = run(store, &[root[0].as_ref()]);
            assert_eq!(root[0].as_ref(), &hash[..]);
        }
    }

    #[test]
    fn answers_for_each_height() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path());
        let value = |height| ask(&app, "/store/bank/key", b"a", height, false);
        assert_eq!(value(1).value, b"1");
        assert_eq!(value(2).value, b"2");
        assert_eq!(value(3).log, "version does not exist");
        let all = ask(&app, "store/bank/subspace", b"b", 0, false);
        // An empty value is left out.
        assert_eq!(all.value, [10, 3, 10, 1, b'b']);
    }

    /// With the codes that Go has.
    #[test]
    fn refuses_other_queries() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path());
        let params = "/cosmos.bank.v1beta1.Query/Params";
        for (path, height, prove, codespace, code) in [
            ("", 0, false, "sdk", 6),
            ("/", 0, false, "sdk", 6),
            ("/other", 0, false, "sdk", 6),
            ("/app", 0, false, "sdk", 6),
            ("/app/other", 0, false, "sdk", 6),
            ("/app/version", 0, false, "sdk", 0),
            ("/app/simulate", 0, false, CODESPACE, 1),
            ("/p2p/filter/addr/1.2.3.4", 0, false, "", 0),
            ("/p2p/filter", 0, false, "sdk", 6),
            ("/store/other/key", 0, false, "store", 4),
            ("/store/bank/other", 0, false, "store", 4),
            ("/store/bank/key", 1, true, "sdk", 18),
            ("/store/bank/key", 3, true, "store", 7),
            (params, -1, false, "sdk", 18),
            (params, 3, false, "sdk", 26),
            (params, 1, true, "sdk", 18),
            ("/cosmos.other.v1.Query/Params", 0, false, "sdk", 6),
            ("/cosmos.tx.v1beta1.Service/GetTx", 0, false, CODESPACE, 1),
            // Not a request.
            (SIMULATE, 0, false, "sdk", 18),
        ] {
            let answer = ask(&app, path, b"a", height, prove);
            assert_eq!(
                (&*answer.codespace, answer.code),
                (codespace, code),
                "{path}"
            );
        }
        let answer = ask(&app, "/store/bank/key", b"", 0, false);
        assert_eq!((&*answer.codespace, answer.code), ("store", 3));
        // No block was committed since the start.
        let answer = ask(&app, SIMULATE, &[0x12, 1, 0], 0, false);
        assert_eq!((&*answer.codespace, answer.code), (CODESPACE, 1));
    }
}
