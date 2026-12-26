//! Upgrades of light clients, for a chain that starts anew with another
//! revision or other parameters. The old chain stores what the new one's
//! clients start from.

use celestia_proto::ibc::core::client::v1::Height;
pub(crate) use celestia_proto::ibc::core::client::v1::MsgUpgradeClient;
use celestia_proto::ibc::core::client::v1::MsgUpgradeClientResponse;
use celestia_proto::ibc::core::commitment::v1::{MerklePath, MerkleRoot};
use celestia_proto::ibc::lightclients::tendermint::v1::{ClientState, ConsensusState};
use math::{Int, LegacyDec};
use prost::Message;
use protobuf_wkt::Duration;
use sdk::coins::math_err;
use sdk::event::event;
use sdk::time::{duration_from_nanos, duration_nanos};
use sdk::{Context, Result, SdkError};
use x_ibc::client::LOCALHOST_CLIENT_ID;
use x_ibc::errors::{client as client_errors, ibc as ibc_errors};
use x_ibc::lightclients::tendermint as tm;
use x_ibc::{commitment, height};

use super::{TENDERMINT, active_client, client_state, route_to};
use crate::unsupported;

pub(crate) fn upgrade_client(
    ctx: &mut Context<'_>,
    msg: &MsgUpgradeClient,
) -> Result<MsgUpgradeClientResponse> {
    let id = &msg.client_id;
    if id == LOCALHOST_CLIENT_ID {
        route_to(ctx, id, id)?;
        let error = client_errors::invalid_upgrade_client("cannot upgrade localhost client");
        return Err(error.wrap(format!("cannot upgrade client with ID {id}")));
    }
    active_client(ctx, "upgrade", id)?;
    verify_and_update(ctx, msg)
        .map_err(|e| e.wrap(format!("cannot upgrade client with ID {id}")))?;
    let latest = client_state(ctx, id)?.latest_height.unwrap_or_default();
    ctx.events.emit_all([
        event(
            "upgrade_client",
            [
                ("client_id", id.clone()),
                ("client_type", TENDERMINT.to_owned()),
                ("consensus_height", height::to_string(&latest)),
            ],
        ),
        event("message", [("module", "ibc_client")]),
    ]);
    Ok(MsgUpgradeClientResponse {})
}

