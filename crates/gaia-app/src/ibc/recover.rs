//! Recovery of light clients: governance lets an expired or frozen one go on
//! from the state of another. A failed proposal keeps the error's text.

pub(crate) use celestia_proto::ibc::core::client::v1::MsgRecoverClient;
use celestia_proto::ibc::core::client::v1::MsgRecoverClientResponse;
use sdk::event::event;
use sdk::{Context, Result, SdkError};
use x_ibc::client::{ClientState, LOCALHOST_CLIENT_ID};
use x_ibc::errors::client as client_errors;
use x_ibc::height;
use x_ibc::lightclients::tendermint as tm;

use super::{HOST, Status};
use super::{TENDERMINT, client_state, client_type, route, route_to, status};
use crate::params::check_signer;
use crate::wasm::Contracts;
use crate::wasm::light_client::{CLIENT_TYPE, WasmClient};

pub(crate) fn recover_client(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    msg: &MsgRecoverClient,
) -> Result<MsgRecoverClientResponse> {
    check_signer(&msg.signer)?;
    recover(
        ctx,
        contracts,
        &msg.subject_client_id,
        &msg.substitute_client_id,
    )
    .map_err(|e| e.wrap("client recovery failed"))?;
    Ok(MsgRecoverClientResponse {})
}

fn recover(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    subject: &str,
    substitute: &str,
) -> Result<()> {
    let kind = client_type(subject).unwrap_or_default();
    let is_known = [TENDERMINT, CLIENT_TYPE, LOCALHOST_CLIENT_ID].contains(&kind);
    let routed = if is_known {
        route_to(ctx, subject, kind)
    } else {
        route(ctx, subject)
    };
    routed.map_err(|_| {
        let log = format!("{subject}: light client module route not found");
        SdkError::new(client_errors::CODESPACE, 32, log)
    })?;
    // The subject's module also reads the substitute, of whatever type it is.
    let in_wasm = |id| (kind == CLIENT_TYPE).then_some(WasmClient { contracts, id });
    let status = |ctx: &mut Context<'_>, id| match in_wasm(id) {
        Some(client) => client.status(ctx),
        None if kind == LOCALHOST_CLIENT_ID => Ok(Status::ACTIVE),
        None => status(ctx, id),
    };
    HOST.check_recovery_subject(subject, status(ctx, subject)?.as_str())
        .map_err(x_ibc::client::recovery_error)?;
    let latest = |ctx: &mut Context<'_>, id| -> Result<_> {
        if let Some(client) = in_wasm(id) {
            return client.stored_height(ctx);
        }
        let state = client_state(ctx, id)?;
        Ok(state.latest_height.unwrap_or_default())
    };
    HOST.check_recovery_substitute(
        substitute,
        ctx,
        |ctx| Ok(status(ctx, substitute)?.0),
        |ctx| {
            let old = latest(ctx, subject)?;
            let new = latest(ctx, substitute)?;
            Ok((height::parts(&old), height::parts(&new)))
        },
        x_ibc::client::recovery_error,
    )?;
    if let Some(client) = in_wasm(subject) {
        client.recover(ctx, substitute)?;
    } else {
        let state = client_state(ctx, subject)?;
        let other = ClientState::Tendermint(Box::new(client_state(ctx, substitute)?));
        tm::check_substitute_and_update_state(ctx, subject, &state, substitute, &other.to_any())?;
    }
    ctx.events.emit_all([
        event(
            "recover_client",
            [("subject_client_id", subject), ("client_type", kind)],
        ),
        event("message", [("module", "ibc_client")]),
    ]);
    Ok(())
}

#[cfg(test)]
mod tests {
    /// Upgrades clients too.
    #[test]
    fn moves_clients_as_gaia_does() {
        let fixtures = include_str!("../../testdata/moves.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }
}
