//! The Cosmos Hub as an [`Application`].

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ctypes::proto::abci::{
    RequestFinalizeBlock, RequestPrepareProposal, RequestProcessProposal, RequestQuery,
    ResponseCheckTx, ResponseFinalizeBlock, ResponseInfo, ResponseQuery,
};
use gaia_app::{App, Block, Checks};

use cosmos_sdk_comet_execution::{Application, BlockContext, CheckTx, Queries};

/// Gaia's checks implement the shared SDK trait through a local adapter.
struct GaiaChecks(Checks);

/// Gaia v29 with its default configuration.
#[derive(Debug)]
pub struct Gaia(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    /// Queries only hold it while they look for what they need, but wait while a block
    /// is executed.
    app: Mutex<App>,
    chain_id: String,
    queries: gaia_app::Queries,
}

impl Shared {
    fn app(&self) -> MutexGuard<'_, App> {
        // A node stops if the execution of a block panics.
        self.app.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Gaia {
    /// The application of the chain with this ID. `dir` is where the state is.
    #[must_use]
    pub fn new(app: App, dir: &Path, chain_id: String) -> Self {
        Self(Arc::new(Shared {
            app: Mutex::new(app),
            chain_id,
            queries: gaia_app::Queries::new(dir),
        }))
    }
}

impl Application for Gaia {
    fn last_block(&mut self) -> Result<(i64, Vec<u8>), String> {
        let app = self.0.app();
        let hash = app.app_hash().map_err(|e| e.to_string())?;
        Ok((app.height(), hash.to_vec()))
    }

    fn prepare_proposal(
        &mut self,
        request: RequestPrepareProposal,
    ) -> Result<Vec<Vec<u8>>, String> {
        self.0
            .app()
            .prepare_proposal(request.max_tx_bytes, request.txs)
            .map_err(|e| e.to_string())
    }

    /// Gaia accepts all, because it leaves the mempool to CometBFT
    /// (`max-txs = -1`).
    fn process_proposal(&mut self, _: RequestProcessProposal) -> Result<bool, String> {
        Ok(true)
    }

    fn finalize_block(
        &mut self,
        request: RequestFinalizeBlock,
        _: BlockContext<'_>,
    ) -> Result<ResponseFinalizeBlock, String> {
        let height = request.height;
        let mut app = self.0.app();
        let app_hash = app.app_hash().map_err(|e| e.to_string())?;
        let block = Block::from_request(request, &self.0.chain_id, app_hash)
            .ok_or("a block without a time")?;
        let executed = app.execute(&block);
        let executed = executed.map_err(|e| format!("block {height}: {e}"))?;
        Ok(executed.into())
    }

    /// Keeps all blocks, as Gaia does by default (`min-retain-blocks`).
    fn commit(&mut self) -> Result<i64, String> {
        self.0.app().commit().map_err(|e| e.to_string())?;
        Ok(0)
    }

    /// They refuse all until this node executed its first block: before that, Gaia
    /// does not know its height and chain ID, and finds most signatures wrong.
    fn checks(&mut self) -> Result<Arc<dyn CheckTx>, String> {
        Ok(Arc::new(GaiaChecks(
            self.0.app().checks().map_err(|e| e.to_string())?,
        )))
    }

    fn queries(&mut self) -> Arc<dyn Queries> {
        Arc::clone(&self.0) as _
    }
}

impl Queries for Shared {
    fn info(&self) -> Result<ResponseInfo, String> {
        let app = self.app();
        Ok(ResponseInfo {
            data: "GaiaApp".into(),
            version: concat!("gaia-rs ", env!("CARGO_PKG_VERSION")).into(),
            last_block_height: app.height(),
            last_block_app_hash: app.app_hash().map_err(|e| e.to_string())?.to_vec(),
            ..ResponseInfo::default()
        })
    }

    fn query(&self, request: RequestQuery) -> Result<ResponseQuery, String> {
        let query = self.app().prepare_query(&self.chain_id, request);
        Ok(query.answer(&self.queries))
    }
}

impl CheckTx for GaiaChecks {
    fn check_tx(&self, tx: &[u8], again: bool) -> Result<ResponseCheckTx, String> {
        self.0.check_tx(tx, again).map_err(|e| e.to_string())
    }
}
