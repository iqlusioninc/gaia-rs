//! Runs the state machine for a CometBFT v0.38 node, over the ABCI socket.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::thread::JoinHandle;
use std::time::Instant;

use abci_server::Application;
use anyhow::{Context as _, Result, anyhow, ensure};
use celestia_core_proto::abci::{
    CheckTxType, RequestApplySnapshotChunk, RequestCheckTx, RequestFinalizeBlock,
    RequestOfferSnapshot, RequestQuery, ResponseApplySnapshotChunk, ResponseCheckTx,
    ResponseCommit, ResponseEcho, ResponseException, ResponseFinalizeBlock, ResponseInfo,
    ResponseListSnapshots, ResponseLoadSnapshotChunk, ResponseOfferSnapshot,
    ResponsePrepareProposal, ResponseProcessProposal, ResponseQuery, Snapshot,
    request::Value as Request, response::Value as Response, response_apply_snapshot_chunk,
    response_offer_snapshot, response_process_proposal,
};
use gaia_app::{App, Queries};
use gaia_state::{Added, Description, Incoming, Refusal};
use gaia_verify::state::STORES_V29;

/// Of the threads that execute blocks: as much as the main thread, which
/// `replay` uses, has on Linux.
const STACK_SIZE: usize = 8 << 20;

/// Serves the state in `dir` until the listener fails.
pub(crate) fn serve(
    dir: &Path,
    chain_id: &str,
    listen: SocketAddr,
    snapshots: SnapshotOptions,
) -> Result<()> {
    let node = Node::open(dir, chain_id, snapshots)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_io()
        .thread_stack_size(STACK_SIZE)
        .build()?;
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind(listen)
            .await
            .with_context(|| format!("listening on {listen}"))?;
        println!("listening on {}", listener.local_addr()?);
        abci_server::serve(listener, Arc::new(node)).await
    })
}

/// Which snapshots of the state are made for other nodes.
#[derive(Debug, Clone, Copy, Default, clap::Args)]
pub(crate) struct SnapshotOptions {
    /// Make a snapshot for other nodes at each multiple of this height, or none
    /// if it is 0. Gaia's default is 1000.
    #[arg(long = "snapshot-interval", default_value_t = 0)]
    interval: u64,
    /// How many snapshots to keep, or 0 for all.
    #[arg(long = "snapshot-keep-recent", default_value_t = 2)]
    keep_recent: usize,
}

struct Node {
    dir: PathBuf,
    chain_id: String,
    // CometBFT has a connection for consensus, and others for queries,
    // transactions and snapshots.
    state: Mutex<State>,
    queries: Queries,
    /// The snapshot that is being received, and its app hash.
    incoming: Mutex<Option<(Incoming, Vec<u8>)>>,
    snapshots: SnapshotOptions,
    /// For reading the kept snapshots, or for deleting some.
    kept: Arc<RwLock<()>>,
}

struct State {
    /// Without one after an error, until the state is opened again.
    app: Option<App>,
    /// The block that was executed but not committed, and its result.
    executed: Option<(RequestFinalizeBlock, ResponseFinalizeBlock)>,
    making: Option<Making>,
}

/// A thread that makes a snapshot, or did.
struct Making {
    thread: JoinHandle<()>,
    cancel: Arc<AtomicBool>,
}

impl Node {
    fn open(dir: &Path, chain_id: &str, snapshots: SnapshotOptions) -> Result<Self> {
        let app = App::open(dir, &STORES_V29)?;
        println!("the state is at height {}", app.height());
        Ok(Self {
            dir: dir.to_owned(),
            chain_id: chain_id.to_owned(),
            queries: Queries::new(dir),
            incoming: Mutex::default(),
            snapshots,
            kept: Arc::default(),
            state: Mutex::new(State {
                app: Some(app),
                executed: None,
                making: None,
            }),
        })
    }

