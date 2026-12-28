//! A node that gets the blocks that it lacks, and then takes part in consensus or
//! follows it.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use consensus::Wal;
use consensus::peer_state::PeerState;
use consensus::ticker::system_now;
use gaia_consensus::{Halt, Parts, RoundState, Runner};
use gaia_execution::{Application, Executor, Stores};
use p2p::pex::AddrBook;
use p2p::{NodeInfo, Peer, Reactor};
use privval::PrivValidator;

use crate::gossip::Gossip;
use crate::{BlockSync, Consensus, Listener, Mempool, Network, StartError, Status};

/// How a node takes part in consensus.
pub struct Role {
    /// Its timeouts, and whether it looks for its own signatures first.
    pub config: gaia_consensus::Config,
    /// The write-ahead log.
    pub log: Box<dyn Wal>,
    /// Signs for a validator, or `None` if this node only follows.
    pub signer: Option<Box<dyn PrivValidator>>,
}

impl fmt::Debug for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let role = if self.signer.is_some() {
            "validator"
        } else {
            "follower"
        };
        f.write_str(role)
    }
}

enum Stage<A> {
    /// It gets blocks that the validators agreed on earlier.
    Sync(Box<Executor<A, Mempool>>, Role),
    Consensus(Box<Runner<Executor<A, Mempool>>>),
    Halted(Halt),
}

/// A node with its connections.
pub struct Node<A> {
    stage: Stage<A>,
    mempool: Mempool,
    stores: Stores,
    evidence: evidence::Pool,
    sync: Arc<BlockSync>,
    pub(crate) consensus: Arc<Consensus>,
    network: Network,
}

impl<A> fmt::Debug for Node<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.stage {
            Stage::Sync(..) => write!(f, "{:?}", self.sync),
            Stage::Consensus(runner) => write!(f, "{runner:?}"),
            Stage::Halted(halt) => write!(f, "halted: {halt}"),
        }
    }
}

impl<A: Application> Node<A> {
    /// Connects to the other nodes. Then call [`Self::step`] again and again.
    pub fn start(
        executor: Executor<A, Mempool>,
        role: Role,
        config: crate::Config,
    ) -> Result<Self, StartError> {
        let sync = BlockSync::new(&executor);
        let initial = executor.state().initial_height;
        let consensus = Consensus::new(executor.stores().clone(), initial);
        let mempool = executor.txs().clone();
        let (stores, evidence) = (executor.stores().clone(), executor.evidence().clone());
        let gossip = Gossip::new(mempool.clone(), consensus.clone());
        let network = {
            let evidence = Arc::new(evidence::Reactor::new(evidence.clone()));
            let reactors: Vec<Arc<dyn Reactor>> =
                vec![sync.clone(), consensus.clone(), gossip, evidence];
            Network::start(config, reactors)?
        };
        Ok(Self {
            stage: Stage::Sync(Box::new(executor), role),
            mempool,
            stores,
            evidence,
            sync,
            consensus,
            network,
        })
    }

    /// Runs the node for this long, or until it executed a block. Then this returns
    /// true. The node must stop on an error.
    pub fn step(&mut self, wait: Duration) -> Result<bool, Halt> {
        let result = self.try_step(wait);
        if let Err(halt) = &result {
            self.stage = Stage::Halted(halt.clone());
        }
        result
    }

    fn try_step(&mut self, wait: Duration) -> Result<bool, Halt> {
        let until = Instant::now() + wait;
        while let Stage::Sync(executor, role) = &mut self.stage {
            // Nobody else has blocks.
            let alone = is_only_validator(executor, role);
            if alone || self.sync.status().caught_up {
                self.start_consensus()?;
                break;
            }
            let left = until.saturating_duration_since(Instant::now());
            let piece = left.min(Duration::from_millis(200));
            if self.sync.step(executor, piece)?.is_some() {
                return Ok(true);
            }
            if left.is_zero() {
                return Ok(false);
            }
        }
        let left = until.saturating_duration_since(Instant::now());
        match &mut self.stage {
            Stage::Consensus(runner) => self.consensus.step(runner, left),
            Stage::Halted(halt) => Err(halt.clone()),
            Stage::Sync(..) => Ok(false),
        }
    }

