//! The Cosmos Hub state machine (Gaia v29).
//!
//! Executes blocks, except those that need something that is not implemented
//! yet, and checks transactions for the mempool. Always
//! compare the app hash with the next header's before [`App::commit`].
//!
//! The cosmos-sdk modules come from celestia-rs, which ports Celestia's SDK
//! fork. They run with the rules of celestia-app v12, the first version on
//! upstream cosmos-sdk v0.53, which Gaia v29 uses as well.

mod accounts;
mod distribution;
mod evidence;
mod feemarket;
#[cfg(test)]
mod go_cases;
mod go_json;
mod gov;
mod handshake;
mod ibc;
mod ibc_v2;
mod interchain;
mod liquid;
mod mint;
mod multisend;
mod params;
mod proposal;
mod query;
mod ratelimit;
mod router;
mod sdk_messages;
mod slashing;
mod tokenfactory;
mod transfer;
mod tx;
#[cfg(test)]
mod tx_tests;
mod upgrade;
mod vesting;
mod wasm;

pub use query::{Queries, Query};

use std::cell::RefCell;
use std::path::Path;
use std::sync::{Arc, Once};

use celestia_core_proto::abci::{
    Event, EventAttribute, ExecTxResult, Misbehavior, ResponseCheckTx, ValidatorUpdate, VoteInfo,
};
use celestia_core_proto::tendermint::types::ConsensusParams;
use multistore::CommitId;
use sdk::error::sdk as errors;
use sdk::store::{Kind, MultiStore};
use sdk::{Context, ExecMode, Header, Result};

/// The celestia-app version whose rules the shared modules run with.
const SHARED_MODULE_RULES: u64 = 12;

/// `orderBeginBlockers`, without the modules that have no begin blocker.
const BEGIN_BLOCKERS: [(&str, BeginBlocker); 9] = [
    ("mint", mint::begin_block),
    ("distribution", x_distribution::begin_block),
    ("slashing", slashing::begin_block),
    ("evidence", evidence::begin_block),
    ("staking", x_staking::begin_block),
    ("ibc", ibc::clients::begin_block),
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
    /// Its transactions.
    pub txs: Vec<Vec<u8>>,
    /// Validators that signed two blocks or attacked light clients.
    pub misbehavior: Vec<Misbehavior>,
}

/// The result of executing a block.
#[derive(Debug, Clone)]
pub struct Executed {
    /// The app hash after the block.
    pub app_hash: [u8; 32],
    /// `FinalizeBlock` events, without those of transactions.
    pub events: Vec<Event>,
    /// The result of each transaction.
    pub tx_results: Vec<ExecTxResult>,
    /// Changes to the validator set.
    pub validator_updates: Vec<ValidatorUpdate>,
    /// The consensus parameters after the block.
    pub consensus_params: ConsensusParams,
}

/// The application, at some height.
#[derive(Debug)]
pub struct App {
    stores: MultiStore,
    contracts: wasm::Contracts,
    /// The header of the block that was executed but not committed.
    uncommitted: Option<Header>,
    /// The header of the last block that was committed since the start.
    committed: Option<Header>,
    /// What x/upgrade checked since the start.
    node: x_upgrade::NodeState,
}

impl App {
    /// Opens the state in `dir` (see [`gaia_state::restore`]) with its
    /// IAVL `stores` and the contracts' code.
    pub fn open(dir: &Path, stores: &[&str]) -> Result<Self> {
        configure_shared_crates()?;
        install_staking_hooks();
        let db = gaia_state::open_database(dir).map_err(|e| errors::io(format!("{e:#}")))?;
        let mut ms = MultiStore::open(db, gaia_state::store_options());
        for name in stores {
            ms.mount(name, Kind::Iavl)?;
        }
        ms.load_latest_version()?;
        Ok(Self {
            stores: ms,
            contracts: wasm::Contracts::new(dir.to_owned()),
            uncommitted: None,
            committed: None,
            node: x_upgrade::NodeState::default(),
        })
    }

    /// The last committed height.
    #[must_use]
    pub fn height(&self) -> i64 {
        self.stores.version()
    }

    /// The app hash at [`Self::height`].
    pub fn app_hash(&self) -> Result<[u8; 32]> {
        let commit = self.stores.root().last_commit_id();
        Ok(commit.map_err(|e| errors::io(e.to_string()))?.hash)
    }