    /// Starts to make a snapshot after a commit, if it is time for one. Blocks
    /// do not wait for it.
    fn make_snapshot(&self, making: &mut Option<Making>, app: &App) -> Result<()> {
        let height = u64::try_from(app.height())?;
        let SnapshotOptions {
            interval,
            keep_recent,
        } = self.snapshots;
        if interval == 0 || !height.is_multiple_of(interval) {
            return Ok(());
        }
        ensure!(
            making.as_ref().is_none_or(|last| last.thread.is_finished()),
            "the last one is not complete"
        );
        let source = app.snapshot_source()?;
        let cancel = Arc::new(AtomicBool::new(false));
        let (dir, kept, stop) = (self.dir.clone(), self.kept.clone(), cancel.clone());
        let make = move || {
            let started = Instant::now();
            let made = source.make(&dir, &stop)?;
            println!(
                "made a snapshot of {height} in {} chunks in {:.1?}",
                made.chunks,
                started.elapsed()
            );
            if keep_recent > 0 {
                let _alone = kept.write().unwrap_or_else(PoisonError::into_inner);
                gaia_state::prune_snapshots(&dir, keep_recent)?;
            }
            Ok(())
        };
        let thread = std::thread::Builder::new()
            .name(format!("snapshot-{height}"))
            .spawn(move || {
                make().unwrap_or_else(|e: anyhow::Error| {
                    eprintln!("the snapshot of {height} failed: {e:#}");
                });
            })?;
        *making = Some(Making { thread, cancel });
        Ok(())
    }

