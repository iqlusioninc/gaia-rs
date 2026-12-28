//! Differences of ibc-go v10 to v8, which the shared crate ports, in what a
//! message may have. They change the codes of failed transactions.

use celestia_proto::Any;
use celestia_proto::ibc::core::client::v1::MsgRecoverClient;
use celestia_proto::ibc::core::connection::v1::Counterparty;
use prost::Name;
use sdk::{Result, SdkError};
use x_ibc::{connection, host};

use super::HOST;
use crate::router::decode;

/// Check the original bytes with Gaia's four-byte minimum.
pub(crate) fn client_identifier(id: &str) -> Result<()> {
    host::client_identifier_validator_for(HOST, id)
}

/// Preserve validation order for the connection, client and commitment prefix.
pub(crate) fn connection_counterparty(counterparty: &Counterparty) -> Result<()> {
    connection::validate_counterparty_for(HOST, counterparty)
}

/// `ValidateBasic` of IBC's messages.
pub(crate) fn validate_basic(msg: &Any) -> Result<()> {
    if msg.type_url == MsgRecoverClient::type_url() {
        return validate_recovery(&decode(msg)?);
    }
    x_ibc::msgs::validate_basic_for(HOST, msg)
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

/// Map the v8 trust level error to Gaia's Tendermint error.
pub(crate) fn as_in_v10(error: SdkError) -> SdkError {
    const TRUST_LEVEL: &str = "trustLevel must be within";
    if error.code == 1 && error.log.contains(TRUST_LEVEL) {
        let log = format!("{}: invalid trust level", error.log);
        return SdkError::new(super::TENDERMINT, 15, log);
    }
    error
}
