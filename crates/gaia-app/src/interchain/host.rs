//! Interchain accounts on this chain that other chains control.

use celestia_proto::Any;
use celestia_proto::cosmos::auth::v1beta1::BaseAccount;
use celestia_proto::cosmos::base::abci::v1beta1::TxMsgData;
use celestia_proto::ibc::applications::interchain_accounts::v1::{CosmosTx, InterchainAccount};
use sdk::event::event;
use sdk::router::MsgRouter;
use x_auth::Account;
use x_ibc::router::Acknowledgement;
use x_icahost::STORE_KEY;
use x_icahost::host::{Registry, deserialize_cosmos_tx, generate_address, packet_data};

use super::*;
use crate::router::{Router, has_handler};

const COSMOS_TX: &str = "ibc.applications.interchain_accounts.v1.CosmosTx";

/// Messages of contracts that Gaia can read, but has no handler for.
const CONTRACT_MESSAGES: [&str; 2] = [
    "/cosmwasm.wasm.v1.MsgIBCCloseChannel",
    "/cosmwasm.wasm.v1.MsgIBCSend",
];

/// Messages and proposals of the interchain security that Gaia had until v29.
/// It still knows their names, takes any bytes for them and then ignores these.
const REMOVED: &str = "/interchain_security.ccv.provider.v1.";
const REMOVED_MESSAGES: [&str; 14] = [
    "MsgAssignConsumerKey",
    "MsgChangeRewardDenoms",
    "MsgConsumerAddition",
    "MsgConsumerModification",
    "MsgConsumerRemoval",
    "MsgCreateConsumer",
    "MsgOptIn",
    "MsgOptOut",
    "MsgRemoveConsumer",
    "MsgSetConsumerCommissionRate",
    "MsgSubmitConsumerDoubleVoting",
    "MsgSubmitConsumerMisbehaviour",
    "MsgUpdateConsumer",
    "MsgUpdateParams",
];

const REMOVED_PROPOSALS: [&str; 5] = [
    "ChangeRewardDenomsProposal",
    "ConsumerAdditionProposal",
    "ConsumerModificationProposal",
    "ConsumerRemovalProposal",
    "EquivocationProposal",
];

fn is_removed_proposal(name: &str) -> bool {
    REMOVED_PROPOSALS.contains(&name)
}

fn is_removed(type_url: &str) -> bool {
    type_url
        .strip_prefix(REMOVED)
        .is_some_and(|name| REMOVED_MESSAGES.contains(&name))
}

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
        let log = "unknown data type".to_owned();
        return Err(SdkError::new("interchainaccounts", 2, log));
    }
    let messages = read_messages(&data, &metadata.encoding)
        .map_err(|e| e.wrap("failed to deserialize interchain account transaction"))?;
    run_messages(ctx, router, packet, &messages)
        .map_err(|e| e.wrap("failed to execute interchain account transaction"))
}

/// `DeserializeCosmosTx`. A message can be empty.
pub(super) fn read_messages(data: &[u8], encoding: &str) -> Result<Vec<Option<Any>>> {
    if encoding == ENCODINGS[1] {
        return read_json_messages(data);
    }
    if encoding != ENCODINGS[0] {
        let log = format!("unsupported encoding format {encoding}");
        return Err(error(18, &log));
    }
    let data = txdecode::gogo_unmarshal(COSMOS_TX, data).map_err(|e| unreadable(&e))?;
    let messages = CosmosTx::decode(data.as_slice())
        .map_err(|e| unsupported(&format!("an interchain account's messages ({e})")))?
        .messages;
    messages.into_iter().map(read_message).collect()
}

/// The same for messages in JSON. All errors have the same code, but not
/// always Go's text.
fn read_json_messages(data: &[u8]) -> Result<Vec<Option<Any>>> {
    let unreadable = |problem: &str, log: &str| {
        ibc_errors::invalid_type(format!("cannot {problem} CosmosTx with proto3 json: {log}"))
    };
    let (messages, written) = json::read_messages(data).map_err(|fail| match fail {
        json::Fail::Error(log) => unreadable("unmarshal", &log),
        json::Fail::Panic(log) => go_panic(log),
    })?;
    let messages = messages.into_iter().map(|message| match message {
        Some((type_url, value)) => read_message(Any { type_url, value }),
        None => Ok(None),
    });
    let messages = messages.collect::<Result<Vec<_>>>()?;
    match json::is_equal(data, &written) {
        Ok(true) => Ok(messages),
        Ok(false) => Err(ibc_errors::invalid_type(format!(
            "original and reconstructed JSON objects do not match, original: {}, reconstructed: {}",
            String::from_utf8_lossy(data),
            String::from_utf8_lossy(&written)
        ))),
        Err(log) => Err(ibc_errors::invalid_type(format!(
            "cannot compare original and reconstructed JSON: {log}"
        ))),
    }
}

