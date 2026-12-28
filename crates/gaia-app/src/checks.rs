//! What the mempool and wallets ask about transactions that are in no block
//! yet: `CheckTx` and simulations.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use celestia_core_proto::abci::{ExecTxResult, ResponseCheckTx};
use multistore::VersionPin;
use sdk::store::MultiStore;
use sdk::{Context, ExecMode, Header, Result};

use crate::wasm::Contracts;
use crate::{App, CODESPACE, SHARED_MODULE_RULES, UNSUPPORTED, consensus_params, tx};

/// `checkState`: the last committed state, with the changes of the transactions
/// that were checked since.
#[derive(Debug)]
pub(crate) struct State {
    stores: MultiStore,
    header: Header,
    /// Keeps the height from being pruned.
    _pin: VersionPin,
}

/// Checks and simulates transactions apart from the [`App`], so that no block
/// has to wait. It is for the height at which [`App::checks`] was called.
#[derive(Debug, Clone)]
pub struct Checks {
    /// Not before the first commit after a start. Go uses an empty header then,
    /// for which most signatures are wrong.
    state: Option<Arc<Mutex<State>>>,
    contracts: Arc<Mutex<Contracts>>,
}

const NOT_READY: &str = "no block was committed since the start";

impl App {
    /// The mempool's state after the last [`App::commit`].
    pub fn checks(&self) -> Result<Checks> {
        let state = match (self.check_state.get(), &self.committed) {
            (Some(state), _) => Some(state),
            (None, None) => None,
            (None, Some(header)) => {
                let state = State {
                    stores: self.stores.view_at(self.height())?,
                    header: header.clone(),
                    _pin: self.stores.root().pin_version(self.height()),
                };
                Some((self.check_state).get_or_init(|| Arc::new(Mutex::new(state))))
            }
        };
        Ok(Checks {
            state: state.cloned(),
            contracts: Arc::clone(&self.check_contracts),
        })
    }
}

impl Checks {
    /// `CheckTx`: whether a transaction may be in the mempool, after those that
    /// were checked since the last commit. `again` is for one that was in the
    /// mempool when a block was committed.
    pub fn check_tx(&self, tx: &[u8], again: bool) -> Result<ResponseCheckTx> {
        let mode = if again {
            ExecMode::ReCheck
        } else {
            ExecMode::Check
        };
        let answer = self.run(mode, |ctx, contracts| tx::check(ctx, contracts, tx))?;
        Ok(answer.unwrap_or_else(|log| ResponseCheckTx {
            code: 1,
            codespace: CODESPACE.into(),
            log,
            ..ResponseCheckTx::default()
        }))
    }

    /// `Simulate`: what a transaction would do after those that were checked.
    /// The signatures may be missing or wrong. The outer error is that of a
    /// broken state, the inner one says why gaia-rs has no answer.
    pub(crate) fn simulate(&self, tx: &[u8]) -> Result<core::result::Result<ExecTxResult, String>> {
        self.run(ExecMode::Check, |ctx, contracts| {
            tx::simulate(ctx, contracts, tx)
        })
    }

    fn run<T>(
        &self,
        mode: ExecMode,
        f: impl FnOnce(&mut Context<'_>, &Contracts) -> T,
    ) -> Result<core::result::Result<T, String>> {
        let Some(state) = &self.state else {
            return Ok(Err(NOT_READY.into()));
        };
        let State { stores, header, .. } = &mut *lock(state);
        let contracts = &*lock(&self.contracts);
        UNSUPPORTED.take();
        sdk::version::set_app_version(SHARED_MODULE_RULES);
        let ctx = &mut Context::new(stores, header.clone(), mode);
        // What a check that panicked left open.
        while ctx.multistore().depth() > 1 {
            ctx.multistore().discard_branch();
        }
        ctx.consensus_params = consensus_params(ctx)?;
        let branch = ctx.branch();
        let answer = f(ctx, contracts);
        if let Some(what) = UNSUPPORTED.take() {
            ctx.discard(branch);
            return Ok(Err(format!("not implemented: {what}")));
        }
        ctx.write(branch);
        Ok(Ok(answer))
    }
}

/// Nothing that a panic left half done is used.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
