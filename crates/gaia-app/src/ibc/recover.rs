//! Recovery of light clients: governance lets an expired or frozen one go on
//! from the state of another. A failed proposal keeps the error's text.

pub(crate) use celestia_proto::ibc::core::client::v1::MsgRecoverClient;
use celestia_proto::ibc::core::client::v1::MsgRecoverClientResponse;
use sdk::event::event;
use sdk::{Context, Result, SdkError};
use x_ibc::client::{ClientState, LOCALHOST_CLIENT_ID, Status};
use x_ibc::errors::client as client_errors;
use x_ibc::height;
use x_ibc::lightclients::tendermint as tm;

use super::{TENDERMINT, client_state, route, route_to, status};
use crate::params::check_signer;

pub(crate) fn recover_client(
    ctx: &mut Context<'_>,
    msg: &MsgRecoverClient,
) -> Result<MsgRecoverClientResponse> {
    check_signer(&msg.signer)?;
    recover(ctx, &msg.subject_client_id, &msg.substitute_client_id)
        .map_err(|e| e.wrap("client recovery failed"))?;
    Ok(MsgRecoverClientResponse {})
}

fn recover(ctx: &mut Context<'_>, subject: &str, substitute: &str) -> Result<()> {
    let is_local = subject == LOCALHOST_CLIENT_ID;
    let routed = if is_local {
        route_to(ctx, subject, subject)
    } else {
        route(ctx, subject)
    };
    routed.map_err(|_| {
        let log = format!("{subject}: light client module route not found");
        SdkError::new(client_errors::CODESPACE, 32, log)
    })?;
    let found = if is_local {
        Status::Active
    } else {
        status(ctx, subject)?
    };
    if found == Status::Active {
        return Err(client_errors::invalid_recovery_client(format!(
            "cannot recover subject client ({subject}) with status {}",
            found.as_str()
        )));
    }
    let found = status(ctx, substitute)?;
    if found != Status::Active {
        return Err(client_errors::client_not_active(format!(
            "cannot recover client using substitute client ({substitute}) with status {}",
            found.as_str()
        )));
    }
    let mut latest = |id| -> Result<_> {
        let state = client_state(ctx, id)?;
        Ok(state.latest_height.unwrap_or_default())
    };
    let [old, new] = [latest(subject)?, latest(substitute)?];
    if !height::lt(&old, &new) {
        return Err(client_errors::invalid_height(format!(
            "subject client state latest height is greater or equal to substitute client state \
             latest height ({} >= {})",
            height::to_string(&old),
            height::to_string(&new)
        )));
    }
    let state = client_state(ctx, subject)?;
    let other = ClientState::Tendermint(Box::new(client_state(ctx, substitute)?));
    tm::check_substitute_and_update_state(ctx, subject, &state, substitute, &other.to_any())?;
    ctx.events.emit_all([
        event(
            "recover_client",
            [("subject_client_id", subject), ("client_type", TENDERMINT)],
        ),
        event("message", [("module", "ibc_client")]),
    ]);
    Ok(())
}
