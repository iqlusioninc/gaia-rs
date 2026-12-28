//! Block sync (`blocksync/reactor.go`).

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, sync_channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use blocksync::msgs::{self, validate_block_sync_bytes, validate_msg};
use blocksync::pool::{QUEUED_ERRORS_MAX, QUEUED_REQUESTS_MAX, REQUEST_INTERVAL};
use blocksync::{BLOCKSYNC_CHANNEL, BlockPool, BlockRequest, PeerError};
use celestia_core_proto::gogo_decode;
use celestia_core_proto::tendermint::blocksync as pb;
use ctypes::{Commit, PartSet};
use gaia_consensus::{Blocks as _, Chain, Halt, Proposed};
use gaia_execution::{Application, Executor, Stores, Transactions};
use p2p::{ChannelDescriptor, Envelope, Peer, Switch, WeakSwitch};
use prost::Message as _;
use tokio::runtime::Handle;

/// The largest block (`MaxBlockSizeBytes`) with what is around it.
const MAX_MESSAGE: usize = (100 << 20) + 5;

/// How often to ask all peers for their height. CometBFT does it every 10 seconds
/// and then lets consensus take over. This node goes on, so it asks more often once
/// it has all blocks.
const STATUS_INTERVAL: Duration = Duration::from_secs(10);
const STATUS_INTERVAL_AT_TIP: Duration = Duration::from_secs(1);

/// How far block sync is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status {
    /// The height of the next block.
    pub height: i64,
    /// The highest block that a peer says it has.
    pub highest: i64,
    /// How many peers told their heights.
    pub peers: usize,
    /// Whether this node has all blocks that it can get.
    pub caught_up: bool,
}

/// Gets blocks from other nodes, and gives them those in the stores.
pub struct BlockSync {
    stores: Stores,
    pool: BlockPool,
    queues: Mutex<Option<(Receiver<BlockRequest>, Receiver<PeerError>)>>,
    /// How many blocks each peer still owes an answer about. Peers cannot make this
    /// node decode a block that it did not ask for.
    asked: Mutex<HashMap<String, usize>>,
    arrived: (Mutex<()>, Condvar),
    switch: Mutex<WeakSwitch>,
    runtime: OnceLock<Handle>,
    stopped: AtomicBool,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl fmt::Debug for BlockSync {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "block sync at {}", self.pool.height())
    }
}