    /// Only holds the state while it looks for what the query needs.
    fn check(&self, check: &RequestCheckTx) -> Result<ResponseCheckTx> {
        let kind = CheckTxType::try_from(check.r#type)
            .map_err(|_| anyhow!("unknown RequestCheckTx type: {}", check.r#type))?;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let checks = state.app(&self.dir)?.checks()?;
        drop(state);
        Ok(checks.check_tx(&check.tx, kind == CheckTxType::Recheck)?)
    }

    fn query(&self, request: RequestQuery) -> Result<ResponseQuery> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let query = state.app(&self.dir)?.prepare_query(&self.chain_id, request);
        drop(state);
        Ok(query.answer(&self.queries))
    }

    /// Handles the requests of state sync, and gives back others. Queries and
    /// blocks do not wait for it.
    fn sync(&self, request: Request) -> Result<Result<Response, Request>> {
        let kept = self.kept.read().unwrap_or_else(PoisonError::into_inner);
        Ok(Ok(match request {
            Request::ListSnapshots(_) => Response::ListSnapshots(ResponseListSnapshots {
                snapshots: gaia_state::snapshots(&self.dir)?
                    .into_iter()
                    .map(|found| Snapshot {
                        height: found.height,
                        format: found.format,
                        chunks: found.chunks,
                        hash: found.hash,
                        metadata: found.metadata,
                    })
                    .collect(),
            }),
            Request::LoadSnapshotChunk(wanted) => {
                let chunk = gaia_state::snapshot_chunk(
                    &self.dir,
                    wanted.height,
                    wanted.format,
                    wanted.chunk,
                )?;
                // An empty one tells CometBFT that it is not there.
                Response::LoadSnapshotChunk(ResponseLoadSnapshotChunk {
                    chunk: chunk.unwrap_or_default(),
                })
            }
            Request::OfferSnapshot(offer) => {
                drop(kept);
                Response::OfferSnapshot(ResponseOfferSnapshot {
                    result: self.offer(offer)?.into(),
                })
            }
            Request::ApplySnapshotChunk(chunk) => {
                drop(kept);
                Response::ApplySnapshotChunk(self.receive(&chunk)?)
            }
            other => return Ok(Err(other)),
        }))
    }

    /// Fails if there is a state already.
    fn check_empty(&self, state: &mut State) -> Result<()> {
        let height = state.app(&self.dir)?.height();
        ensure!(
            height == 0 && state.executed.is_none(),
            "the state is at height {height} already"
        );
        Ok(())
    }

    fn offer(&self, offer: RequestOfferSnapshot) -> Result<response_offer_snapshot::Result> {
        use response_offer_snapshot::Result as Answer;
        if offer.app_hash.len() != 32 {
            return Ok(Answer::Reject);
        }
        let Some(snapshot) = offer.snapshot else {
            return Ok(Answer::Reject);
        };
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Err(e) = self.check_empty(&mut state) {
            eprintln!("no state sync: {e:#}");
            return Ok(Answer::Abort);
        }
        drop(state);
        let mut incoming = self.incoming.lock().unwrap_or_else(PoisonError::into_inner);
        *incoming = None;
        let (height, chunks) = (snapshot.height, snapshot.chunks);
        let offered = Description {
            height,
            format: snapshot.format,
            chunks,
            hash: snapshot.hash,
            metadata: snapshot.metadata,
        };
        Ok(match Incoming::for_empty_node(&self.dir, offered)? {
            Ok(new) => {
                println!("receiving a snapshot of {height} in {chunks} chunks");
                *incoming = Some((new, offer.app_hash));
                Answer::Accept
            }
            Err(Refusal::Format(format)) => {
                eprintln!("refused a snapshot of {height} in format {format}");
                Answer::RejectFormat
            }
            Err(Refusal::Invalid(what)) => {
                eprintln!("refused a snapshot of {height}: {what}");
                Answer::Reject
            }
        })
    }

    fn receive(&self, chunk: &RequestApplySnapshotChunk) -> Result<ResponseApplySnapshotChunk> {
        use response_apply_snapshot_chunk::Result as Answer;
        let mut receiving = self.incoming.lock().unwrap_or_else(PoisonError::into_inner);
        let (incoming, _) = receiving.as_mut().context("no snapshot was accepted")?;
        let answer = match incoming.add_at(chunk.index, &chunk.chunk)? {
            Added::More => Answer::Accept,
            Added::Wrong => {
                eprintln!("invalid snapshot chunk {}", chunk.index);
                return Ok(ResponseApplySnapshotChunk {
                    result: Answer::Retry.into(),
                    refetch_chunks: vec![chunk.index],
                    reject_senders: vec![chunk.sender.clone()],
                });
            }
            Added::Last => {
                let (mut incoming, app_hash) = receiving.take().context("no snapshot")?;
                let started = Instant::now();
                match incoming.restore(&app_hash, &STORES_V29) {
                    Ok(restored) => {
                        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                        self.check_empty(&mut state)?;
                        // Closes it. It is opened again when it is needed.
                        state.app = None;
                        incoming.install()?;
                        println!(
                            "restored the state at height {} in {:.1?}",
                            restored.commit.version,
                            started.elapsed()
                        );
                        Answer::Accept
                    }
                    // CometBFT then tries another one.
                    Err(e) => {
                        eprintln!("refused a snapshot: {e:#}");
                        incoming.discard()?;
                        Answer::RejectSnapshot
                    }
                }
            }
        };
        Ok(ResponseApplySnapshotChunk {
            result: answer.into(),
            ..ResponseApplySnapshotChunk::default()
        })
    }

    fn try_handle(&self, request: Request) -> Result<Response> {
        if let Request::Query(request) = request {
            return self.query(request).map(Response::Query);
        }
        if let Request::CheckTx(check) = request {
            return self.check(&check).map(Response::CheckTx);
        }
        let request = match self.sync(request)? {
            Ok(response) => return Ok(response),
            Err(request) => request,
        };
        // Nothing that panicked halfway is used: see `finalize`.
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(match request {
            Request::Echo(echo) => Response::Echo(ResponseEcho {
                message: echo.message,
            }),
            Request::Info(_) => {
                let app = state.app(&self.dir)?;
                Response::Info(ResponseInfo {
                    data: "GaiaApp".into(),
                    version: concat!("gaia-rs ", env!("CARGO_PKG_VERSION")).into(),
                    last_block_height: app.height(),
                    last_block_app_hash: app.app_hash()?.to_vec(),
                    ..ResponseInfo::default()
                })
            }
            Request::FinalizeBlock(block) => {
                Response::FinalizeBlock(state.finalize(&self.dir, &self.chain_id, block)?)
            }
            Request::Commit(_) => {
                ensure!(state.executed.is_some(), "no block to commit");
                state.executed = None;
                // It is only put back if nothing fails. Otherwise the state is
                // opened again, and CometBFT has the block executed again.
                let mut app = state.app.take().context("no state")?;
                app.commit()?;
                if let Err(e) = self.make_snapshot(&mut state.making, &app) {
                    eprintln!("no snapshot of {}: {e:#}", app.height());
                }
                state.app = Some(app);
                // Keeps all blocks, as Go does by default (`min-retain-blocks`).
                Response::Commit(ResponseCommit { retain_height: 0 })
            }
            // As Gaia does with its default configuration, which leaves the
            // mempool to CometBFT (`max-txs = -1`).
            Request::ProcessProposal(_) => Response::ProcessProposal(ResponseProcessProposal {
                status: response_process_proposal::ProposalStatus::Accept.into(),
            }),
            Request::InitChain(_) => exception("gaia-rs starts from a restored state, not genesis"),
            Request::PrepareProposal(proposal) => {
                let app = state.app(&self.dir)?;
                Response::PrepareProposal(ResponsePrepareProposal {
                    txs: app.prepare_proposal(proposal.max_tx_bytes, proposal.txs)?,
                    ..ResponsePrepareProposal::default()
                })
            }
            // Gaia does not enable them.
            Request::ExtendVote(_) | Request::VerifyVoteExtension(_) => {
                exception("gaia-rs has no vote extensions")
            }
            _ => exception("not a request of CometBFT v0.38"),
        })
    }
}

impl Application for Node {
    fn handle(&self, request: Request) -> Response {
        self.try_handle(request).unwrap_or_else(|e| {
            eprintln!("{e:#}");
            exception(&format!("{e:#}"))
        })
    }
}

/// CometBFT stops after this answer.
fn exception(error: &str) -> Response {
    Response::Exception(ResponseException {
        error: error.into(),
    })
}

impl State {
    fn app(&mut self, dir: &Path) -> Result<&mut App> {
        let app = match self.app.take() {
            Some(app) => app,
            None => {
                // It has the database open, which only works once.
                if let Some(making) = self.making.take() {
                    making.cancel.store(true, Ordering::Relaxed);
                    // Its panic, if there was one, was printed.
                    let _ = making.thread.join();
                }
                App::open(dir, &STORES_V29)?
            }
        };
        Ok(self.app.insert(app))
    }

    fn finalize(
        &mut self,
        dir: &Path,
        chain_id: &str,
        request: RequestFinalizeBlock,
    ) -> Result<ResponseFinalizeBlock> {
        match self.executed.take() {
            // CometBFT was started again before it had this block committed.
            Some((last, response)) if last == request => {
                self.executed = Some((last, response.clone()));
                return Ok(response);
            }
            // The state has the changes of another block. This drops them.
            Some(_) => self.app = None,
            None => {}
        }
        // It is only put back if nothing fails.
        self.app(dir)?;
        let mut app = self.app.take().context("no state")?;

        let started = Instant::now();
        let height = request.height;
        let block = gaia_app::Block {
            header: sdk::Header {
                chain_id: chain_id.to_owned(),
                height,
                time: request.time.context("a block without a time")?,
                proposer_address: request.proposer_address.clone(),
                hash: request.hash.clone(),
                app_hash: app.app_hash()?.to_vec(),
                next_validators_hash: request.next_validators_hash.clone(),
            },
            last_commit: request
                .decided_last_commit
                .clone()
                .unwrap_or_default()
                .votes,
            txs: request.txs.clone(),
            misbehavior: request.misbehavior.clone(),
        };
        let executed = app
            .execute(&block)
            .with_context(|| format!("block {height}"))?;
        println!(
            "executed {height} app_hash={} txs={} in {:.1?}",
            hex::encode_upper(executed.app_hash),
            executed.tx_results.len(),
            started.elapsed()
        );
        let response = ResponseFinalizeBlock {
            events: executed.events,
            tx_results: executed.tx_results,
            validator_updates: executed.validator_updates,
            consensus_param_updates: Some(executed.consensus_params),
            app_hash: executed.app_hash.to_vec(),
            ..ResponseFinalizeBlock::default()
        };
        self.app = Some(app);
        self.executed = Some((request, response.clone()));
        Ok(response)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, reason = "tests fail by panicking")]
mod tests {
    use celestia_core_proto::abci::{
        RequestCheckTx, RequestCommit, RequestExtendVote, RequestInfo, RequestInitChain,
        RequestProcessProposal,
    };
    use protobuf_wkt::Timestamp;

    use super::*;

    fn error(response: Response) -> String {
        match response {
            Response::Exception(e) => e.error,
            other => panic!("no error: {other:?}"),
        }
    }

    fn block(height: i64) -> Request {
        Request::FinalizeBlock(RequestFinalizeBlock {
            height,
            time: Some(Timestamp::default()),
            ..RequestFinalizeBlock::default()
        })
    }

    #[test]
    fn refuses_what_it_cannot_do() {
        let dir = tempfile::tempdir().unwrap();
        let node = Node::open(dir.path(), "test", SnapshotOptions::default()).unwrap();
        for request in [
            Request::InitChain(RequestInitChain::default()),
            Request::ExtendVote(RequestExtendVote::default()),
        ] {
            assert!(error(node.handle(request)).starts_with("gaia-rs "));
        }
        let Response::CheckTx(answer) = node.handle(Request::CheckTx(RequestCheckTx::default()))
        else {
            panic!("another answer")
        };
        assert_ne!(answer.code, 0);
        let ask = |path: &str| {
            let path = path.to_owned();
            let request = RequestQuery {
                path,
                ..RequestQuery::default()
            };
            let Response::Query(answer) = node.handle(Request::Query(request)) else {
                panic!("another answer")
            };
            (answer.codespace, answer.code)
        };
        assert_eq!(ask("/app/simulate"), ("gaia-rs".to_owned(), 1));
        assert_eq!(ask("/app/version"), ("sdk".to_owned(), 0));
        // There is no block yet.
        assert_eq!(
            ask("/cosmos.bank.v1beta1.Query/Params"),
            ("sdk".to_owned(), 26)
        );
        let request = Request::ProcessProposal(RequestProcessProposal::default());
        let Response::ProcessProposal(answer) = node.handle(request) else {
            panic!("another answer")
        };
        let accept = response_process_proposal::ProposalStatus::Accept;
        assert_eq!(answer.status, i32::from(accept));
    }

    /// The state is empty, so no block can be executed.
    #[test]
    fn keeps_the_state_after_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let node = Node::open(dir.path(), "test", SnapshotOptions::default()).unwrap();
        let commit = || node.handle(Request::Commit(RequestCommit {}));
        assert_eq!(error(commit()), "no block to commit");
        assert!(error(node.handle(block(5))).contains("does not follow the state at 0"));
        assert!(error(node.handle(block(1))).contains("no consensus params"));
        assert_eq!(error(commit()), "no block to commit");
        let Response::Info(info) = node.handle(Request::Info(RequestInfo::default())) else {
            panic!("another answer")
        };
        assert_eq!(info.last_block_height, 0);
        // Opened again.
        assert!(error(node.handle(block(1))).contains("no consensus params"));
    }

    /// Otherwise the block could neither be committed nor executed again.
    #[test]
    fn drops_the_state_if_a_commit_fails() {
        let dir = tempfile::tempdir().unwrap();
        let node = Node::open(dir.path(), "test", SnapshotOptions::default()).unwrap();
        // The app has not executed it, so that its commit fails.
        let executed = (
            RequestFinalizeBlock::default(),
            ResponseFinalizeBlock::default(),
        );
        node.state.lock().unwrap().executed = Some(executed);
        error(node.handle(Request::Commit(RequestCommit {})));
        let state = node.state.lock().unwrap();
        assert!(state.app.is_none() && state.executed.is_none());
    }
}
