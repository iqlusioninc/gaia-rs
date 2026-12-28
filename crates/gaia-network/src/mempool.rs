//! Transactions that wait for a block (`mempool/clist_mempool.go`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::ops::Bound::{Excluded, Unbounded};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use celestia_core_proto::abci::{ExecTxResult, ResponseCheckTx};
use ctypes::Tx;
use gaia_execution::{Application, CheckTx, State, Transactions, tx_limits};
use mempool::LruTxCache;
use prost::encoding::encoded_len_varint;
use tokio::sync::watch;

use crate::blocksync::lock;

/// How much a [`Mempool`] holds. The default is CometBFT's.
#[derive(Debug, Clone, Copy)]
pub struct MempoolLimits {
    /// The number of transactions.
    pub txs: usize,
    /// Their bytes together.
    pub bytes: usize,
    /// The bytes of one. All nodes need the same, as they disconnect others that send
    /// larger ones.
    pub tx_bytes: usize,
    /// How many transactions it remembers, so that it does not check them again.
    pub remembered: usize,
}

impl Default for MempoolLimits {
    fn default() -> Self {
        Self {
            txs: 5000,
            bytes: 1 << 30,
            tx_bytes: 1 << 20,
            remembered: 10_000,
        }
    }
}

/// Why a transaction was not even given to the application, or not taken although that
/// accepts it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NotTaken {
    /// There is no room now.
    #[error("the mempool is full: {txs} transactions with {bytes} bytes")]
    Full {
        /// How many there are.
        txs: usize,
        /// Their size.
        bytes: usize,
    },
    /// It is too large for any mempool or for a block.
    #[error("the transaction has {size} bytes, more than {max}")]
    TooLarge {
        /// Its size.
        size: usize,
        /// The limit.
        max: i64,
    },
    /// It waits already, or was in a block.
    #[error("the transaction was here already")]
    Known,
    /// It asks for more gas than a block may use, or for a negative amount.
    #[error("the transaction wants {wanted} gas, but a block has {max}")]
    Gas {
        /// Its gas limit.
        wanted: i64,
        /// The limit for a block.
        max: i64,
    },
    /// The application has no answer.
    #[error("cannot check the transaction: {0}")]
    Failed(String),
}

/// A connection to a peer. A peer that comes back may have lost its transactions, and
/// so gets another number.
pub(crate) type Sender = u64;

type Key = [u8; 32];

pub(crate) struct Waiting {
    pub(crate) tx: Arc<[u8]>,
    key: Key,
    /// The last block when it was checked first.
    pub(crate) height: i64,
    gas_wanted: i64,
    /// They have it already.
    senders: Mutex<HashSet<Sender>>,
}

impl Waiting {
    pub(crate) fn is_from(&self, peer: Sender) -> bool {
        lock(&self.senders).contains(&peer)
    }

    fn add_sender(&self, peer: Option<Sender>) {
        lock(&self.senders).extend(peer);
    }
}

/// In the order in which they came, which is that of their numbers.
#[derive(Default)]
struct List {
    txs: BTreeMap<u64, Arc<Waiting>>,
    numbers: HashMap<Key, u64>,
    bytes: usize,
    last: u64,
}

impl List {
    fn get(&self, key: &Key) -> Option<&Arc<Waiting>> {
        self.txs.get(self.numbers.get(key)?)
    }

    fn add(&mut self, tx: Waiting) -> u64 {
        self.last += 1;
        self.numbers.insert(tx.key, self.last);
        self.bytes += tx.tx.len();
        self.txs.insert(self.last, Arc::new(tx));
        self.last
    }

    fn remove(&mut self, key: &Key) {
        let number = self.numbers.remove(key);
        if let Some(tx) = number.and_then(|number| self.txs.remove(&number)) {
            self.bytes -= tx.tx.len();
        }
    }
}

/// The rules after the last block.
pub(crate) struct Rules {
    pub(crate) checks: Arc<dyn CheckTx>,
    pub(crate) height: i64,
    pub(crate) max_bytes: i64,
    pub(crate) max_gas: i64,
}

impl Rules {
    fn after(app: &mut dyn Application, state: &State) -> Result<Self, String> {
        let (max_bytes, max_gas) = tx_limits(state);
        Ok(Self {
            checks: app.checks()?,
            height: state.last_block_height,
            max_bytes,
            max_gas,
        })
    }

    fn check(&self, tx: &[u8], again: bool) -> Result<ResponseCheckTx, String> {
        let check = AssertUnwindSafe(|| self.checks.check_tx(tx, again));
        std::panic::catch_unwind(check).unwrap_or_else(|_| Err("the check panicked".into()))
    }

