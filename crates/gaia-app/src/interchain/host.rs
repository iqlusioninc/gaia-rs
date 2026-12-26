//! Interchain accounts on this chain that other chains control. They can be
//! created, but their packets are not implemented yet.

use celestia_proto::cosmos::auth::v1beta1::BaseAccount;
use celestia_proto::ibc::applications::interchain_accounts::v1::InterchainAccount;
use x_auth::Account;
use x_icahost::STORE_KEY;
use x_icahost::host::generate_address;

use super::*;

fn check_enabled(ctx: &mut Context<'_>) -> Result<()> {
    if !x_icahost::get_params(ctx)?.host_enabled {
        return Err(SdkError::new(
            "icahost",
            2,
            "host submodule is disabled".to_owned(),
        ));
    }
    Ok(())
}

/// The host's `OnChanOpenTry`: creates the account, unless it exists already,
/// and tells its address.
pub(crate) fn open_try(ctx: &mut Context<'_>, proposal: &Proposal<'_>) -> Result<String> {
    check_enabled(ctx)?;
    let (port, hop) = (proposal.port, proposal.hop);
    if port != HOST_PORT {
        let log = format!("expected {HOST_PORT}, got {port}");
        return Err(error(16, &log));
    }
    let mut metadata = match metadata_from_version(proposal.version) {
        Ok(metadata) => metadata,
        Err(_) => default_metadata(other_connection(ctx, hop)?, hop.to_owned()),
    };
    // The controller may not know it.
    hop.clone_into(&mut metadata.host_connection_id);
    validate(ctx, hop, &metadata, |other| (other, hop.to_owned()))?;

    let owner = proposal.counterparty.port_id.as_str();
    if let Some(id) = x_icahost::get_active_channel_id(ctx, hop, owner)? {
        let channel = channel::get_channel(ctx, port, &id)?
            .ok_or_else(|| go_panic(format!("active channel {id} does not exist")))?;
        if channel.state() != State::Closed {
            return Err(already_active(&id, port));
        }
    }
    metadata.address = account(ctx, hop, owner)?;
    Ok(metadata_json(&metadata))
}

/// The address of the account that a port of the other chain controls.
fn account(ctx: &mut Context<'_>, hop: &str, owner: &str) -> Result<String> {
    let key = x_icahost::key_owner_account(owner, hop);
    let address = ctx.get(STORE_KEY, &key)?.unwrap_or_default();
    if address.is_empty() {
        return create_account(ctx, hop, owner);
    }
    let address = String::from_utf8(address).map_err(|e| go_panic(e.to_string()))?;
    let bytes = sdk::address::acc_from_bech32(&address).map_err(|e| go_panic(e.log))?;
    let found = x_auth::get_account(ctx, &bytes)?;
    if !matches!(found, Some(Account::Interchain(_))) {
        let log =
            format!("existing account address {address}, does not have interchain account type");
        return Err(error(19, &log));
    }
    Ok(address)
}

/// `createInterchainAccount`.
fn create_account(ctx: &mut Context<'_>, hop: &str, owner: &str) -> Result<String> {
    let bytes = generate_address(ctx, hop, owner);
    let address = x_auth::bech32(&bytes)?;
    if x_auth::get_account(ctx, &bytes)?.is_some() {
        let log =
            format!("existing account for newly generated interchain account address {address}");
        return Err(error(3, &log));
    }
    let account = Account::Interchain(InterchainAccount {
        base_account: Some(BaseAccount {
            address: address.clone(),
            pub_key: None,
            account_number: x_auth::next_account_number(ctx)?,
            sequence: 0,
        }),
        account_owner: owner.to_owned(),
    });
    x_auth::set_account(ctx, &account)?;
    x_icahost::set_interchain_account_address(ctx, hop, owner, &address)?;
    Ok(address)
}

/// The host's `OnChanOpenConfirm`: packets can now come through the channel.
pub(crate) fn open_confirm(ctx: &mut Context<'_>, port: &str, id: &str) -> Result<()> {
    check_enabled(ctx)?;
    let channel = channel::get_channel(ctx, port, id)?.ok_or_else(|| {
        channel_errors::channel_not_found(format!("port ID ({port}) channel ID ({id})"))
    })?;
    let hop = channel.connection_hops.first().map_or("", String::as_str);
    let owner = channel.counterparty.clone().unwrap_or_default().port_id;
    x_icahost::set_active_channel_id(ctx, hop, &owner, id)
}
