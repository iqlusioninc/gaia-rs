//! What the transfer module does when channels are opened. Its middleware do
//! nothing then.

use celestia_proto::ibc::core::channel::v1::Order;
use sdk::{Context, Result, SdkError};
use x_ibc::channel;
use x_ibc::errors::{channel as channel_errors, port as port_errors};

use super::VERSION;
use crate::handshake::Proposal;

fn invalid_version(version: &str) -> SdkError {
    let log = format!("expected one of [{VERSION}], got {version}: invalid ICS20 version");
    SdkError::new("transfer", 2, log)
}

/// `ValidateTransferChannelParams`.
fn validate(ctx: &mut Context<'_>, proposal: &Proposal<'_>) -> Result<()> {
    if proposal.ordering != i32::from(Order::Unordered) {
        let order = channel::order_name(proposal.ordering);
        let log = format!("expected ORDER_UNORDERED channel, got {order} ");
        return Err(channel_errors::invalid_channel_ordering(log));
    }
    let (port, expected) = (proposal.port, x_transfer::get_port(ctx)?);
    if port != expected {
        return Err(port_errors::invalid_port(format!(
            "invalid port: {port}, expected {expected}"
        )));
    }
    Ok(())
}

pub(crate) fn open_init(ctx: &mut Context<'_>, proposal: &Proposal<'_>) -> Result<String> {
    validate(ctx, proposal)?;
    let version = proposal.version;
    if !version.trim().is_empty() && version != VERSION {
        return Err(invalid_version(version));
    }
    Ok(VERSION.to_owned())
}

/// Answers another version with the one that there is.
pub(crate) fn open_try(ctx: &mut Context<'_>, proposal: &Proposal<'_>) -> Result<String> {
    validate(ctx, proposal)?;
    Ok(VERSION.to_owned())
}

pub(crate) fn open_ack(version: &str) -> Result<()> {
    if version != VERSION {
        return Err(invalid_version(version));
    }
    Ok(())
}
