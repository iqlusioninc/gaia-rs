//! The Cosmos Hub state machine (Gaia v29).
//!
//! Executes blocks without transactions. Transactions, evidence and scheduled
//! upgrades are errors. A governance proposal that passes is recorded as
//! failed, because its messages cannot be executed yet: always compare the app
//! hash with the next header's before [`App::commit`].
//!
//! The cosmos-sdk modules come from celestia-rs, which ports Celestia's SDK
//! fork. They run with the rules of celestia-app v12, the first version on
//! upstream cosmos-sdk v0.53, which Gaia v29 uses as well.

mod feemarket;
mod liquid;
mod mint;
mod ratelimit;

use std::path::Path;
use std::sync::{Arc, Once};

use celestia_core_proto::abci::{Event, EventAttribute, ValidatorUpdate, VoteInfo};
use celestia_proto::Any;
use multistore::CommitId;
use protobuf_wkt::Timestamp;
use sdk::error::sdk as errors;
use sdk::router::MsgRouter;
use sdk::store::{Kind, MultiStore};
use sdk::{Context, ExecMode, Header, Result};

/// The celestia-app version whose rules the shared modules run with.
const SHARED_MODULE_RULES: u64 = 12;

/// `orderBeginBlockers`, without the modules that have no begin blocker.
const BEGIN_BLOCKERS: [(&str, BeginBlocker); 7] = [
    ("mint", mint::begin_block),
    ("distribution", x_distribution::begin_block),
    ("slashing", x_slashing::begin_block),
    ("staking", x_staking::begin_block),
    ("ratelimit", ratelimit::begin_block),
    ("authz", x_authz::begin_block),
    ("liquid", liquid::begin_block),
];

