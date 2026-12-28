//! A node that gets the blocks that it lacks, and then takes part in consensus or
//! follows it.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use consensus::Wal;
use consensus::ticker::system_now;
use gaia_consensus::{Halt, Parts, Runner};
use gaia_execution::{Application, Executor, Transactions};
use privval::PrivValidator;

use crate::{BlockSync, Consensus, Network, StartError, Status};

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

enum Stage<A, T> {
    /// It gets blocks that the validators agreed on earlier.
    Sync(Box<Executor<A, T>>, Role),
    Consensus(Box<Runner<Executor<A, T>>>),
    Halted(Halt),
}

/// A node with its connections.
pub struct Node<A, T = ()> {
    stage: Stage<A, T>,
    sync: Arc<BlockSync>,
    pub(crate) consensus: Arc<Consensus>,
    network: Network,
}

impl<A, T> fmt::Debug for Node<A, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.stage {
            Stage::Sync(..) => write!(f, "{:?}", self.sync),
            Stage::Consensus(runner) => write!(f, "{runner:?}"),
            Stage::Halted(halt) => write!(f, "halted: {halt}"),
        }
    }
}

impl<A: Application, T: Transactions> Node<A, T> {
    /// Connects to the other nodes. Then call [`Self::step`] again and again.
    pub fn start(
        executor: Executor<A, T>,
        role: Role,
        config: crate::Config,
    ) -> Result<Self, StartError> {
        let sync = BlockSync::new(&executor);
        let initial = executor.state().initial_height;
        let consensus = Consensus::new(executor.stores().clone(), initial);
        let network = Network::start(config, vec![sync.clone(), consensus.clone()])?;
        Ok(Self {
            stage: Stage::Sync(Box::new(executor), role),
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
    pub fn executor(&mut self) -> Option<&mut Executor<A, T>> {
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

    /// The connections.
    #[must_use]
    pub fn network(&self) -> &Network {
        &self.network
    }
}

/// `onlyValidatorIsUs`
fn is_only_validator<A: Application, T: Transactions>(node: &Executor<A, T>, role: &Role) -> bool {
    let [validator] = &node.state().validators.validators[..] else {
        return false;
    };
    let key = role
        .signer
        .as_ref()
        .and_then(|signer| signer.pub_key().ok());
    key.is_some_and(|key| key.address() == validator.address)
}
