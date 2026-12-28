//! The Cosmos Hub as an [`Application`].

use std::sync::Arc;

use ctypes::proto::abci::{
    RequestFinalizeBlock, RequestPrepareProposal, RequestProcessProposal, ResponseCheckTx,
    ResponseFinalizeBlock,
};
use gaia_app::{App, Block, Checks};

use crate::{Application, CheckTx};

/// Gaia v29 with its default configuration.
#[derive(Debug)]
pub struct Gaia {
    app: App,
    chain_id: String,
}

impl Gaia {
    /// The application of the chain with this ID.
    #[must_use]
    pub fn new(app: App, chain_id: String) -> Self {
        Self { app, chain_id }
    }

    /// The state.
    #[must_use]
    pub fn app(&self) -> &App {
        &self.app
    }
}

impl Application for Gaia {
    fn last_block(&mut self) -> Result<(i64, Vec<u8>), String> {
        let hash = self.app.app_hash().map_err(|e| e.to_string())?;
        Ok((self.app.height(), hash.to_vec()))
    }

    fn prepare_proposal(
        &mut self,
        request: RequestPrepareProposal,
    ) -> Result<Vec<Vec<u8>>, String> {
        self.app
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
    ) -> Result<ResponseFinalizeBlock, String> {
        let height = request.height;
        let app_hash = self.app.app_hash().map_err(|e| e.to_string())?;
        let block = Block::from_request(request, &self.chain_id, app_hash)
            .ok_or("a block without a time")?;
        let executed = self.app.execute(&block);
        let executed = executed.map_err(|e| format!("block {height}: {e}"))?;
        Ok(executed.into())
    }

    /// Keeps all blocks, as Gaia does by default (`min-retain-blocks`).
    fn commit(&mut self) -> Result<i64, String> {
        self.app.commit().map_err(|e| e.to_string())?;
        Ok(0)
    }

    /// They refuse all until this node executed its first block: before that, Gaia
    /// does not know its height and chain ID, and finds most signatures wrong.
    fn checks(&mut self) -> Result<Arc<dyn CheckTx>, String> {
        Ok(Arc::new(self.app.checks().map_err(|e| e.to_string())?))
    }
}

impl CheckTx for Checks {
    fn check_tx(&self, tx: &[u8], again: bool) -> Result<ResponseCheckTx, String> {
        Self::check_tx(self, tx, again).map_err(|e| e.to_string())
    }
}
