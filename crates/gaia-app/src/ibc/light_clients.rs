//! `ClientKeeper`'s methods that have to know a client's type.

use celestia_proto::ibc::core::client::v1::Height;
use celestia_proto::ibc::core::commitment::v1::MerklePath;
use sdk::{Context, Result};
use x_ibc::client::Status;
use x_ibc::lightclients::tendermint as tm;

use super::{active_client, client_state, client_status, client_type, route, verifying};
use crate::wasm::Contracts;
use crate::wasm::light_client::{self, WasmClient};

/// A light client of Tendermint, or one in a contract.
#[derive(Clone, Copy)]
pub(crate) struct LightClient<'a> {
    pub(crate) contracts: &'a Contracts,
    pub(crate) id: &'a str,
}

impl<'a> LightClient<'a> {
    fn in_wasm(self) -> Option<WasmClient<'a>> {
        let Self { contracts, id } = self;
        let is_wasm = client_type(id) == Some(light_client::CLIENT_TYPE);
        is_wasm.then_some(WasmClient { contracts, id })
    }

    /// `GetClientStatus`.
    pub(crate) fn status(self, ctx: &mut Context<'_>) -> Result<Status> {
        client_status(ctx, Some(self.contracts), self.id)
    }

    /// `GetClientLatestHeight`.
    pub(crate) fn latest_height(self, ctx: &mut Context<'_>) -> Result<Height> {
        if let Some(client) = self.in_wasm() {
            return client.latest_height(ctx);
        }
        route(ctx, self.id)?;
        let state = client_state(ctx, self.id)?;
        Ok(state.latest_height.unwrap_or_default())
    }

    /// `GetClientTimestampAtHeight`, in nanoseconds.
    pub(crate) fn timestamp_at_height(self, ctx: &mut Context<'_>, height: &Height) -> Result<u64> {
        if let Some(client) = self.in_wasm() {
            return client.timestamp_at_height(ctx, height);
        }
        route(ctx, self.id)?;
        client_state(ctx, self.id)?;
        tm::get_timestamp_at_height(ctx, self.id, height)
    }

    /// `VerifyMembership`: that the other chain has `value` at `path`, or
    /// without one, that it has nothing there (`VerifyNonMembership`).
    pub(crate) fn verify(
        self,
        ctx: &mut Context<'_>,
        height: &Height,
        proof: &[u8],
        path: Vec<Vec<u8>>,
        value: Option<&[u8]>,
    ) -> Result<()> {
        if let Some(client) = self.in_wasm() {
            return client.verify(ctx, height, proof, path, value);
        }
        active_client(ctx, verifying(value), self.id)?;
        let state = client_state(ctx, self.id)?;
        let path = MerklePath {
            key_path: path.into_iter().map(gostr::from_go_vec).collect(),
        };
        tm::verify_membership(ctx, self.id, &state, height, 0, 0, proof, &path, value)
    }
}
