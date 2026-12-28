//! The questions that clients can ask (`rpc/core`).

use std::sync::Arc;

use ctypes::merkle_proof::proofs_from_byte_slices;
use ctypes::proto::abci::{RequestQuery, ResponseCheckTx, TxResult};
use ctypes::{BlockId, Time};
use gaia_consensus::Proposed;
use gaia_network::NotTaken;
use rpc::encode as celestia;
use rpc::json::J;
use rpc::params::{Arg, ArgType};
use rpc::query::Query;

use crate::{Env, encode};

/// When proxies may keep the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Keep {
    Never,
    Always,
    /// If the client asked for a certain height, which is the first argument.
    WithHeight,
}

#[derive(Debug)]
pub(crate) struct Route {
    pub(crate) name: &'static str,
    pub(crate) args: &'static [(&'static str, ArgType)],
    keep: Keep,
}

impl Route {
    pub(crate) fn may_keep(&self, args: &[Arg]) -> bool {
        match self.keep {
            Keep::Never => false,
            Keep::Always => true,
            Keep::WithHeight => args.first().is_some_and(|height| !height.is_zero()),
        }
    }

    /// Only for WebSocket connections.
    pub(crate) fn subscribes(&self) -> bool {
        ["subscribe", "unsubscribe", "unsubscribe_all"].contains(&self.name)
    }
}