/// The light client's `VerifyUpgradeAndUpdateState`.
fn verify_and_update(ctx: &mut Context<'_>, msg: &MsgUpgradeClient) -> Result<()> {
    let id = &msg.client_id;
    let state = msg.client_state.clone().unwrap_or_default();
    let consensus = msg.consensus_state.clone().unwrap_or_default();
    let (Some(new), Some(new_consensus)) = (
        state.unpack::<ClientState>(),
        consensus.unpack::<ConsensusState>(),
    ) else {
        // Go would read them as if they were Tendermint's.
        return Err(unsupported("an upgrade to a client of another type"));
    };
    let new = new.map_err(|e| client_errors::invalid_client(e.to_string()))?;
    let new_consensus =
        new_consensus.map_err(|e| client_errors::invalid_consensus(e.to_string()))?;

    let old = client_state(ctx, id)?;
    let last = old.latest_height.unwrap_or_default();
    let latest = new.latest_height.unwrap_or_default();
    if !height::gt(&latest, &last) {
        return Err(ibc_errors::invalid_height(format!(
            "upgraded client height {} must be at greater than current client height {}",
            height::to_string(&latest),
            height::to_string(&last)
        )));
    }
    if old.upgrade_path.is_empty() {
        return Err(client_errors::invalid_upgrade_client(
            "cannot upgrade client, no upgrade path set",
        ));
    }
    let client_proof = tm::ics23_proof(&msg.proof_upgrade_client, "client")?;
    let consensus_proof = tm::ics23_proof(&msg.proof_upgrade_consensus_state, "consensus state")?;
    let trusted = tm::get_consensus_state(ctx, id, &last)?.ok_or_else(|| {
        client_errors::consensus_state_not_found(
            "could not retrieve consensus state for lastHeight",
        )
    })?;
    let root = trusted.root.unwrap_or_default().hash;
    for (proof, value, name, what) in [
        (
            client_proof,
            tm::client_state_any(&tm::zero_custom_fields(&new)),
            "upgradedClient",
            "client",
        ),
        (
            consensus_proof,
            tm::consensus_state_any(&new_consensus),
            "upgradedConsState",
            "consensus",
        ),
    ] {
        let path = upgrade_path(&old.upgrade_path, &last, name);
        let value = value.encode_to_vec();
        commitment::verify_membership(&proof, &old.proof_specs, &root, &path, &value)
            .map_err(|e| proof_failed(&e, what, &path))?;
    }

    // What the other chain chose is from the new client, the rest from the old.
    let upgraded = ClientState {
        chain_id: new.chain_id,
        trust_level: old.trust_level,
        trusting_period: Some(trusting_period(
            old.trusting_period.unwrap_or_default(),
            old.unbonding_period.unwrap_or_default(),
            new.unbonding_period.unwrap_or_default(),
        )?),
        unbonding_period: new.unbonding_period,
        max_clock_drift: old.max_clock_drift,
        frozen_height: Some(Height::default()),
        latest_height: new.latest_height,
        proof_specs: new.proof_specs,
        upgrade_path: new.upgrade_path,
        ..ClientState::default()
    };
    tm::validate(&upgraded).map_err(|e| {
        super::validate::as_in_v10(e).wrap("updated client state failed basic validation")
    })?;
    let consensus = ConsensusState {
        timestamp: new_consensus.timestamp,
        root: Some(MerkleRoot {
            hash: tm::SENTINEL_ROOT.into(),
        }),
        next_validators_hash: new_consensus.next_validators_hash,
    };
    tm::set_client_state(ctx, id, &upgraded)?;
    tm::set_consensus_state(ctx, id, &consensus, &latest)?;
    tm::set_consensus_metadata(ctx, id, &latest)
}

fn proof_failed(error: &SdkError, what: &str, path: &MerklePath) -> SdkError {
    let path = path.key_path.join(" ");
    error
        .clone()
        .wrap(format!("{what} state proof failed. Path: [{path}]"))
}

fn upgrade_path(path: &[String], last: &Height, name: &str) -> MerklePath {
    let mut key_path = path.to_vec();
    if let Some(key) = key_path.last_mut() {
        *key = format!("{key}/{}/{name}", last.revision_height);
    }
    MerklePath { key_path }
}

/// `calculateNewTrustingPeriod`: shrinks with the unbonding period. The shared
/// crate, which ports v8, keeps it.
fn trusting_period(
    trusting: Duration,
    old_unbonding: Duration,
    new_unbonding: Duration,
) -> Result<Duration> {
    let nanos = [trusting, old_unbonding, new_unbonding].map(|d| duration_nanos(&d));
    if nanos[2] >= nanos[1] {
        return Ok(trusting);
    }
    let decimal = |nanos: i128| {
        let nanos = i64::try_from(nanos).map_err(|e| client_errors::invalid_client(e.to_string()));
        nanos.map(|nanos| LegacyDec::from_int(&Int::from(nanos)))
    };
    let [trusting, old, new] = [decimal(nanos[0])?, decimal(nanos[1])?, decimal(nanos[2])?];
    let scaled = trusting
        .checked_mul(&new)
        .and_then(|product| product.checked_quo(&old))
        .map_err(math_err)?;
    let nanos = scaled.truncate_int().to_string().parse::<i64>();
    let nanos = nanos.map_err(|e| sdk::error::go_panic(e.to_string()))?;
    Ok(duration_from_nanos(nanos))
}

#[cfg(test)]
mod tests {
    /// Creates, updates, freezes and upgrades clients.
    #[test]
    fn does_what_go_does() {
        let fixtures = include_str!("../../testdata/clients.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }
}