/// `UnpackInterfaces` for one of the messages.
fn read_message(message: Any) -> Result<Option<Any>> {
    let kind = message.type_url.as_str();
    if kind.is_empty() {
        return Ok(None);
    }
    if is_removed(kind) {
        let value = vec![];
        return Ok(Some(Any { value, ..message }));
    }
    if kind.strip_prefix(REMOVED).is_some_and(is_removed_proposal) {
        return Err(unreadable(&format!(
            "no concrete type registered for type URL {kind} against interface *proto.Message"
        )));
    }
    if CONTRACT_MESSAGES.contains(&kind) {
        let name = kind.trim_start_matches('/');
        txdecode::gogo_unmarshal(name, &message.value).map_err(|e| unreadable(&e))?;
        return Ok(Some(message));
    }
    let registry = Registry {
        is_registered: has_handler,
        is_msg: has_handler,
    };
    let alone = CosmosTx {
        messages: vec![message],
    };
    deserialize_cosmos_tx(&alone.encode_to_vec(), ENCODINGS[0], registry, false)
        .map(|mut messages| messages.pop().flatten())
        .map_err(|error| {
            if error.is_panic() {
                return error;
            }
            if let Some(what) = known_to_gaia(&alone, &error.log) {
                return unsupported(what);
            }
            // ibc-go v10 has another code for this than v8.
            ibc_errors::invalid_type(error.log)
        })
}

/// What a message has that the shared crates refuse, but Gaia does not.
fn known_to_gaia(message: &CosmosTx, log: &str) -> Option<&'static str> {
    let is_unknown = |kind: &str| log.contains(&format!("type URL {kind}"));
    if is_unknown(REMOVED) {
        return Some("a message in another of a removed module");
    }
    if log.contains("against interface *v1beta1.Content") && is_unknown("/cosmwasm.wasm.v1.") {
        return Some("an old kind of proposal about contracts");
    }
    if CONTRACT_MESSAGES.iter().any(|kind| is_unknown(kind)) {
        return Some("a message in another that only contracts send");
    }
    // ibc-go v10 ignores the client's state in these.
    let handshake = b"/ibc.core.connection.v1.MsgConnectionOpen";
    let has_handshake = message.messages.iter().any(|message| {
        let mut parts = message.value.windows(handshake.len());
        message.type_url.as_bytes().starts_with(handshake) || parts.any(|part| part == handshake)
    });
    if has_handshake && log.contains("against interface *exported.ClientState") {
        return Some("another type as the client's state of a connection");
    }
    None
}

fn unreadable(log: &str) -> SdkError {
    ibc_errors::invalid_type(format!("cannot unmarshal CosmosTx with protobuf: {log}"))
}

/// `executeTx`: runs all of the messages or none.
fn run_messages(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    packet: &Packet,
    messages: &[Option<Any>],
) -> Result<Vec<u8>> {
    let hop = hop_of(ctx, &packet.destination_port, &packet.destination_channel)?;
    let messages = authenticate(ctx, messages, &hop, &packet.source_port)?;
    let branch = ctx.branch();
    let mut run = || -> Result<Vec<Any>> {
        let mut responses = Vec::with_capacity(messages.len());
        for message in &messages {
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
fn authenticate(
    ctx: &mut Context<'_>,
    messages: &[Option<Any>],
    hop: &str,
    owner: &str,
) -> Result<Vec<Any>> {
    let key = x_icahost::key_owner_account(owner, hop);
    let account = ctx.get(STORE_KEY, &key)?.unwrap_or_default();
    let account = String::from_utf8(account).map_err(|e| go_panic(e.to_string()))?;
    if account.is_empty() {
        let log = format!("failed to retrieve interchain account on port {owner}");
        return Err(error(8, &log));
    }
    let allowed = x_icahost::get_params(ctx)?.allow_messages;
    let mut all = Vec::with_capacity(messages.len());
    for message in messages {
        let kind = message.as_ref().map_or("/", |message| &message.type_url);
        if !x_icahost::contains_msg_type(&allowed, kind) {
            let log = format!("message type not allowed: {kind}");
            return Err(ibc_errors::unauthorized(log));
        }
        let signers = signers(message.as_ref()).map_err(|e| {
            e.wrap(format!(
                "failed to obtain message signers for message type {kind}"
            ))
        })?;
        for signer in signers {
            let signer = x_auth::bech32(&signer)?;
            if signer != account {
                let log = format!("unexpected signer address: expected {account}, got {signer}");
                return Err(ibc_errors::unauthorized(log));
            }
        }
        all.extend(message.clone());
    }
    Ok(all)
}

/// `GetMsgV1Signers`: who has to sign a message, which Go encodes again first.
fn signers(message: Option<&Any>) -> Result<Vec<Vec<u8>>> {
    let plain = |log: String| x_ibc::errors::unregistered(log);
    let Some(message) = message else {
        let log =
            "expecting non nil value to create a new Any, failed packing protobuf message to Any";
        return Err(plain(log.to_owned()));
    };
    let kind = &message.type_url;
    let message = txdecode::gogo_repack(message);
    celestia_proto::signers::unpack_check(kind, &message.value)
        .map_err(|e| plain(e.to_string()))?;
    match celestia_proto::signers::get_signers(kind, &message.value) {
        Some(signers) => {
            let signers = signers.map_err(|e| plain(e.to_string()))?;
            x_ante::txview::signer_bytes(kind, signers)
        }
        None if is_removed(kind) || CONTRACT_MESSAGES.contains(&kind.as_str()) => {
            Err(plain(format!(
                "no cosmos.msg.v1.signer option found for message {}; use DefineCustomGetSigners to specify a custom getter",
                kind.trim_start_matches('/')
            )))
        }
        None => Err(unsupported(&format!("the signers of {kind}"))),
    }
}