type BeginBlocker = fn(&mut Context<'_>) -> Result<()>;

/// A block to execute.
#[derive(Debug, Clone, Default)]
pub struct Block {
    /// Its header.
    pub header: Header,
    /// Who signed the previous block, in validator set order.
    pub last_commit: Vec<VoteInfo>,
    /// Number of transactions.
    pub txs: usize,
    /// Number of pieces of evidence.
    pub evidence: usize,
}

/// The result of executing a block.
#[derive(Debug, Clone)]
pub struct Executed {
    /// The app hash after the block.
    pub app_hash: [u8; 32],
    /// `FinalizeBlock` events.
    pub events: Vec<Event>,
    /// Changes to the validator set.
    pub validator_updates: Vec<ValidatorUpdate>,
}

/// The application, at some height.
#[derive(Debug)]
pub struct App {
    stores: MultiStore,
    /// Time of the block that was executed but not committed.
    uncommitted: Option<Timestamp>,
}

impl App {
    /// Opens the state in `dir` (see [`gaia_state::restore`]) with its
    /// IAVL `stores`.
    pub fn open(dir: &Path, stores: &[&str]) -> Result<Self> {
        install_staking_hooks();
        let db = gaia_state::open_database(dir).map_err(|e| errors::io(format!("{e:#}")))?;
        let mut ms = MultiStore::open(db, gaia_state::store_options());
        for name in stores {
            ms.mount(name, Kind::Iavl)?;
        }
        ms.load_latest_version()?;
        Ok(Self {
            stores: ms,
            uncommitted: None,
        })
    }

    /// The last committed height.
    #[must_use]
    pub fn height(&self) -> i64 {
        self.stores.version()
    }

    /// The root hash of each store, including an executed block's changes.
    pub fn store_roots(&self) -> Result<Vec<(String, [u8; 32])>> {
        let root = self.stores.root();
        root.store_names()
            .into_iter()
            .map(|name| {
                let store = root
                    .get_store(name)
                    .map_err(|e| errors::io(e.to_string()))?;
                Ok((name.to_owned(), store.root_hash()))
            })
            .collect()
    }

    /// `FinalizeBlock`. Execute the next block only after [`Self::commit`];
    /// after an error, reopen the state.
    pub fn execute(&mut self, block: &Block) -> Result<Executed> {
        if self.uncommitted.is_some() {
            return Err(errors::logic("the last block was not committed"));
        }
        if block.header.height != self.height() + 1 {
            return Err(errors::logic(format!(
                "block {} does not follow the state at {}",
                block.header.height,
                self.height()
            )));
        }
        if block.txs > 0 {
            return Err(unsupported("transactions"));
        }
        if block.evidence > 0 {
            return Err(unsupported("evidence"));
        }

        sdk::version::set_app_version(SHARED_MODULE_RULES);
        let ctx = &mut Context::new(&mut self.stores, block.header.clone(), ExecMode::Finalize);
        ctx.consensus_params = x_consensus::get_params(ctx)?
            .ok_or_else(|| errors::logic("no consensus params in the state"))?;
        ctx.vote_infos.clone_from(&block.last_commit);

        // x/upgrade's pre-blocker and x/ibc's begin blocker only act on a
        // scheduled upgrade.
        if x_upgrade::get_upgrade_plan(ctx)?.is_some() {
            return Err(unsupported("a scheduled upgrade"));
        }
        for (module, begin_block) in BEGIN_BLOCKERS {
            begin_block(ctx).map_err(|e| in_module(module, e))?;
        }
        let mut events = with_mode(ctx.events.take(), "BeginBlock");

        // `orderEndBlockers`, without the modules that have no end blocker.
        x_gov::end_block(ctx, &NoMessages).map_err(|e| in_module("gov", e))?;
        let validator_updates = x_staking::end_block(ctx).map_err(|e| in_module("staking", e))?;
        x_feegrant::end_block(ctx).map_err(|e| in_module("feegrant", e))?;
        feemarket::end_block(ctx).map_err(|e| in_module("feemarket", e))?;
        events.extend(with_mode(ctx.events.take(), "EndBlock"));

        self.stores.flush()?;
        self.uncommitted = Some(block.header.time);
        Ok(Executed {
            app_hash: self.stores.working_hash()?,
            events,
            validator_updates,
        })
    }

    /// `Commit`: saves the executed block's state.
    pub fn commit(&mut self) -> Result<CommitId> {
        let time = self
            .uncommitted
            .take()
            .ok_or_else(|| errors::logic("no block to commit"))?;
        let root = self.stores.root_mut();
        root.set_commit_timestamp(prost_types::Timestamp {
            seconds: time.seconds,
            nanos: time.nanos,
        });
        Ok(self.stores.commit()?)
    }
}

fn unsupported(what: &str) -> sdk::SdkError {
    errors::logic(format!("not implemented: {what}"))
}

fn in_module(module: &str, mut error: sdk::SdkError) -> sdk::SdkError {
    error.log = format!("x/{module}: {}", error.log);
    error
}

/// Marks events with the phase that emitted them, as baseapp does. All
/// attributes are indexed, as with Go's default `index-events`.
fn with_mode(mut events: Vec<Event>, mode: &str) -> Vec<Event> {
    for event in &mut events {
        event.attributes.push(EventAttribute {
            key: "mode".into(),
            value: mode.into(),
            index: true,
        });
    }
    events
}

/// `StakingKeeper.SetHooks` in Gaia's order.
fn install_staking_hooks() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        x_staking::set_hooks(Arc::new(x_staking::MultiStakingHooks(vec![
            Box::new(x_distribution::Hooks),
            Box::new(x_slashing::Hooks),
            Box::new(liquid::Hooks),
        ])));
    });
}

/// The message router for passed governance proposals. No message can be
/// executed yet: such a proposal fails, and the app hash then differs.
struct NoMessages;

impl MsgRouter for NoMessages {
    fn has_handler(&self, _: &str) -> bool {
        false
    }

    fn validate_basic(&self, _: &Any) -> Result<()> {
        Ok(())
    }

    fn handle(&self, _: &mut Context<'_>, msg: &Any) -> Result<Any> {
        Err(unsupported(&msg.type_url))
    }
}