    fn check_gas(&self, wanted: i64) -> Result<(), NotTaken> {
        let max = self.max_gas;
        if max != -1 && (wanted < 0 || wanted > max) {
            return Err(NotTaken::Gas { wanted, max });
        }
        Ok(())
    }
}

struct Shared {
    limits: MempoolLimits,
    /// Held while transactions are checked, so that none is added after a block for
    /// which it was not checked.
    rules: Mutex<Rules>,
    /// Never held for long.
    list: Mutex<List>,
    /// Those that were accepted at some time, or are being checked.
    known: Option<LruTxCache>,
    /// The number of the last transaction.
    last: watch::Sender<u64>,
    /// Consensus was not told yet that there are transactions.
    news: AtomicBool,
    /// There were transactions since the last block.
    noticed: AtomicBool,
}

/// Transactions that the application accepted and that are in no block yet. All clones
/// are the same mempool.
///
/// One that a peer sent goes to all others. After each block, the application checks
/// all again, and meanwhile no new ones are taken.
#[derive(Clone)]
pub struct Mempool(Arc<Shared>);

impl fmt::Debug for Mempool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "mempool with {} transactions", self.len())
    }
}

impl Default for Mempool {
    fn default() -> Self {
        Self::new(MempoolLimits::default())
    }
}

/// How many bytes it takes in a block.
fn encoded_len(tx: &[u8]) -> i64 {
    let len = tx.len();
    i64::try_from(1 + encoded_len_varint(len as u64) + len).unwrap_or(i64::MAX)
}

impl Mempool {
    /// Takes no transactions until an [`Executor`](gaia_execution::Executor) has it.
    #[must_use]
    pub fn new(limits: MempoolLimits) -> Self {
        Self(Arc::new(Shared {
            limits,
            rules: Mutex::new(Rules {
                checks: Arc::new(()),
                height: 0,
                max_bytes: 0,
                max_gas: -1,
            }),
            list: Mutex::default(),
            known: (limits.remembered > 0).then(|| LruTxCache::new(limits.remembered)),
            last: watch::Sender::new(0),
            news: AtomicBool::new(false),
            noticed: AtomicBool::new(false),
        }))
    }

    /// How much it holds.
    #[must_use]
    pub fn limits(&self) -> MempoolLimits {
        self.0.limits
    }