    /// The state at [`Self::height`], to make a snapshot of it.
    pub fn snapshot_source(&self) -> Result<gaia_state::Source> {
        gaia_state::Source::new(self.stores.root()).map_err(|e| errors::io(format!("{e:#}")))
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

        UNSUPPORTED.take();
        sdk::version::set_app_version(SHARED_MODULE_RULES);
        let ctx = &mut Context::new(&mut self.stores, block.header.clone(), ExecMode::Finalize);
        ctx.consensus_params = consensus_params(ctx)?;
        ctx.vote_infos.clone_from(&block.last_commit);
        ctx.misbehavior.clone_from(&block.misbehavior);

        upgrade::pre_block(ctx, &mut self.node).map_err(|e| in_module("upgrade", e))?;
        for (module, begin_block) in BEGIN_BLOCKERS {
            begin_block(ctx).map_err(|e| in_module(module, e))?;
        }
        let mut events = with_mode(ctx.events.take(), "BeginBlock");

        let max_gas = ctx.consensus_params.block.as_ref().map_or(0, |b| b.max_gas);
        let mut block_gas = tx::BlockGas::new(max_gas);
        let mut tx_results = vec![];
        for tx in &block.txs {
            tx_results.push(tx::run(ctx, &self.contracts, tx, &mut block_gas));
            check_supported()?;
        }

        // `orderEndBlockers`, without the modules that have no end blocker.
        let router = router::Router::new(&self.contracts, None, block_gas.consumed);
        x_gov::end_block(ctx, &router).map_err(|e| in_module("gov", e))?;
        let validator_updates = x_staking::end_block(ctx).map_err(|e| in_module("staking", e))?;
        x_feegrant::end_block(ctx).map_err(|e| in_module("feegrant", e))?;
        feemarket::end_block(ctx).map_err(|e| in_module("feemarket", e))?;
        events.extend(with_mode(ctx.events.take(), "EndBlock"));
        check_supported()?;
        let consensus_params = consensus_params(ctx)?;

        self.stores.flush()?;
        self.uncommitted = Some(block.header.clone());
        Ok(Executed {
            app_hash: self.stores.working_hash()?,
            events,
            tx_results,
            validator_updates,
            consensus_params,
        })
    }

    /// `Commit`: saves the executed block's state.
    pub fn commit(&mut self) -> Result<CommitId> {
        let header = self
            .uncommitted
            .take()
            .ok_or_else(|| errors::logic("no block to commit"))?;
        let root = self.stores.root_mut();
        root.set_commit_timestamp(prost_types::Timestamp {
            seconds: header.time.seconds,
            nanos: header.time.nanos,
        });
        let id = self.stores.commit()?;
        self.stores.reset_check();
        self.committed = Some(header);
        Ok(id)
    }

    /// `CheckTx`: whether a transaction may be in the mempool, after those that
    /// were checked since the last [`Self::commit`]. `again` is for one that was
    /// in the mempool when a block was committed.
    ///
    /// Before the first commit after a start, all are refused. Go checks them
    /// with an empty header then, for which most signatures are wrong.
    ///
    /// Between [`Self::execute`] and [`Self::commit`], this sees what the block
    /// changed, except for what earlier checks changed as well. In Go, it does
    /// not. `CometBFT` checks the mempool again after the commit.
    pub fn check_tx(&mut self, tx: &[u8], again: bool) -> Result<ResponseCheckTx> {
        let Some(header) = self.committed.clone() else {
            return Ok(refused("no block was committed since the start"));
        };
        UNSUPPORTED.take();
        sdk::version::set_app_version(SHARED_MODULE_RULES);
        let mode = if again {
            ExecMode::ReCheck
        } else {
            ExecMode::Check
        };
        let ctx = &mut Context::new(&mut self.stores, header, mode);
        // What a check that panicked left open.
        while ctx.multistore().depth() > 1 {
            ctx.multistore().discard_branch();
        }
        ctx.consensus_params = consensus_params(ctx)?;
        let branch = ctx.branch();
        let response = tx::check(ctx, &self.contracts, tx);
        if let Some(what) = UNSUPPORTED.take() {
            ctx.discard(branch);
            return Ok(refused(&format!("not implemented: {what}")));
        }
        ctx.write(branch);
        Ok(response)
    }
}

impl App {
    /// `PrepareProposal`: which of `txs` a block has room for, if `CometBFT`
    /// allows `max_tx_bytes`. The consensus parameters limit their gas.
    pub fn prepare_proposal(
        &mut self,
        max_tx_bytes: i64,
        txs: Vec<Vec<u8>>,
    ) -> Result<Vec<Vec<u8>>> {
        let ctx = &mut Context::new(
            &mut self.stores,
            Header::default(),
            ExecMode::PrepareProposal,
        );
        let max_gas = consensus_params(ctx)?
            .block
            .map_or(0, |block| block.max_gas);
        // Go converts them like this. No limit (-1) becomes the largest one.
        let [max_bytes, max_gas] = [max_tx_bytes, max_gas].map(i64::cast_unsigned);
        Ok(proposal::select(txs, max_bytes, max_gas))
    }
}

/// The codespace of what is refused only because this is not Gaia.
pub const CODESPACE: &str = "gaia-rs";

fn refused(log: &str) -> ResponseCheckTx {
    ResponseCheckTx {
        code: 1,
        codespace: CODESPACE.into(),
        log: log.into(),
        ..ResponseCheckTx::default()
    }
}

fn consensus_params(ctx: &mut Context<'_>) -> Result<ConsensusParams> {
    x_consensus::get_params(ctx)?.ok_or_else(|| errors::logic("no consensus params in the state"))
}

