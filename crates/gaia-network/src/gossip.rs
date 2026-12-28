//! Sends transactions to other nodes, and takes theirs (`mempool/reactor.go`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use celestia_core_proto::gogo_decode;
use p2p::{ChannelDescriptor, Envelope, NodeId, Peer};
use prost::Message as _;
use tokio::runtime::Handle;

use crate::blocksync::lock;
use crate::mempool::{Sender, Waiting};
use crate::{Consensus, Mempool};

pub(crate) const MEMPOOL_CHANNEL: u8 = 0x30;
/// `PeerCatchupSleepIntervalMS`
const CATCHUP_INTERVAL: Duration = Duration::from_millis(100);
/// How soon a task notices that its peer is gone.
const IDLE_INTERVAL: Duration = Duration::from_secs(1);

/// `tendermint.mempool.Message`. Celestia's has more, which others would ignore.
#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct Message {
    #[prost(message, optional, tag = "1")]
    pub(crate) txs: Option<Txs>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct Txs {
    #[prost(bytes = "vec", repeated, tag = "1")]
    pub(crate) txs: Vec<Vec<u8>>,
}

impl Message {
    pub(crate) fn new(txs: Vec<Vec<u8>>) -> Self {
        Self {
            txs: Some(Txs { txs }),
        }
    }
}

/// What to do with a transaction for a peer.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Do {
    Send,
    /// The peer has it.
    Skip,
    /// The peer is behind and would refuse it. It may lag by a block.
    Wait,
}

pub(crate) fn what_to_do(waiting: &Waiting, peer: Sender, height: Option<i64>) -> Do {
    if height.is_none_or(|height| height < waiting.height - 1) {
        Do::Wait
    } else if waiting.is_from(peer) {
        Do::Skip
    } else {
        Do::Send
    }
}

/// Exchanges the transactions of a [`Mempool`].
pub(crate) struct Gossip {
    mempool: Mempool,
    /// Knows how far the peers are.
    consensus: Arc<Consensus>,
    peers: Mutex<HashMap<NodeId, Sender>>,
    senders: AtomicU64,
    stopped: AtomicBool,
    runtime: OnceLock<Handle>,
    me: Weak<Self>,
}

impl Gossip {
    pub(crate) fn new(mempool: Mempool, consensus: Arc<Consensus>) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            mempool,
            consensus,
            peers: Mutex::default(),
            senders: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
            runtime: OnceLock::new(),
            me: me.clone(),
        })
    }

    /// Takes the transactions in a message. On an error, the peer must be disconnected
    /// (`FilterMsgBytes`).
    pub(crate) fn handle(&self, sender: Sender, message: &[u8]) -> Result<(), String> {
        let message: Message = gogo_decode(message).map_err(|e| e.to_string())?;
        let txs = message.txs.unwrap_or_default().txs;
        if txs.is_empty() {
            return Err("a message without transactions".into());
        }
        if txs.iter().any(Vec::is_empty) {
            return Err("an empty transaction".into());
        }
        let max = self.mempool.limits().tx_bytes;
        let size: usize = txs.iter().map(Vec::len).sum();
        if size > max {
            return Err(format!("{size} bytes of transactions, more than {max}"));
        }
        for tx in txs {
            match self.mempool.check_from(&tx, Some(sender)) {
                Ok(response) if response.code == 0 => {}
                Ok(response) => tracing::debug!(
                    code = response.code,
                    log = response.log,
                    "the application refused a transaction"
                ),
                Err(why) => tracing::debug!(%why, "a transaction was not taken"),
            }
        }
        Ok(())
    }

    /// `broadcastTxRoutine`
    async fn send(self: Arc<Self>, peer: Arc<Peer>, number: Sender) {
        let mut last = self.mempool.last();
        let mut sent = 0;
        while peer.is_running() && !self.stopped.load(Ordering::SeqCst) {
            let Some((next, waiting)) = self.mempool.after(sent) else {
                let _ = tokio::time::timeout(IDLE_INTERVAL, last.changed()).await;
                continue;
            };
            let height = self.consensus.peer_height(&peer.id());
            let done = match what_to_do(&waiting, number, height) {
                Do::Wait => false,
                Do::Skip => true,
                Do::Send => {
                    let message = Message::new(vec![waiting.tx.to_vec()]);
                    peer.send(MEMPOOL_CHANNEL, message.encode_to_vec()).await
                }
            };
            if done {
                sent = next;
            } else {
                tokio::time::sleep(CATCHUP_INTERVAL).await;
            }
        }
    }
}

impl p2p::Reactor for Gossip {
    fn name(&self) -> String {
        "MEMPOOL".into()
    }

    fn channels(&self) -> Vec<ChannelDescriptor> {
        let largest = Message::new(vec![vec![0; self.mempool.limits().tx_bytes]]);
        vec![ChannelDescriptor {
            recv_message_capacity: largest.encoded_len(),
            ..ChannelDescriptor::new(MEMPOOL_CHANNEL, 5)
        }]
    }

    fn on_start(self: Arc<Self>) -> Result<(), String> {
        self.runtime.get_or_init(Handle::current);
        Ok(())
    }

    fn on_stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    fn init_peer(&self, peer: &Arc<Peer>) -> Result<(), String> {
        let number = self.senders.fetch_add(1, Ordering::SeqCst);
        lock(&self.peers).insert(peer.id(), number);
        Ok(())
    }

    fn add_peer(&self, peer: &Arc<Peer>) {
        let number = lock(&self.peers).get(&peer.id()).copied();
        // Some nodes have no mempool.
        let takes = peer.node_info().has_channel(MEMPOOL_CHANNEL);
        if let (Some(me), Some(number), Some(runtime), true) =
            (self.me.upgrade(), number, self.runtime.get(), takes)
        {
            runtime.spawn(me.send(peer.clone(), number));
        }
    }

    fn remove_peer(&self, peer: &Arc<Peer>, _: &str) {
        lock(&self.peers).remove(&peer.id());
    }

    fn receive(&self, envelope: Envelope) -> Result<(), String> {
        let id = envelope.src.id();
        let Some(sender) = lock(&self.peers).get(&id).copied() else {
            return Ok(());
        };
        // The application needs a while for each. This holds back only this peer.
        tokio::task::block_in_place(|| self.handle(sender, &envelope.message))
    }
}
