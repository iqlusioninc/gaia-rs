//! `ClientKeeper`'s methods that have to know a client's type.

use celestia_proto::ibc::core::client::v1::Height;
use celestia_proto::ibc::core::commitment::v1::MerklePath;
use sdk::error::go_panic;
use sdk::{Context, Result, SdkError};
use x_ibc::client::{self, LOCALHOST_CLIENT_ID};
use x_ibc::errors::client as client_errors;
use x_ibc::lightclients::tendermint as tm;

use super::Status;
use super::{active_client, client_state, client_status, client_type, route, route_to, verifying};
use crate::wasm::Contracts;
use crate::wasm::light_client::{self, WasmClient};

/// The proof for the chain itself: `SentinelProof`.
const LOCALHOST_PROOF: &[u8] = &[1];

/// A light client of Tendermint, one in a contract, or the one for the chain
/// itself.
#[derive(Clone, Copy)]
pub(crate) struct LightClient<'a> {
    pub(crate) contracts: &'a Contracts,
    pub(crate) id: &'a str,
}

impl<'a> LightClient<'a> {
    pub(super) fn in_wasm(self) -> Option<WasmClient<'a>> {
        let Self { contracts, id } = self;
        let is_wasm = client_type(id) == Some(light_client::CLIENT_TYPE);
        is_wasm.then_some(WasmClient { contracts, id })
    }

    /// Go does not look at the rest of the identifier either.
    pub(super) fn is_localhost(self) -> bool {
        client_type(self.id) == Some(LOCALHOST_CLIENT_ID)
    }

    /// `GetClientStatus`.
    pub(crate) fn status(self, ctx: &mut Context<'_>) -> Result<Status> {
        client_status(ctx, self.contracts, self.id)
    }

    /// `GetClientLatestHeight`.
    pub(crate) fn latest_height(self, ctx: &mut Context<'_>) -> Result<Height> {
        if let Some(client) = self.in_wasm() {
            return client.latest_height(ctx);
        }
        if self.is_localhost() {
            route_to(ctx, self.id, LOCALHOST_CLIENT_ID)?;
            return client::get_self_height(ctx);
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
        if self.is_localhost() {
            route_to(ctx, self.id, LOCALHOST_CLIENT_ID)?;
            return u64::try_from(tm::block_time(ctx)).map_err(|e| go_panic(e.to_string()));
        }
        route(ctx, self.id)?;
        client_state(ctx, self.id)?;
        tm::get_timestamp_at_height(ctx, self.id, height)
    }

    /// `VerifyMembership`: that the other chain has `value` at `path`, or
    /// without one, that it has nothing there (`VerifyNonMembership`). `delays`
    /// are the time and the number of blocks since the client got the height.
    pub(crate) fn verify(
        self,
        ctx: &mut Context<'_>,
        delays: (u64, u64),
        (proof, height): (&[u8], &Height),
        path: Vec<Vec<u8>>,
        value: Option<&[u8]>,
    ) -> Result<()> {
        if let Some(client) = self.in_wasm() {
            client.check(ctx, verifying(value))?;
        } else if self.is_localhost() {
            route_to(ctx, self.id, LOCALHOST_CLIENT_ID)?;
        } else {
            active_client(ctx, verifying(value), self.id)?;
        }
        self.prove(ctx, delays, (proof, height), path, value)
    }

    /// The same without checking the client's status, by the light client's
    /// module.
    pub(crate) fn prove(
        self,
        ctx: &mut Context<'_>,
        delays: (u64, u64),
        (proof, height): (&[u8], &Height),
        path: Vec<Vec<u8>>,
        value: Option<&[u8]>,
    ) -> Result<()> {
        if let Some(client) = self.in_wasm() {
            return client.prove(ctx, delays, (proof, height), path, value);
        }
        if self.is_localhost() {
            return verify_own(ctx, proof, &path, value);
        }
        let state = client_state(ctx, self.id)?;
        let path = MerklePath {
            key_path: path.into_iter().map(gostr::from_go_vec).collect(),
        };
        let (delay, blocks) = delays;
        tm::verify_membership_for(
            super::HOST,
            ctx,
            self.id,
            &state,
            tm::ProofRequest {
                height,
                delay_time: delay,
                delay_block: blocks,
                proof,
                path: &path,
                value,
            },
        )
    }
}

/// The localhost client's `VerifyMembership` and `VerifyNonMembership`, which
/// look into the store itself.
fn verify_own(
    ctx: &mut Context<'_>,
    proof: &[u8],
    path: &[Vec<u8>],
    value: Option<&[u8]>,
) -> Result<()> {
    let text = |bytes: &[u8]| gostr::from_go_bytes(bytes).into_owned();
    if proof != LOCALHOST_PROOF {
        let (expected, got) = (text(LOCALHOST_PROOF), text(proof));
        let log = format!("expected {expected}, got {got}");
        return Err(x_ibc::errors::commitment::invalid_proof(log));
    }
    let names: Vec<String> = path.iter().map(|key| text(key)).collect();
    let names = format!("[{}]", names.join(" "));
    let [_, key] = path else {
        let log = format!("path must be of length 2: {names}");
        return Err(SdkError::new("host", 3, format!("{log}: invalid path")));
    };
    let failed = |code, log: &str, kind: &str| {
        let log = format!("{log} {{{names}}}: {kind}");
        Err(SdkError::new(client_errors::CODESPACE, code, log))
    };
    let Some(value) = value else {
        // Whether there is something costs less gas than reading it.
        if ctx.has(super::STORE, key)? {
            let kind = "non-membership verification failed";
            return failed(31, "value found for path", kind);
        }
        return Ok(());
    };
    let log = match ctx.get(super::STORE, key)? {
        None => "value not found for path",
        Some(stored) if stored == value => return Ok(()),
        Some(_) => "value provided does not equal value stored at path:",
    };
    failed(30, log, "membership verification failed")
}

#[cfg(test)]
mod tests {
    #[test]
    fn connects_as_gaia_does() {
        let fixtures = include_str!("../../testdata/connections.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }
}