thread_local! {
    /// What the block being executed needs but is not implemented. Modules
    /// turn errors into failed transactions, proposals and acknowledgements,
    /// so returning an error would not stop the block.
    static UNSUPPORTED: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// An error that stops the block, whatever the caller does with it.
fn unsupported(what: &str) -> sdk::SdkError {
    UNSUPPORTED.with_borrow_mut(|first| {
        first.get_or_insert_with(|| what.to_owned());
    });
    errors::logic(format!("not implemented: {what}"))
}

fn check_supported() -> Result<()> {
    UNSUPPORTED
        .take()
        .map_or(Ok(()), |what| Err(unsupported(&what)))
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

/// The messages that Celestia does not have.
static MESSAGES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/messages.bin"));

/// Celestia's messages in which Gaia has other fields.
const REPLACED: &[&str] = &[
    "cosmos.tx.v1beta1.TxBody",
    "cosmos.vesting.v1beta1.MsgCreateVestingAccount",
    "ibc.applications.transfer.v1.MsgTransfer",
    "ibc.core.channel.v1.Channel",
    "ibc.core.channel.v1.MsgChannelCloseConfirm",
    "ibc.core.channel.v1.MsgTimeoutOnClose",
    "ibc.core.client.v1.MsgCreateClientResponse",
    "tendermint.crypto.PublicKey",
];

/// Gaia's own, from `testdata/descriptors_test.go`.
static DESCRIPTORS: x_ante::signing::Descriptors = x_ante::signing::Descriptors {
    files: include_bytes!("../proto/gaia.binpb"),
    placeholders: &[
        ("cosmwasm.wasm.v1.CodeGrant", "instantiate_permission"),
        (
            "cosmwasm.wasm.v1.StoreCodeProposal",
            "instantiate_permission",
        ),
        (
            "cosmwasm.wasm.v1.AccessConfigUpdate",
            "instantiate_permission",
        ),
        (
            "cosmwasm.wasm.v1.StoreAndInstantiateContractProposal",
            "instantiate_permission",
        ),
        ("cosmwasm.wasm.v1.MsgStoreCode", "instantiate_permission"),
        (
            "cosmwasm.wasm.v1.MsgUpdateInstantiateConfig",
            "new_instantiate_permission",
        ),
        ("cosmwasm.wasm.v1.MsgUpdateParams", "params"),
        (
            "cosmwasm.wasm.v1.MsgStoreAndInstantiateContract",
            "instantiate_permission",
        ),
        (
            "cosmwasm.wasm.v1.MsgStoreAndMigrateContract",
            "instantiate_permission",
        ),
    ],
    generated: &[
        "/cosmos.mint.v1beta1.MsgUpdateParams",
        "/cosmos.mint.v1beta1.MsgUpdateParamsResponse",
    ],
    textual: true,
};

/// `MaxMetadataLen` of x/gov, which Gaia sets in `NewAppKeeper`.
const MAX_METADATA_LEN: usize = 10_200;

/// The shared crates use Celestia's messages and address prefixes unless told
/// otherwise.
fn configure_shared_crates() -> Result<()> {
    celestia_proto::extension::register_with(MESSAGES, REPLACED).map_err(errors::logic)?;
    celestia_proto::extension::replace_registry(interchain::registry()).map_err(errors::logic)?;
    sdk::address::set_prefixes(sdk::address::Prefixes {
        acc: "cosmos",
        valoper: "cosmosvaloper",
        valcons: "cosmosvalcons",
    })
    .map_err(|_| errors::logic("other address prefixes are in use"))?;
    x_auth::set_module_accounts(accounts::MODULE_ACCOUNTS)
        .map_err(|_| errors::logic("other module accounts are in use"))?;
    x_gov::keeper::set_max_metadata_len(MAX_METADATA_LEN)
        .map_err(|_| errors::logic("another limit for metadata is in use"))?;
    x_gov::keeper::set_keeps_error_texts(true)
        .map_err(|_| errors::logic("errors of proposals are shortened"))?;
    x_ibc::commitment::set_checks_as_v10(true)
        .map_err(|_| errors::logic("proofs are checked as in ibc-go v8"))?;
    x_staking::msgs::set_unlimited_commission(true)
        .map_err(|_| errors::logic("commissions are limited"))?;
    x_ante::signing::set_descriptors(&DESCRIPTORS).map_err(errors::logic)?;
    x_ante::set_sdk_v053(true)
        .map_err(|_| errors::logic("signatures are those of another cosmos-sdk"))?;
    grpc_query::set_sdk_v053(true)
        .map_err(|_| errors::logic("queries are those of another cosmos-sdk"))
}

/// `StakingKeeper.SetHooks` in Gaia's order.
fn install_staking_hooks() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        x_staking::set_hooks(Arc::new(x_staking::MultiStakingHooks(vec![
            Box::new(distribution::Hooks),
            Box::new(x_slashing::Hooks),
            Box::new(liquid::Hooks),
        ])));
    });
}
