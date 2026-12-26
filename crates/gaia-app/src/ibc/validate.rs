//! Differences of ibc-go v10 to v8, which the shared crate ports, in what a
//! message may have. They change the codes of failed transactions.

use celestia_proto::Any;
use celestia_proto::ibc::core::client::v1::{
    MsgRecoverClient, MsgSubmitMisbehaviour, MsgUpdateClient,
};
use celestia_proto::ibc::core::connection::v1::{MsgConnectionOpenInit, MsgConnectionOpenTry};
use celestia_proto::ibc::lightclients::tendermint::v1::Misbehaviour;
use prost::{Message, Name};
use sdk::{Result, SdkError};
use x_ibc::host;

use super::MsgUpgradeClient;
use crate::router::decode;

/// Makes the shortest identifiers that v10 allows long enough for v8.
const PADDING: &str = ".....";

/// `ClientIdentifierValidator`: 4 characters are enough, not 9.
pub(crate) fn client_identifier(id: &str) -> Result<()> {
    let id = &mut id.to_owned();
    pad(id);
    host::client_identifier_validator(id).map_err(as_in_v10)
}

fn pad(id: &mut String) {
    // Others have no valid length or another error comes first.
    if (4..9).contains(&gostr::go_len(id)) && !id.contains('/') && !id.trim().is_empty() {
        id.push_str(PADDING);
    }
}

/// `ValidateBasic` of IBC's messages.
pub(crate) fn validate_basic(msg: &Any) -> Result<()> {
    if msg.type_url == MsgRecoverClient::type_url() {
        return validate_recovery(&decode(msg)?);
    }
    let padded = padded(msg)?;
    let msg = padded.as_ref().unwrap_or(msg);
    x_ibc::msgs::validate_basic(msg)
        .unwrap_or(Ok(()))
        .map_err(as_in_v10)
}

fn validate_recovery(msg: &MsgRecoverClient) -> Result<()> {
    sdk::address::acc_from_bech32_go_v(&msg.signer).map_err(|e| {
        x_ibc::errors::ibc::invalid_address(format!("string could not be parsed as address: {e}"))
    })?;
    client_identifier(&msg.subject_client_id)?;
    client_identifier(&msg.substitute_client_id)?;
    if msg.subject_client_id == msg.substitute_client_id {
        return Err(x_ibc::errors::client::invalid_substitute(
            "subject and substitute clients must be different",
        ));
    }
    Ok(())
}

/// The message with longer identifiers, if it has some that may be short.
fn padded(msg: &Any) -> Result<Option<Any>> {
    let url = &msg.type_url;
    Ok(Some(if *url == MsgUpdateClient::type_url() {
        let mut msg: MsgUpdateClient = decode(msg)?;
        pad(&mut msg.client_id);
        pad_misbehaviour(msg.client_message.as_mut());
        Any::pack(&msg)
    } else if *url == MsgSubmitMisbehaviour::type_url() {
        let mut msg: MsgSubmitMisbehaviour = decode(msg)?;
        pad(&mut msg.client_id);
        pad_misbehaviour(msg.misbehaviour.as_mut());
        Any::pack(&msg)
    } else if *url == MsgUpgradeClient::type_url() {
        let mut msg: MsgUpgradeClient = decode(msg)?;
        pad(&mut msg.client_id);
        Any::pack(&msg)
    } else if *url == MsgConnectionOpenInit::type_url() {
        let mut msg: MsgConnectionOpenInit = decode(msg)?;
        pad(&mut msg.client_id);
        if let Some(counterparty) = &mut msg.counterparty {
            pad(&mut counterparty.client_id);
        }
        Any::pack(&msg)
    } else if *url == MsgConnectionOpenTry::type_url() {
        let mut msg: MsgConnectionOpenTry = decode(msg)?;
        pad(&mut msg.client_id);
        if let Some(counterparty) = &mut msg.counterparty {
            pad(&mut counterparty.client_id);
        }
        Any::pack(&msg)
    } else {
        return Ok(None);
    }))
}

#[expect(
    deprecated,
    reason = "ibc-go still validates the identifier in misbehaviour"
)]
fn pad_misbehaviour(message: Option<&mut Any>) {
    if let Some(any) = message
        && let Some(Ok(mut misbehaviour)) = any.unpack::<Misbehaviour>()
        && (4..9).contains(&misbehaviour.client_id.len())
    {
        pad(&mut misbehaviour.client_id);
        any.value = misbehaviour.encode_to_vec();
    }
}

/// The error of v10 for one of v8.
pub(crate) fn as_in_v10(mut error: SdkError) -> SdkError {
    const TRUST_LEVEL: &str = "trustLevel must be within";
    let v8 = "must be between 9-64 characters";
    if error.log.contains(v8) {
        error.log = error.log.replace(v8, "must be between 4-64 characters");
    }
    if error.codespace == "host" {
        error.log = error.log.replace(PADDING, "");
    }
    if error.code == 1 && error.log.contains(TRUST_LEVEL) {
        let log = format!("{}: invalid trust level", error.log);
        return SdkError::new(super::TENDERMINT, 15, log);
    }
    error
}