/// `BlockResponse` with the block still encoded: Celestia's type would lose what
/// [`Proposed::decode`] needs to see.
#[derive(Clone, PartialEq, prost::Message)]
struct EncodedResponse {
    #[prost(bytes = "vec", optional, tag = "1")]
    block: Option<Vec<u8>>,
    #[prost(bytes = "vec", optional, tag = "2")]
    extended_commit: Option<Vec<u8>>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct EncodedMessage {
    #[prost(message, optional, tag = "3")]
    block_response: Option<EncodedResponse>,
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl BlockSync {
    /// Starts after the last block of this node.
    #[must_use]
    pub fn new<A: Application, T: Transactions>(node: &Executor<A, T>) -> Arc<Self> {
        let state = node.state();
        let next = match state.last_block_height {
            0 => state.initial_height,
            last => last + 1,
        };
        let (requests, requests_out) = sync_channel(QUEUED_REQUESTS_MAX);
        let (errors, errors_out) = sync_channel(QUEUED_ERRORS_MAX);
        Arc::new(Self {
            stores: node.stores().clone(),
            pool: BlockPool::new(next, requests, errors, Instant::now()),
            queues: Mutex::new(Some((requests_out, errors_out))),
            asked: Mutex::default(),
            arrived: Default::default(),
            switch: Mutex::default(),
            runtime: OnceLock::new(),
            stopped: AtomicBool::new(false),
            thread: Mutex::default(),
        })
    }

    /// How far it is.
    #[must_use]
    pub fn status(&self) -> Status {
        Status {
            height: self.pool.height(),
            highest: self.pool.max_peer_height(),
            peers: self.pool.num_peers(),
            caught_up: self.pool.is_caught_up(Instant::now()),
        }
    }

    /// Asks for no more blocks, because consensus takes over. Others still get theirs.
    pub fn finish(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.pool.stop();
    }

    /// Waits for the next block, checks and executes it. `None` if there was none in
    /// this time. A block is only checked when the next one is there too, because
    /// that has the commit for it.
    ///
    /// The node must be the one that this was made for, and must stop on an error.
    pub fn step<A: Application, T: Transactions>(
        &self,
        node: &mut Executor<A, T>,
        wait: Duration,
    ) -> Result<Option<Arc<Proposed>>, Halt> {
        let until = Instant::now() + wait;
        loop {
            if let Some(block) = self.try_step(node)? {
                return Ok(Some(block));
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            // Not longer, because a block may have arrived before this waits.
            let left = left.min(Duration::from_millis(50));
            let (guard, arrived) = (lock(&self.arrived.0), &self.arrived.1);
            drop(arrived.wait_timeout(guard, left));
        }
    }

    fn try_step<A: Application, T: Transactions>(
        &self,
        node: &mut Executor<A, T>,
    ) -> Result<Option<Arc<Proposed>>, Halt> {
        let blocks = self.pool.peek_shared();
        let (Some(first), Some(second)) = (blocks.first, blocks.second) else {
            return Ok(None);
        };
        let chain = node.chain();
        let height = first.header.height;
        let last = chain.last_block_height;
        if last > 0 && height != last + 1 {
            return Err(Halt(format!(
                "block sync is at {height}, the node at {last}"
            )));
        }
        if chain.params.abci.vote_extensions_enabled(height) != Ok(false) {
            return Err(Halt("vote extensions are not supported".into()));
        }
        let checked = Proposed::new((*first).clone())
            .and_then(|block| Ok((block.parts()?, block)))
            .map_err(|e| e.to_string())
            .and_then(|(parts, block)| {
                let commit = second.last_commit.clone().unwrap_or_default();
                check(node, &chain, &block, &parts, &commit)?;
                Ok((Arc::new(block), parts, commit))
            });
        let (block, parts, commit) = match checked {
            Ok(checked) => checked,
            Err(e) => {
                self.refuse(height, &e);
                return Ok(None);
            }
        };
        self.pool.pop_request();
        node.save_block(&block, &parts, commit)?;
        node.apply_block(&chain, &block, &parts)?;
        Ok(Some(block))
    }

    /// Either the block or the commit in the next one is wrong, so both peers go.
    fn refuse(&self, height: i64, error: &str) {
        tracing::error!(height, error, "a peer gave a wrong block");
        for height in [height, height + 1] {
            let peer = self
                .pool
                .remove_peer_and_redo_all_peer_requests(height, Instant::now());
            self.disconnect(&peer, error);
        }
    }

    fn switch(&self) -> Option<Switch> {
        lock(&self.switch).upgrade()
    }

    fn peer(&self, id: &str) -> Option<Arc<Peer>> {
        self.switch()?.get_peer(&id.parse().ok()?)
    }

    fn send(&self, peer: &str, message: Vec<u8>) -> bool {
        self.peer(peer)
            .is_some_and(|peer| peer.try_send(BLOCKSYNC_CHANNEL, message))
    }

    fn disconnect(&self, id: &str, reason: &str) {
        let (Some(switch), Some(peer)) = (self.switch(), self.peer(id)) else {
            return;
        };
        if let Some(runtime) = self.runtime.get() {
            // It starts a task that connects again later.
            let _context = runtime.enter();
            switch.stop_peer_for_error(&peer, reason);
        }
    }

    fn ask(&self, request: &BlockRequest) {
        let peer = &request.peer_id;
        *lock(&self.asked).entry(peer.clone()).or_default() += 1;
        if !self.send(peer, msgs::block_request(request.height)) {
            // The pool asks again after a while.
            self.answered(peer);
        }
    }

    /// Returns whether the peer owed an answer.
    fn answered(&self, peer: &str) -> bool {
        let mut asked = lock(&self.asked);
        let Some(count) = asked.get_mut(peer) else {
            return false;
        };
        *count -= 1;
        if *count == 0 {
            asked.remove(peer);
        }
        true
    }

    /// Lets the pool ask for blocks, until the network stops.
    fn run(&self, requests: &Receiver<BlockRequest>, errors: &Receiver<PeerError>) {
        let mut asked = Instant::now();
        while !self.stopped.load(Ordering::SeqCst) {
            let now = Instant::now();
            self.pool.tick(now);
            for request in requests.try_iter() {
                self.ask(&request);
            }
            for error in errors.try_iter() {
                self.disconnect(&error.peer_id, &error.to_string());
            }
            let interval = if self.pool.is_caught_up(now) {
                STATUS_INTERVAL_AT_TIP
            } else {
                STATUS_INTERVAL
            };
            if now.duration_since(asked) >= interval {
                asked = now;
                for peer in self.switch().iter().flat_map(Switch::peers) {
                    let _ = peer.try_send(BLOCKSYNC_CHANNEL, msgs::status_request());
                }
            }
            std::thread::sleep(REQUEST_INTERVAL);
        }
    }

    fn our_status(&self) -> Vec<u8> {
        let (first, last) = self.stores.heights();
        msgs::status_response(first, last)
    }

    /// Handles a message, and returns the answer to it. On an error, the peer must
    /// be disconnected.
    pub(crate) fn handle(&self, peer: &str, message: &[u8]) -> Result<Option<Vec<u8>>, String> {
        use pb::message::Sum;

        validate_block_sync_bytes(message).map_err(|e| e.to_string())?;
        let encoded: EncodedMessage = gogo_decode(message).map_err(|e| e.to_string())?;
        if let Some(response) = encoded.block_response {
            if !self.answered(peer) {
                return Err("a block that this node did not ask for".into());
            }
            self.add_block(peer, response)?;
            return Ok(None);
        }
        let message: pb::Message = gogo_decode(message).map_err(|e| e.to_string())?;
        validate_msg(&message).map_err(|e| e.to_string())?;
        match message.sum {
            Some(Sum::BlockRequest(request)) => self.block_response(request.height),
            Some(Sum::StatusRequest(_)) => Ok(Some(self.our_status())),
            Some(Sum::StatusResponse(status)) => {
                let now = Instant::now();
                self.pool
                    .set_peer_range(peer, status.base, status.height, now);
                Ok(None)
            }
            Some(Sum::NoBlockResponse(response)) => {
                self.answered(peer);
                self.pool.redo_request_from(response.height, peer);
                Ok(None)
            }
            Some(Sum::BlockResponse(_)) | None => Ok(None),
        }
    }

    fn add_block(&self, peer: &str, response: EncodedResponse) -> Result<(), String> {
        // Only sent if vote extensions are enabled, which this does not support.
        if response.extended_commit.is_some() {
            return Err("a block with an extended commit".into());
        }
        let bytes = response.block.ok_or("a response without a block")?;
        let block = Proposed::decode(&bytes).map_err(|e| format!("invalid block: {e}"))?;
        let block = block.block().clone();
        let added = self
            .pool
            .add_block(peer, block, None, bytes.len(), Instant::now());
        match added {
            Ok(_) => self.arrived.1.notify_all(),
            // If the peer is to blame, the pool has reported it.
            Err(error) => tracing::debug!(peer, error, "a block is not needed"),
        }
        Ok(())
    }

    fn block_response(&self, height: i64) -> Result<Option<Vec<u8>>, String> {
        match self.stores.encoded_block(height) {
            Ok(Some((block, _))) => {
                let message = EncodedMessage {
                    block_response: Some(EncodedResponse {
                        block: Some(block),
                        extended_commit: None,
                    }),
                };
                Ok(Some(message.encode_to_vec()))
            }
            Ok(None) => Ok(Some(msgs::no_block_response(height))),
            // Not the fault of the peer.
            Err(error) => {
                tracing::error!(height, error, "failed to load a block");
                Ok(None)
            }
        }
    }
}

/// Whether the block is the next one, which this commit is for. Unlike CometBFT, this
/// also checks the commit in the block again.
pub(crate) fn check<A: Application, T: Transactions>(
    node: &mut Executor<A, T>,
    chain: &Chain,
    block: &Proposed,
    parts: &PartSet,
    commit: &Commit,
) -> Result<(), String> {
    let height = block.block().header.height;
    let id = block.id(parts);
    ctypes::verify_commit(&chain.chain_id, &chain.validators, &id, height, commit)
        .map_err(|e| format!("commit for block {height}: {e}"))?;
    node.validate_block(chain, block)
}

impl p2p::Reactor for BlockSync {
    fn name(&self) -> String {
        "BLOCKSYNC".into()
    }

    fn channels(&self) -> Vec<ChannelDescriptor> {
        vec![ChannelDescriptor {
            send_queue_capacity: 1000,
            recv_buffer_capacity: 50 * 4096,
            recv_message_capacity: MAX_MESSAGE,
            ..ChannelDescriptor::new(BLOCKSYNC_CHANNEL, 5)
        }]
    }

    fn set_switch(&self, switch: WeakSwitch) {
        *lock(&self.switch) = switch;
    }

    fn on_start(self: Arc<Self>) -> Result<(), String> {
        let (requests, errors) = lock(&self.queues)
            .take()
            .ok_or("block sync cannot start twice")?;
        self.runtime.get_or_init(Handle::current);
        self.pool.start(Instant::now());
        let this = Arc::clone(&self);
        let thread = std::thread::Builder::new()
            .name("block-sync".into())
            .spawn(move || this.run(&requests, &errors))
            .map_err(|e| e.to_string())?;
        *lock(&self.thread) = Some(thread);
        Ok(())
    }

    fn on_stop(&self) {
        self.finish();
        // It has the databases. RocksDB aborts if the process ends while they close.
        if let Some(thread) = lock(&self.thread).take() {
            let _ = thread.join();
        }
    }

    fn add_peer(&self, peer: &Arc<Peer>) {
        // It answers with its own, and then the pool knows it.
        let _ = peer.try_send(BLOCKSYNC_CHANNEL, self.our_status());
    }

    fn remove_peer(&self, peer: &Arc<Peer>, _: &str) {
        let id = peer.id().to_string();
        self.pool.remove_peer(&id);
        lock(&self.asked).remove(&id);
    }

    fn receive(&self, envelope: Envelope) -> Result<(), String> {
        let answer = self.handle(&envelope.src.id().to_string(), &envelope.message)?;
        if let Some(answer) = answer {
            let _ = envelope.src.try_send(BLOCKSYNC_CHANNEL, answer);
        }
        Ok(())
    }
}

/// What the network does, for tests without one.
#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
impl BlockSync {
    pub(crate) fn take_queues(&self) -> (Receiver<BlockRequest>, Receiver<PeerError>) {
        lock(&self.queues).take().unwrap()
    }

    pub(crate) fn start_pool(&self, now: Instant) {
        self.pool.start(now);
    }

    pub(crate) fn tick(&self, now: Instant) {
        self.pool.tick(now);
    }

    pub(crate) fn owes(&self, peer: &str) {
        *lock(&self.asked).entry(peer.to_owned()).or_default() += 1;
    }

    pub(crate) fn forget(&self, peer: &str) {
        self.pool.remove_peer(peer);
        lock(&self.asked).remove(peer);
    }

    pub(crate) fn is_banned(&self, peer: &str) -> bool {
        self.pool.is_peer_banned(peer, Instant::now())
    }
}