    /// The number of transactions.
    #[must_use]
    pub fn len(&self) -> usize {
        lock(&self.0.list).txs.len()
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How many bytes they have together.
    #[must_use]
    pub fn bytes(&self) -> usize {
        lock(&self.0.list).bytes
    }

    /// The first transactions, up to this number.
    #[must_use]
    pub fn first(&self, count: usize) -> Vec<Arc<[u8]>> {
        let list = lock(&self.0.list);
        let first = list.txs.values().take(count);
        first.map(|waiting| Arc::clone(&waiting.tx)).collect()
    }

    /// Only asks the application about a transaction.
    pub fn ask(&self, tx: &[u8]) -> Result<ResponseCheckTx, String> {
        lock(&self.0.rules).check(tx, false)
    }

    /// Asks the application about a transaction, and takes it if the answer has code 0.
    /// Then all peers get it.
    pub fn check(&self, tx: &[u8]) -> Result<ResponseCheckTx, NotTaken> {
        self.check_from(tx, None)
    }

    pub(crate) fn check_from(
        &self,
        tx: &[u8],
        sender: Option<Sender>,
    ) -> Result<ResponseCheckTx, NotTaken> {
        let this = &*self.0;
        let rules = lock(&this.rules);
        self.check_room(tx)?;
        let size = tx.len();
        if size > this.limits.tx_bytes {
            let max = i64::try_from(this.limits.tx_bytes).unwrap_or(i64::MAX);
            return Err(NotTaken::TooLarge { size, max });
        }
        if encoded_len(tx) > rules.max_bytes {
            let max = rules.max_bytes;
            return Err(NotTaken::TooLarge { size, max });
        }
        let key = hash::sha256(tx);
        if !self.remember(key) {
            if let Some(waiting) = lock(&this.list).get(&key) {
                waiting.add_sender(sender);
            }
            return Err(NotTaken::Known);
        }

        // One that is refused may be good later.
        let response = rules.check(tx, false).map_err(NotTaken::Failed);
        let response = response.inspect_err(|_| self.forget(&key))?;
        if response.code != 0 {
            self.forget(&key);
            return Ok(response);
        }
        let room = rules.check_gas(response.gas_wanted);
        let room = room.and_then(|()| self.check_room(tx));
        room.inspect_err(|_| self.forget(&key))?;

        let mut list = lock(&this.list);
        if let Some(waiting) = list.get(&key) {
            // It was forgotten since, because there were many others.
            waiting.add_sender(sender);
            return Ok(response);
        }
        let number = list.add(Waiting {
            tx: tx.into(),
            key,
            height: rules.height,
            gas_wanted: response.gas_wanted,
            senders: Mutex::new(sender.into_iter().collect()),
        });
        drop(list);
        this.last.send_replace(number);
        self.notice();
        Ok(response)
    }

    fn check_room(&self, tx: &[u8]) -> Result<(), NotTaken> {
        let (list, limits) = (lock(&self.0.list), &self.0.limits);
        let (txs, bytes) = (list.txs.len(), list.bytes);
        if txs >= limits.txs || tx.len().saturating_add(bytes) > limits.bytes {
            return Err(NotTaken::Full { txs, bytes });
        }
        Ok(())
    }

    /// Returns false if it was known already.
    fn remember(&self, key: Key) -> bool {
        self.0.known.as_ref().is_none_or(|known| known.push(key))
    }

    fn forget(&self, key: &Key) {
        if let Some(known) = &self.0.known {
            known.remove(key);
        }
    }

    /// `notifyTxsAvailable`
    fn notice(&self) {
        if !self.0.noticed.swap(true, Ordering::SeqCst) {
            self.0.news.store(true, Ordering::SeqCst);
        }
    }

    /// `TxsAvailable`: whether there are transactions. True once for each height.
    pub(crate) fn take_news(&self) -> bool {
        self.0.news.swap(false, Ordering::SeqCst)
    }

    /// Changes with each new transaction.
    pub(crate) fn last(&self) -> watch::Receiver<u64> {
        self.0.last.subscribe()
    }

    /// The first transaction after the one with this number.
    pub(crate) fn after(&self, number: u64) -> Option<(u64, Arc<Waiting>)> {
        let list = lock(&self.0.list);
        let mut rest = list.txs.range((Excluded(number), Unbounded));
        rest.next().map(|(number, tx)| (*number, Arc::clone(tx)))
    }

    /// `Update`, after a block with these.
    pub(crate) fn update(&self, new: Rules, txs: &[Tx], results: &[ExecTxResult]) {
        let mut rules = lock(&self.0.rules);
        *rules = new;
        self.0.noticed.store(false, Ordering::SeqCst);
        for (tx, result) in txs.iter().zip(results) {
            let key = hash::sha256(&tx.0);
            if result.code == 0 {
                self.remember(key);
            } else {
                // It may be good later.
                self.forget(&key);
            }
            lock(&self.0.list).remove(&key);
        }

        let waiting: Vec<_> = lock(&self.0.list).txs.values().cloned().collect();
        for waiting in waiting {
            let why = match rules.check(&waiting.tx, true) {
                Ok(r) if r.code != 0 => format!("code {}: {}", r.code, r.log),
                Ok(r) => match rules.check_gas(r.gas_wanted) {
                    Ok(()) => continue,
                    Err(e) => e.to_string(),
                },
                Err(e) => e,
            };
            tracing::debug!(why, "a transaction is no longer valid");
            lock(&self.0.list).remove(&waiting.key);
            self.forget(&waiting.key);
        }
        if !self.is_empty() {
            self.notice();
        }
    }
}

impl Transactions for Mempool {
    /// `ReapMaxBytesMaxGas`
    fn next(&mut self, max_bytes: i64, max_gas: i64) -> Vec<Vec<u8>> {
        let list = lock(&self.0.list);
        let (mut bytes, mut gas) = (0i64, 0i64);
        let fits = |waiting: &&Arc<Waiting>| {
            bytes = bytes.saturating_add(encoded_len(&waiting.tx));
            // Gas is only limited together with that of each one.
            gas = gas.wrapping_add(waiting.gas_wanted);
            (max_bytes <= -1 || bytes <= max_bytes) && (max_gas <= -1 || gas <= max_gas)
        };
        let next = list.txs.values().take_while(fits);
        next.map(|waiting| waiting.tx.to_vec()).collect()
    }

    fn start(&mut self, app: &mut dyn Application, state: &State) -> Result<(), String> {
        *lock(&self.0.rules) = Rules::after(app, state)?;
        Ok(())
    }

    fn committed(
        &mut self,
        app: &mut dyn Application,
        state: &State,
        txs: &[Tx],
        results: &[ExecTxResult],
    ) -> Result<(), String> {
        self.update(Rules::after(app, state)?, txs, results);
        Ok(())
    }
}

/// For the comparison with CometBFT's.
#[cfg(test)]
impl Mempool {
    pub(crate) fn all(&self) -> Vec<Vec<u8>> {
        let list = lock(&self.0.list);
        assert_eq!(list.numbers.len(), list.txs.len());
        let bytes: usize = list.txs.values().map(|waiting| waiting.tx.len()).sum();
        assert_eq!(list.bytes, bytes);
        list.txs.values().map(|w| w.tx.to_vec()).collect()
    }
}