    fn start_consensus(&mut self) -> Result<(), Halt> {
        self.sync.finish();
        let halted = Stage::Halted(Halt("consensus did not start".into()));
        let Stage::Sync(executor, role) = std::mem::replace(&mut self.stage, halted) else {
            return Ok(());
        };
        let chain = executor.chain();
        if role.config.timeouts.waits_for_txs() {
            self.consensus.wait_for(self.mempool.clone());
        }
        let parts = Parts {
            log: role.log,
            signer: role.signer,
            clock: Box::new(system_now),
            events: self.consensus.events(),
            blocks: *executor,
        };
        let runner = Runner::start(role.config, chain, parts).map_err(|e| Halt(e.to_string()))?;
        self.consensus.start(&runner);
        self.stage = Stage::Consensus(Box::new(runner));
        Ok(())
    }

    /// What has the state and the blocks, unless the node halted.
    pub fn executor(&mut self) -> Option<&mut Executor<A, Mempool>> {
        match &mut self.stage {
            Stage::Sync(executor, _) => Some(executor),
            Stage::Consensus(runner) => Some(runner.blocks()),
            Stage::Halted(_) => None,
        }
    }

    /// How far block sync is, or `None` after it.
    #[must_use]
    pub fn sync_status(&self) -> Option<Status> {
        matches!(self.stage, Stage::Sync(..)).then(|| self.sync.status())
    }

    /// The transactions that wait for a block.
    #[must_use]
    pub fn mempool(&self) -> &Mempool {
        &self.mempool
    }

    /// What clients may see of it.
    #[must_use]
    pub fn view(&self) -> View {
        View {
            stores: self.stores.clone(),
            mempool: self.mempool.clone(),
            evidence: self.evidence.clone(),
            consensus: Arc::clone(&self.consensus),
            switch: self.network.switch().clone(),
        }
    }

    /// Has this called with what happens in consensus. Only the first one counts.
    pub fn listen(&self, listener: Listener) {
        self.consensus.listen(listener);
    }

    /// The connections.
    #[must_use]
    pub fn network(&self) -> &Network {
        &self.network
    }
}

/// What others may see of a [`Node`] while it runs.
#[derive(Clone)]
pub struct View {
    stores: Stores,
    mempool: Mempool,
    evidence: evidence::Pool,
    consensus: Arc<Consensus>,
    switch: p2p::Switch,
}

impl fmt::Debug for View {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "view of node {}", self.switch.node_id())
    }
}

impl View {
    /// The databases.
    #[must_use]
    pub fn stores(&self) -> &Stores {
        &self.stores
    }

    /// The transactions that wait for a block.
    #[must_use]
    pub fn mempool(&self) -> &Mempool {
        &self.mempool
    }

    /// The evidence that waits for a block.
    #[must_use]
    pub fn evidence(&self) -> &evidence::Pool {
        &self.evidence
    }

    /// The nodes that this one knows of, with [`Discovery`](crate::Discovery).
    #[must_use]
    pub fn address_book(&self) -> Option<Arc<AddrBook>> {
        self.switch.addr_book()
    }

    /// Whether it still gets blocks that the validators agreed on earlier.
    #[must_use]
    pub fn syncing(&self) -> bool {
        !self.consensus.started()
    }

    /// Where consensus is, once it began.
    #[must_use]
    pub fn round_state(&self) -> Option<Arc<RoundState>> {
        self.consensus.state()
    }

    /// What the node says about itself.
    #[must_use]
    pub fn info(&self) -> NodeInfo {
        self.switch.node_info()
    }

    /// Whether others can connect.
    #[must_use]
    pub fn listens(&self) -> bool {
        self.switch.net_address().is_some()
    }

    /// The connected nodes, and where they are in consensus.
    #[must_use]
    pub fn peers(&self) -> Vec<(Arc<Peer>, Option<Arc<PeerState>>)> {
        let peers = self.switch.peers().into_iter();
        peers
            .map(|peer| {
                let state = self.consensus.peer(&peer.id());
                (peer, state)
            })
            .collect()
    }
}

/// `onlyValidatorIsUs`
fn is_only_validator<A: Application>(node: &Executor<A, Mempool>, role: &Role) -> bool {
    let [validator] = &node.state().validators.validators[..] else {
        return false;
    };
    let key = role
        .signer
        .as_ref()
        .and_then(|signer| signer.pub_key().ok());
    key.is_some_and(|key| key.address() == validator.address)
}