const fn route(name: &'static str, args: &'static [(&'static str, ArgType)], keep: Keep) -> Route {
    Route { name, args, keep }
}

const HEIGHT: (&str, ArgType) = ("height", ArgType::I64Ptr);
const PAGE: (&str, ArgType) = ("page", ArgType::IntPtr);
const PER_PAGE: (&str, ArgType) = ("per_page", ArgType::IntPtr);
const TX: (&str, ArgType) = ("tx", ArgType::Bytes);
const QUERY: (&str, ArgType) = ("query", ArgType::Str);
const PROVE: (&str, ArgType) = ("prove", ArgType::Bool);
const ORDER_BY: (&str, ArgType) = ("order_by", ArgType::Str);

/// In the order of their names, as in the list for browsers.
pub(crate) const ROUTES: &[Route] = &[
    route("abci_info", &[], Keep::Always),
    route(
        "abci_query",
        &[
            ("path", ArgType::Str),
            ("data", ArgType::HexBytes),
            ("height", ArgType::I64),
            PROVE,
        ],
        Keep::Never,
    ),
    route("block", &[HEIGHT], Keep::WithHeight),
    route("block_by_hash", &[("hash", ArgType::Bytes)], Keep::Always),
    route("block_results", &[HEIGHT], Keep::WithHeight),
    route(
        "block_search",
        &[QUERY, PAGE, PER_PAGE, ORDER_BY],
        Keep::Never,
    ),
    route(
        "blockchain",
        &[("minHeight", ArgType::I64), ("maxHeight", ArgType::I64)],
        Keep::Always,
    ),
    route(
        "broadcast_evidence",
        &[("evidence", ArgType::Evidence)],
        Keep::Never,
    ),
    route("broadcast_tx_async", &[TX], Keep::Never),
    route("broadcast_tx_commit", &[TX], Keep::Never),
    route("broadcast_tx_sync", &[TX], Keep::Never),
    route("check_tx", &[TX], Keep::Never),
    route("commit", &[HEIGHT], Keep::WithHeight),
    route("consensus_params", &[HEIGHT], Keep::WithHeight),
    route("consensus_state", &[], Keep::Never),
    route("dump_consensus_state", &[], Keep::Never),
    route("genesis", &[], Keep::Always),
    route("genesis_chunked", &[("chunk", ArgType::Uint)], Keep::Always),
    route("header", &[HEIGHT], Keep::WithHeight),
    route(
        "header_by_hash",
        &[("hash", ArgType::HexBytes)],
        Keep::Always,
    ),
    route("health", &[], Keep::Never),
    route("net_info", &[], Keep::Never),
    route("num_unconfirmed_txs", &[], Keep::Never),
    route("status", &[], Keep::Never),
    route("subscribe", &[QUERY], Keep::Never),
    route("tx", &[("hash", ArgType::Bytes), PROVE], Keep::Always),
    route(
        "tx_search",
        &[QUERY, PROVE, PAGE, PER_PAGE, ORDER_BY],
        Keep::Never,
    ),
    route(
        "unconfirmed_txs",
        &[("limit", ArgType::IntPtr)],
        Keep::Never,
    ),
    route("unsubscribe", &[QUERY], Keep::Never),
    route("unsubscribe_all", &[], Keep::Never),
    route("validators", &[HEIGHT, PAGE, PER_PAGE], Keep::WithHeight),
];

pub(crate) fn find(name: &str) -> Option<&'static Route> {
    ROUTES.iter().find(|route| route.name == name)
}

pub(crate) const MAX_QUERY: usize = 512;

/// `validatePerPage`
fn per_page(wanted: Option<i128>) -> usize {
    match wanted {
        Some(n @ 1..) => usize::try_from(n).unwrap_or(usize::MAX).min(100),
        _ => 30,
    }
}

/// Which of `total` items are on the page (`validatePage`, `validateSkipCount`).
fn page(
    wanted: Option<i128>,
    per_page: usize,
    total: usize,
) -> Result<std::ops::Range<usize>, String> {
    let pages = total.div_ceil(per_page).max(1);
    let page = match wanted {
        None => 1,
        Some(page) => usize::try_from(page)
            .ok()
            .filter(|page| (1..=pages).contains(page))
            .ok_or_else(|| format!("page should be within [1, {pages}] range, given {page}"))?,
    };
    let start = ((page - 1) * per_page).min(total);
    Ok(start..(start + per_page).min(total))
}

pub(crate) fn parse_query(query: &str) -> Result<Query, String> {
    if query.len() > MAX_QUERY {
        return Err("maximum query length exceeded".into());
    }
    Query::new(query)
}

fn tx_hash(tx: &[u8]) -> J {
    J::hex(&hash::sha256(tx))
}

fn block_and_id(block: Option<(Proposed, BlockId)>) -> J {
    let (block, id) = match &block {
        Some((block, id)) => (encode::block(block.block()), celestia::block_id(id)),
        None => (J::Null, celestia::block_id(&BlockId::default())),
    };
    J::obj([("block_id", id), ("block", block)])
}

impl Env {
    pub(crate) fn call(&self, name: &str, args: &[Arg]) -> Result<J, String> {
        let arg = |i: usize| args.get(i).unwrap_or(&Arg::Null);
        let int = |i| arg(i).opt_int();
        match name {
            "abci_info" => {
                let info = encode::info(&self.app.info()?);
                Ok(J::obj([("response", info)]))
            }
            "abci_query" => {
                let path = arg(0).str();
                let response = self.app.query(RequestQuery {
                    path: path.to_owned(),
                    data: arg(1).bytes().to_vec(),
                    height: i64::try_from(arg(2).int()).map_err(|e| e.to_string())?,
                    prove: arg(3).bool(),
                })?;
                Ok(J::obj([("response", encode::query(path, &response))]))
            }
            "block" => {
                let height = self.height(int(0), self.last())?;
                Ok(block_and_id(self.node.stores().block(height)?))
            }
            "block_by_hash" => {
                let stores = self.node.stores();
                let block = match stores.meta_by_hash(arg(0).bytes())? {
                    Some(meta) => stores.block(meta.header.height)?,
                    None => None,
                };
                Ok(block_and_id(block))
            }
            "block_results" => {
                let height = self.height(int(0), self.last())?;
                let results = self.node.stores().results(height)?;
                let results = results
                    .ok_or_else(|| format!("could not find results for height #{height}"))?;
                Ok(encode::block_results(height, &results))
            }
            "block_search" => self.block_search(arg(0).str(), int(1), int(2), arg(3).str()),
            "blockchain" => self.blockchain(arg(0).int(), arg(1).int()),
            "broadcast_evidence" => self.broadcast_evidence(arg(0)),
            "broadcast_tx_async" => {
                self.take(arg(0).bytes())?;
                Ok(broadcast(&ResponseCheckTx::default(), arg(0).bytes()))
            }
            "broadcast_tx_sync" => {
                let response = self.take(arg(0).bytes())?;
                Ok(broadcast(&response, arg(0).bytes()))
            }
            "check_tx" => {
                let response = self.node.mempool().ask(arg(0).bytes())?;
                Ok(encode::check_tx(&response))
            }
            "commit" => self.commit(int(0)),
            "consensus_params" => {
                let height = self.height(int(0), self.next())?;
                let params = self.node.stores().params(height)?;
                Ok(J::obj([
                    ("block_height", J::i64s(height)),
                    ("consensus_params", celestia::consensus_params(&params)),
                ]))
            }
            "consensus_state" => {
                let state = self.node.round_state();
                let state = state.map_or(J::Null, |rs| encode::round_state_summary(&rs));
                Ok(J::obj([("round_state", state)]))
            }
            "dump_consensus_state" => Ok(self.dump_consensus_state()),
            // The node starts from a snapshot, and does not have it.
            "genesis" => Ok(J::obj([("genesis", J::Null)])),
            "genesis_chunked" => {
                Err("service configuration error, genesis chunks are not initialized".into())
            }
            "header" => {
                let height = self.height(int(0), self.last())?;
                let meta = self.node.stores().meta(height)?;
                let header = meta.map_or(J::Null, |meta| celestia::header(&meta.header));
                Ok(J::obj([("header", header)]))
            }
            "header_by_hash" => {
                let meta = self.node.stores().meta_by_hash(arg(0).bytes())?;
                let header = meta.map_or(J::Null, |meta| celestia::header(&meta.header));
                Ok(J::obj([("header", header)]))
            }
            "health" => Ok(J::Obj(vec![])),
            "net_info" => Ok(self.net_info()),
            "num_unconfirmed_txs" => {
                let (count, bytes) = self.unconfirmed();
                Ok(J::obj([
                    ("n_txs", encode::count(count)),
                    ("total", encode::count(count)),
                    ("total_bytes", encode::count(bytes)),
                    ("txs", J::Null),
                ]))
            }
            "status" => self.status(),
            "tx" => {
                let hash = arg(0).bytes();
                let found = self.index.txs.get(hash)?;
                let found =
                    found.ok_or_else(|| format!("tx ({}) not found", hex::encode_upper(hash)))?;
                self.tx(&found, J::hex(hash), arg(1).bool())
            }
            "tx_search" => {
                let query = arg(0).str();
                self.tx_search(query, arg(1).bool(), int(2), int(3), arg(4).str())
            }
            "unconfirmed_txs" => {
                // CometBFT gives one more than the limit.
                let txs = self.node.mempool().first(per_page(int(0)) + 1);
                let (count, bytes) = self.unconfirmed();
                Ok(J::obj([
                    ("n_txs", encode::count(txs.len())),
                    ("total", encode::count(count)),
                    ("total_bytes", encode::count(bytes)),
                    ("txs", J::Arr(txs.iter().map(|tx| J::b64(tx)).collect())),
                ]))
            }
            "validators" => {
                let height = self.height(int(0), self.next())?;
                let validators = self.node.stores().validators(height)?.validators;
                let some = &validators[page(int(1), per_page(int(2)), validators.len())?];
                Ok(J::obj([
                    ("block_height", J::i64s(height)),
                    (
                        "validators",
                        J::Arr(some.iter().map(celestia::validator).collect()),
                    ),
                    ("count", encode::count(some.len())),
                    ("total", encode::count(validators.len())),
                ]))
            }
            _ => Err(format!("{name} is not possible here")),
        }
    }

    /// The height of the last block.
    fn last(&self) -> i64 {
        self.node.stores().heights().1
    }

    /// `latestUncommittedHeight`
    fn next(&self) -> i64 {
        self.last() + i64::from(!self.node.syncing())
    }

    /// `getHeight`
    fn height(&self, wanted: Option<i128>, latest: i64) -> Result<i64, String> {
        let Some(height) = wanted else {
            return Ok(latest);
        };
        if height <= 0 {
            return Err(format!("height must be greater than 0, but got {height}"));
        }
        let first = self.node.stores().heights().0;
        match i64::try_from(height) {
            Ok(height) if height <= latest => {
                if height < first {
                    return Err(format!(
                        "height {height} is not available, lowest height is {first}"
                    ));
                }
                Ok(height)
            }
            _ => Err(format!(
                "height {height} must be less than or equal to the current blockchain height \
                 {latest}"
            )),
        }
    }

    fn unconfirmed(&self) -> (usize, usize) {
        let mempool = self.node.mempool();
        (mempool.len(), mempool.bytes())
    }

    /// Adds a transaction to the mempool. Clients look for some of the errors, which are
    /// those of CometBFT.
    pub(crate) fn take(&self, tx: &[u8]) -> Result<ResponseCheckTx, String> {
        let mempool = self.node.mempool();
        mempool.check(tx).map_err(|error| match error {
            NotTaken::Known => "tx already exists in cache".into(),
            NotTaken::TooLarge { size, max } => {
                format!("Tx too large. Max size is {max}, but got {size}")
            }
            NotTaken::Full { txs, bytes } => {
                let limits = mempool.limits();
                format!(
                    "mempool is full: number of txs {txs} (max: {}), total txs bytes {bytes} \
                     (max: {})",
                    limits.txs, limits.bytes
                )
            }
            // CometBFT only logs this one, and the client believes that it was taken.
            NotTaken::Gas { .. } | NotTaken::Failed(_) => error.to_string(),
        })
    }

    fn blockchain(&self, min: i128, max: i128) -> Result<J, String> {
        const LIMIT: i64 = 20;
        if min < 0 || max < 0 {
            return Err("heights must be non-negative".into());
        }
        let small = |height| i64::try_from(height).unwrap_or(i64::MAX);
        let (first, last) = self.node.stores().heights();
        let max = if max == 0 { last } else { small(max).min(last) };
        let min = small(min).max(1).max(first).max(max - LIMIT + 1);
        if min > max {
            return Err(format!(
                "min height {min} can't be greater than max height {max}"
            ));
        }
        let mut metas = vec![];
        for height in (min..=max).rev() {
            let meta = self.node.stores().meta(height)?;
            metas.push(meta.as_ref().map_or(J::Null, celestia::block_meta));
        }
        Ok(J::obj([
            ("last_height", J::i64s(last)),
            ("block_metas", J::Arr(metas)),
        ]))
    }

    fn commit(&self, height: Option<i128>) -> Result<J, String> {
        let stores = self.node.stores();
        let last = self.last();
        let height = self.height(height, last)?;
        let Some(meta) = stores.meta(height)? else {
            return Ok(J::Null);
        };
        let canonical = height != last;
        let commit = if canonical {
            stores.commit_in_next_block(height)?
        } else {
            stores.seen_commit(height)?
        };
        let commit = commit.as_ref().map_or(J::Null, celestia::commit);
        Ok(J::obj([
            (
                "signed_header",
                J::obj([
                    ("header", celestia::header(&meta.header)),
                    ("commit", commit),
                ]),
            ),
            ("canonical", J::Bool(canonical)),
        ]))
    }

    fn tx(&self, found: &TxResult, hash: J, prove: bool) -> Result<J, String> {
        let result = found.result.clone().unwrap_or_default();
        let mut tx = J::obj([
            ("hash", hash),
            ("height", J::i64s(found.height)),
            ("index", J::num(found.index)),
            ("tx_result", encode::tx_result(&result)),
            ("tx", J::b64(&found.tx)),
        ]);
        if prove && let Some((block, _)) = self.node.stores().block(found.height)? {
            let txs = block.block().data.txs.iter();
            let hashes: Vec<_> = txs.map(|tx| hash::sha256(&tx.0)).collect();
            let (root, proofs) = proofs_from_byte_slices(&hashes);
            let proof = proofs.get(found.index as usize).ok_or("no such index")?;
            tx.push("proof", encode::tx_proof(&root, &found.tx, proof));
        }
        Ok(tx)
    }

    fn tx_search(
        &self,
        query: &str,
        prove: bool,
        wanted: Option<i128>,
        size: Option<i128>,
        order: &str,
    ) -> Result<J, String> {
        let query = parse_query(query)?;
        let per_page = per_page(size);
        // The number of pages is only known afterwards.
        let start = wanted.and_then(|page| usize::try_from(page - 1).ok());
        let start = start.unwrap_or(0).saturating_mul(per_page);
        let (found, total) = self
            .index
            .txs
            .search_paged(&query, order, start, per_page)?;
        page(wanted, per_page, total)?;
        let mut txs = vec![];
        for tx in &found {
            txs.push(self.tx(tx, tx_hash(&tx.tx), prove)?);
        }
        Ok(J::obj([
            ("txs", J::Arr(txs)),
            ("total_count", encode::count(total)),
        ]))
    }

    fn block_search(
        &self,
        query: &str,
        wanted: Option<i128>,
        size: Option<i128>,
        order: &str,
    ) -> Result<J, String> {
        // CometBFT has no limit for the length here.
        let mut heights = self.index.blocks.search(&Query::new(query)?)?;
        heights.sort_unstable();
        match order {
            "asc" => {}
            "desc" | "" => heights.reverse(),
            _ => return Err("expected order_by to be either `asc` or `desc` or empty".into()),
        }
        let some = &heights[page(wanted, per_page(size), heights.len())?];
        let mut blocks = vec![];
        for height in some {
            if let Some(block) = self.node.stores().block(*height)? {
                blocks.push(block_and_id(Some(block)));
            }
        }
        Ok(J::obj([
            ("blocks", J::Arr(blocks)),
            ("total_count", encode::count(heights.len())),
        ]))
    }

    fn broadcast_evidence(&self, evidence: &Arg) -> Result<J, String> {
        let Arg::Evidence(evidence) = evidence else {
            return Err("no evidence was provided".into());
        };
        evidence
            .validate_basic()
            .map_err(|e| format!("evidence.ValidateBasic failed: {e}"))?;
        let hash = evidence.hash();
        self.node
            .evidence()
            .add_evidence((**evidence).clone())
            .map_err(|e| format!("failed to add evidence: {e}"))?;
        Ok(J::obj([("hash", J::b64(&hash))]))
    }

    fn dump_consensus_state(&self) -> J {
        let peers = self.node.peers();
        let peers = peers.iter().map(|(peer, state)| match state {
            Some(state) => J::obj([
                ("node_address", J::str(peer.socket_addr().to_string())),
                ("peer_state", encode::peer_state(state)),
            ]),
            None => J::obj([("node_address", J::str("")), ("peer_state", J::Null)]),
        });
        let peers = J::Arr(peers.collect());
        let state = self.node.round_state();
        let state = state.map_or(J::Null, |rs| encode::round_state(&rs));
        J::obj([("round_state", state), ("peers", peers)])
    }

    fn net_info(&self) -> J {
        let peers = self.node.peers();
        // With the address that others should use, which is not known here.
        let listeners = vec![J::str("Listener(@)")];
        J::obj([
            ("listening", J::Bool(self.node.listens())),
            ("listeners", J::Arr(listeners)),
            ("n_peers", encode::count(peers.len())),
            (
                "peers",
                J::Arr(peers.iter().map(|(peer, _)| encode::peer(peer)).collect()),
            ),
        ])
    }

    fn status(&self) -> Result<J, String> {
        let stores = self.node.stores();
        let (first, last) = stores.heights();
        let describe = |height: i64| {
            let meta = if height == 0 {
                None
            } else {
                stores.meta(height)?
            };
            Ok::<_, String>(match meta {
                Some(meta) => (
                    J::hex(&meta.block_id.hash),
                    J::hex(&meta.header.app_hash),
                    J::time(&meta.header.time),
                ),
                None => (J::str(""), J::str(""), J::time(&Time::from_unix(0, 0))),
            })
        };
        let (hash, app_hash, time) = describe(last)?;
        let (first_hash, first_app_hash, first_time) = describe(first)?;
        let address = self.key.address();
        let validators = stores.validators(self.next()).ok();
        let validator = validators.and_then(|validators| validators.get_by_address(&address));
        let power = validator.map_or(0, |(_, validator)| validator.voting_power);
        Ok(J::obj([
            ("node_info", encode::node_info(&self.node.info())),
            (
                "sync_info",
                J::obj([
                    ("latest_block_hash", hash),
                    ("latest_app_hash", app_hash),
                    ("latest_block_height", J::i64s(last)),
                    ("latest_block_time", time),
                    ("earliest_block_hash", first_hash),
                    ("earliest_app_hash", first_app_hash),
                    ("earliest_block_height", J::i64s(first)),
                    ("earliest_block_time", first_time),
                    ("catching_up", J::Bool(self.node.syncing())),
                ]),
            ),
            (
                "validator_info",
                J::obj([
                    ("address", J::hex(&address)),
                    ("pub_key", celestia::pub_key(&self.key)),
                    ("voting_power", J::i64s(power)),
                ]),
            ),
        ]))
    }

    /// `BroadcastTxCommit`: waits until the transaction is in a block. `client` can only
    /// do this once at a time for each transaction.
    pub(crate) async fn broadcast_tx_commit(
        self: &Arc<Self>,
        client: &str,
        tx: Vec<u8>,
    ) -> Result<J, String> {
        self.check_subscriptions(client)?;
        let hash = tx_hash(&tx);
        let query = format!(
            "tm.event='Tx' AND tx.hash='{}'",
            hex::encode_upper(hash::sha256(&tx))
        );
        let query = Query::new(&query)?;
        let mut events = (self.bus.subscribe(client, query.clone(), 1))
            .map_err(|e| format!("failed to subscribe to tx: {e}"))?;
        // Also if the client goes away meanwhile.
        let _subscribed = Subscribed {
            env: Arc::clone(self),
            client: client.to_owned(),
            query,
        };
        let env = Arc::clone(self);
        let checked = tokio::task::spawn_blocking(move || env.take(&tx)).await;
        let checked = checked
            .unwrap_or_else(|e| Err(e.to_string()))
            .map_err(|e| format!("error on broadcastTxCommit: {e}"))?;
        let (result, height) = if checked.code == 0 {
            let event = tokio::select! {
                event = events.out.recv() => event.ok_or("CometBFT exited".to_owned()),
                reason = &mut events.cancelled => {
                    Err(reason.unwrap_or_else(|_| "CometBFT exited".into()))
                }
                () = tokio::time::sleep(self.config.commit_timeout) => {
                    return Err("timed out waiting for tx to be included in a block".into());
                }
            };
            let event = event.map_err(|e| format!("txSub was canceled (reason: {e})"))?;
            let rpc::EventData::Tx { tx_result } = &*event.data else {
                return Err("another event".into());
            };
            (
                tx_result.result.clone().unwrap_or_default(),
                tx_result.height,
            )
        } else {
            Default::default()
        };
        Ok(J::obj([
            ("check_tx", encode::check_tx(&checked)),
            ("tx_result", encode::tx_result(&result)),
            ("hash", hash),
            ("height", J::i64s(height)),
        ]))
    }

    /// Whether the client may have another subscription.
    pub(crate) fn check_subscriptions(&self, client: &str) -> Result<(), String> {
        let (clients, each) = (
            self.config.max_subscription_clients,
            self.config.max_subscriptions_per_client,
        );
        if self.bus.num_clients() >= clients {
            return Err(format!("max_subscription_clients {clients} reached"));
        }
        if self.bus.num_client_subscriptions(client) >= each {
            return Err(format!("max_subscriptions_per_client {each} reached"));
        }
        Ok(())
    }
}

struct Subscribed {
    env: Arc<Env>,
    client: String,
    query: Query,
}

impl Drop for Subscribed {
    fn drop(&mut self) {
        // It is gone already if a buffer was full.
        let _ = self.env.bus.unsubscribe(&self.client, &self.query);
    }
}

fn broadcast(response: &ResponseCheckTx, tx: &[u8]) -> J {
    J::obj([
        ("code", J::num(response.code)),
        ("data", J::hex(&response.data)),
        ("log", J::str(&response.log)),
        ("codespace", J::str(&response.codespace)),
        ("hash", tx_hash(tx)),
    ])
}
