//! Interchain accounts on this chain that other chains control.

use celestia_proto::Any;
use celestia_proto::cosmos::auth::v1beta1::BaseAccount;
use celestia_proto::cosmos::base::abci::v1beta1::TxMsgData;
use celestia_proto::ibc::applications::interchain_accounts::v1::InterchainAccount;
use sdk::event::event;
use sdk::router::MsgRouter;
use x_auth::Account;
use x_ibc::router::Acknowledgement;
use x_icahost::STORE_KEY;
use x_icahost::host::{Registry, deserialize_cosmos_tx, generate_address, packet_data};

use super::*;
use crate::router::{Router, has_handler};
use crate::tx;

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

/// Fails for the outcome of a packet, as the host does not send any.
pub(crate) fn sends_nothing() -> SdkError {
    error(5, "a host chain does not send a packet over the channel")
}

/// The host's `OnRecvPacket`: runs the messages in a packet for an account.
pub(crate) fn receive_packet(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    packet: &Packet,
) -> Result<Acknowledgement> {
    let module = ("module", "interchainaccounts".to_owned());
    let channel = ("host_channel_id", packet.destination_channel.clone());
    let success = |success: bool| ("success", success.to_string());
    if let Err(error) = check_enabled(ctx) {
        let failed = ("error", error.log.clone());
        ctx.events.emit(event(
            "ics27_packet",
            [module, channel, failed, success(false)],
        ));
        return Ok(Acknowledgement::error(&error));
    }
    match run_packet(ctx, router, packet) {
        Ok(response) => {
            ctx.events
                .emit(event("ics27_packet", [module, channel, success(true)]));
            Ok(Acknowledgement::result(&response))
        }
        Err(error) if error.is_panic() => Err(error),
        Err(error) => {
            let failed = ("error", error.log.clone());
            ctx.events.emit(event(
                "ics27_packet",
                [module, channel, success(false), failed],
            ));
            Ok(Acknowledgement::error(&error))
        }
    }
}

/// The keeper's `OnRecvPacket`: the responses to the messages.
fn run_packet(ctx: &mut Context<'_>, router: Router<'_>, packet: &Packet) -> Result<Vec<u8>> {
    let (kind, data) = packet_data(&packet.data).ok_or_else(|| {
        ibc_errors::invalid_type("cannot unmarshal ICS-27 interchain account packet data")
    })?;
    let (port, id) = (&packet.destination_port, &packet.destination_channel);
    let channel = channel::get_channel(ctx, port, id)?.ok_or_else(|| {
        ibc_errors::not_found(format!(
            "app version not found for port {port} and channel {id}"
        ))
    })?;
    let metadata = metadata_from_version(&channel.version)?;
    if kind != EXECUTE {
        return Err(error(2, "the type of the packet"));
    }
    let messages = read_messages(&data, &metadata.encoding)
        .map_err(|e| e.wrap("failed to deserialize interchain account transaction"))?;
    run_messages(ctx, router, packet, &messages)
        .map_err(|e| e.wrap("failed to execute interchain account transaction"))
}

/// `DeserializeCosmosTx`.
fn read_messages(data: &[u8], encoding: &str) -> Result<Vec<Any>> {
    if encoding == ENCODINGS[1] {
        return Err(unsupported("an interchain account's messages in JSON"));
    }
    let registry = Registry {
        is_registered: has_handler,
        is_msg: has_handler,
    };
    match deserialize_cosmos_tx(data, encoding, registry, false) {
        // An empty message fails later in Go.
        Ok(messages) => messages
            .into_iter()
            .collect::<Option<_>>()
            .ok_or_else(|| unsupported("an interchain account's empty message")),
        Err(error) if error.is_panic() || encoding != ENCODINGS[0] => Err(error),
        // Gaia may know a type that is not known here.
        Err(error) => Err(unsupported(&format!(
            "an interchain account's messages ({})",
            error.log
        ))),
    }
}

/// `executeTx`: runs all of the messages or none.
fn run_messages(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    packet: &Packet,
    messages: &[Any],
) -> Result<Vec<u8>> {
    let hop = hop_of(ctx, &packet.destination_port, &packet.destination_channel)?;
    authenticate(ctx, messages, &hop, &packet.source_port)?;
    let branch = ctx.branch();
    let mut run = || -> Result<Vec<Any>> {
        let mut responses = Vec::with_capacity(messages.len());
        for message in messages {
            router.validate_basic(message)?;
            responses.push(router.handle(ctx, message)?);
        }
        Ok(responses)
    };
    match run() {
        Ok(msg_responses) => {
            ctx.write(branch);
            let data = TxMsgData {
                msg_responses,
                ..TxMsgData::default()
            };
            Ok(data.encode_to_vec())
        }
        Err(error) => {
            ctx.discard(branch);
            Err(error)
        }
    }
}

/// `authenticateTx`: the account may only sign for itself.
fn authenticate(ctx: &mut Context<'_>, messages: &[Any], hop: &str, owner: &str) -> Result<()> {
    let key = x_icahost::key_owner_account(owner, hop);
    let account = ctx.get(STORE_KEY, &key)?.unwrap_or_default();
    if account.is_empty() {
        let log = format!("failed to retrieve interchain account on port {owner}");
        return Err(error(8, &log));
    }
    let allowed = x_icahost::get_params(ctx)?.allow_messages;
    for message in messages {
        let kind = &message.type_url;
        if !x_icahost::contains_msg_type(&allowed, kind) {
            let log = format!("message type not allowed: {kind}");
            return Err(ibc_errors::unauthorized(log));
        }
        if tx::names_disputed_account(&message.value)?.is_some() {
            return Err(unsupported(
                "an interchain account that names a module account",
            ));
        }
        let signers = x_ante::txview::msg_signers(message)
            .map_err(|e| unsupported(&format!("an interchain account's signers ({})", e.log)))?;
        for signer in signers {
            let signer = x_auth::bech32(&signer)?;
            if signer.as_bytes() != account {
                let log = format!("unexpected signer address: got {signer}");
                return Err(ibc_errors::unauthorized(log));
            }
        }
    }
    Ok(())
}
