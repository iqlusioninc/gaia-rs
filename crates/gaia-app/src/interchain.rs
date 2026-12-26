//! Interchain accounts (ICS-27) that accounts of this chain control. Only
//! registering one is implemented.

use celestia_proto::ibc::applications::interchain_accounts::controller::v1::Params;
pub(crate) use celestia_proto::ibc::applications::interchain_accounts::controller::v1::{
    MsgRegisterInterchainAccount, MsgRegisterInterchainAccountResponse,
};
use celestia_proto::ibc::core::channel::v1::{Counterparty, Order, State};
use celestia_proto::ibc::core::connection::v1::ConnectionEnd;
use prost::Message;
use sdk::error::{go_panic, sdk as errors};
use sdk::{Context, Result, SdkError};
use serde::{Deserialize, Serialize};
use x_ibc::errors::{
    channel as channel_errors, connection as connection_errors, ibc as ibc_errors,
};
use x_ibc::{channel, connection, host};

use crate::{ibc, unsupported};

const STORE: &str = "icacontroller";
const PARAMS: &[u8] = b"params";
const PORT_PREFIX: &str = "icacontroller-";
const HOST_PORT: &str = "icahost";
const VERSION: &str = "ics27-1";
const ENCODINGS: [&str; 2] = ["proto3", "proto3json"];
const TX_TYPE: &str = "sdk_multi_msg";
/// `MaximumOwnerLength`.
const MAX_OWNER: usize = 2048;
/// `DefaultMaxAddrLength`.
const MAX_ADDRESS: usize = 128;
/// Whether an older kind of controller module gets the channel's callbacks.
/// Gaia has none.
const MIDDLEWARE_ENABLED: &[u8] = &[1];
const MIDDLEWARE_DISABLED: &[u8] = &[2];

/// What the two chains agree on, which is the channel's version.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Metadata {
    version: String,
    controller_connection_id: String,
    host_connection_id: String,
    address: String,
    encoding: String,
    tx_type: String,
}

fn error(code: u32, log: &str) -> SdkError {
    let description = match code {
        2 => "unknown data type",
        5 => "invalid message sent to channel end",
        10 => "active channel already set for this owner",
        12 => "invalid interchain accounts version",
        13 => "invalid account address",
        18 => "codec is not supported",
        _ => "interchain accounts",
    };
    SdkError::new("interchainaccounts", code, format!("{log}: {description}"))
}

/// `MsgRegisterInterchainAccount.ValidateBasic`.
pub(crate) fn validate_register(msg: &MsgRegisterInterchainAccount) -> Result<()> {
    host::connection_identifier_validator(&msg.connection_id)
        .map_err(|e| e.wrap("invalid connection ID"))?;
    if ![Order::Ordered as i32, Order::Unordered as i32].contains(&msg.ordering) {
        return Err(channel_errors::invalid_channel_ordering(
            channel::order_name(msg.ordering),
        ));
    }
    if msg.owner.trim().is_empty() {
        return Err(ibc_errors::invalid_address("owner address cannot be empty"));
    }
    if msg.owner.len() > MAX_OWNER {
        return Err(ibc_errors::invalid_address(format!(
            "owner address must not exceed {MAX_OWNER} bytes"
        )));
    }
    Ok(())
}

/// `RegisterInterchainAccount`: opens a channel for the account, which the
/// other chain creates when it answers.
pub(crate) fn register(
    ctx: &mut Context<'_>,
    msg: &MsgRegisterInterchainAccount,
) -> Result<MsgRegisterInterchainAccountResponse> {
    let port = format!("{PORT_PREFIX}{}", msg.owner);
    let hop = msg.connection_id.as_str();
    let middleware = key("isMiddlewareEnabled", &port, hop);
    if ctx.get(STORE, &middleware)?.as_deref() == Some(MIDDLEWARE_ENABLED)
        && active_channel(ctx, &port, hop)?.is_none_or(|(_, state)| state != Some(State::Closed))
    {
        return Err(error(
            5,
            "channel is already active or a handshake is in flight",
        ));
    }
    ctx.set(STORE, middleware, MIDDLEWARE_DISABLED.to_vec())?;

    if let Some((id, Some(State::Open))) = active_channel(ctx, &port, hop)? {
        return Err(already_active(&id, &port));
    }
    ctx.set(STORE, format!("port/{port}").into_bytes(), vec![1])?;
    host::port_identifier_validator(&port).map_err(|e| e.wrap("invalid port ID"))?;
    let channel_id = open_channel(ctx, &port, msg)?;
    Ok(MsgRegisterInterchainAccountResponse {
        channel_id,
        port_id: port,
    })
}

fn key(prefix: &str, port: &str, connection: &str) -> Vec<u8> {
    format!("{prefix}/{port}/{connection}").into_bytes()
}

fn active_channel_id(
    ctx: &mut Context<'_>,
    port: &str,
    connection: &str,
) -> Result<Option<String>> {
    let id = ctx
        .get(STORE, &key("activeChannel", port, connection))?
        .unwrap_or_default();
    if id.is_empty() {
        return Ok(None);
    }
    String::from_utf8(id)
        .map(Some)
        .map_err(|e| errors::logic(e.to_string()))
}

/// The channel that the owner's account had last, and its state if it exists.
fn active_channel(
    ctx: &mut Context<'_>,
    port: &str,
    connection: &str,
) -> Result<Option<(String, Option<State>)>> {
    let Some(id) = active_channel_id(ctx, port, connection)? else {
        return Ok(None);
    };
    let state = channel::get_channel(ctx, port, &id)?.map(|channel| channel.state());
    Ok(Some((id, state)))
}

fn already_active(id: &str, port: &str) -> SdkError {
    error(
        10,
        &format!("existing active channel {id} for portID {port}"),
    )
}

/// Core's `ChannelOpenInit`.
fn open_channel(
    ctx: &mut Context<'_>,
    port: &str,
    msg: &MsgRegisterInterchainAccount,
) -> Result<String> {
    let hop = msg.connection_id.as_str();
    let connection = get_connection(ctx, hop)?;
    channel::single_version_supports(&connection, msg.ordering)
        .and_then(|()| ibc::active_client(ctx, &connection.client_id))
        .map_err(|e| e.wrap("channel handshake open init failed"))?;
    let id = channel::generate_channel_identifier(ctx)?;
    let version = negotiate(ctx, port, msg).map_err(|e| {
        e.wrap(format!(
            "channel open init callback failed for port ID: {port}, channel ID: {id}"
        ))
    })?;
    let counterparty = Counterparty {
        port_id: HOST_PORT.into(),
        channel_id: String::new(),
    };
    let hops = [hop.to_owned()];
    channel::write_open_init_channel(ctx, port, &id, msg.ordering, &hops, &counterparty, &version)?;
    Ok(id)
}

fn get_connection(ctx: &mut Context<'_>, id: &str) -> Result<ConnectionEnd> {
    connection::get_connection(ctx, id)?.ok_or_else(|| connection_errors::connection_not_found(id))
}

/// The controller's `OnChanOpenInit`, which gives the channel's version.
fn negotiate(
    ctx: &mut Context<'_>,
    port: &str,
    msg: &MsgRegisterInterchainAccount,
) -> Result<String> {
    let params = ctx
        .get(STORE, PARAMS)?
        .ok_or_else(|| go_panic("ica/controller params are not set in store"))?;
    let params = Params::decode(params.as_slice()).map_err(|e| go_panic(e.to_string()))?;
    if !params.controller_enabled {
        let log = "controller submodule is disabled";
        return Err(SdkError::new(STORE, 2, log.to_owned()));
    }

    let hop = msg.connection_id.as_str();
    let metadata = if msg.version.trim().is_empty() {
        Metadata {
            version: VERSION.into(),
            controller_connection_id: hop.into(),
            host_connection_id: host_connection(ctx, hop)?,
            address: String::new(),
            encoding: ENCODINGS[0].into(),
            tx_type: TX_TYPE.into(),
        }
    } else {
        // Go's decoder also accepts some other spellings.
        serde_json::from_str(&msg.version)
            .map_err(|_| unsupported("this version of an interchain account"))?
    };
    validate(ctx, hop, &metadata)?;

    if let Some(id) = active_channel_id(ctx, port, hop)? {
        reopen(ctx, port, &id, msg.ordering, &metadata)?;
    }
    serde_json::to_string(&metadata).map_err(|e| errors::logic(e.to_string()))
}

/// The connection's identifier on the other chain.
fn host_connection(ctx: &mut Context<'_>, id: &str) -> Result<String> {
    let connection = get_connection(ctx, id)?;
    Ok(connection.counterparty.unwrap_or_default().connection_id)
}

/// `ValidateControllerMetadata`.
fn validate(ctx: &mut Context<'_>, hop: &str, metadata: &Metadata) -> Result<()> {
    let Metadata {
        version,
        controller_connection_id: controller,
        host_connection_id: host,
        address,
        encoding,
        tx_type,
    } = metadata;
    if !ENCODINGS.contains(&encoding.as_str()) {
        let log = format!("unsupported encoding format {encoding}");
        return Err(error(18, &log));
    }
    if tx_type != TX_TYPE {
        let log = format!("unsupported transaction type {tx_type}");
        return Err(error(2, &log));
    }
    let expected_host = host_connection(ctx, hop)?;
    for (expected, got) in [(hop, controller), (&expected_host, host)] {
        if got != expected {
            return Err(connection_errors::invalid_connection(format!(
                "expected {expected}, got {got}"
            )));
        }
    }
    if address.len() > MAX_ADDRESS || !address.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(error(13, "address must be alphanumeric and not too long"));
    }
    if version != VERSION {
        let log = format!("expected {VERSION}, got {version}");
        return Err(error(12, &log));
    }
    Ok(())
}

/// Checks that a new channel for an account is like the closed one before it.
fn reopen(
    ctx: &mut Context<'_>,
    port: &str,
    id: &str,
    ordering: i32,
    metadata: &Metadata,
) -> Result<()> {
    let missing = || go_panic(format!("active channel {id} does not exist"));
    let previous = channel::get_channel(ctx, port, id)?.ok_or_else(missing)?;
    if previous.state() != State::Closed {
        return Err(already_active(id, port));
    }
    if previous.ordering != ordering {
        return Err(channel_errors::invalid_channel_ordering(
            "order cannot change when reopening a channel",
        ));
    }
    // `GetAppVersion` reads it again.
    let version = channel::get_channel(ctx, port, id)?
        .ok_or_else(missing)?
        .version;
    let mut before: Metadata = serde_json::from_str(&version)
        .map_err(|_| unsupported("the version of a closed interchain account"))?;
    before.address.clone_from(&metadata.address);
    if before != *metadata {
        return Err(error(
            12,
            "previous active channel metadata does not match provided version",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

    use celestia_proto::Any;
    use celestia_proto::ibc::core::client::v1::{Height, Params as ClientParams};
    use celestia_proto::ibc::core::connection::v1::{Counterparty as Peer, Version};
    use celestia_proto::ibc::lightclients::tendermint::v1::{ClientState, ConsensusState};
    use protobuf_wkt::{Duration, Timestamp};
    use sdk::store::{Kind, MultiStore};
    use sdk::{ExecMode, Header};
    use x_ibc::client;

    use super::*;

    const CLIENT: &str = "07-tendermint-7";
    const HOP: &str = "connection-1103";
    /// Of block 34470636.
    const OWNER: &str = "cosmos1mxxekeeeln5ptl604tq6rr6v60lk5c0uq4c83t";
    const AGREED: &str = concat!(
        r#"{"version":"ics27-1","controller_connection_id":"connection-1103","#,
        r#""host_connection_id":"connection-0","address":"","encoding":"proto3","#,
        r#""tx_type":"sdk_multi_msg"}"#
    );

    fn at(seconds: i64) -> Timestamp {
        Timestamp { seconds, nanos: 0 }
    }

    /// A chain with a connection, whose next channel is `channel-1949`.
    fn with_connection(check: impl FnOnce(&mut Context<'_>)) {
        crate::configure_shared_crates().unwrap();
        let mut stores = MultiStore::new();
        for store in [STORE, x_ibc::STORE_KEY] {
            stores.mount(store, Kind::Iavl).unwrap();
        }
        let header = Header {
            height: 10,
            time: at(100),
            ..Header::default()
        };
        let ctx = &mut Context::new(&mut stores, header, ExecMode::Finalize);
        let height = Height {
            revision_number: 0,
            revision_height: 5,
        };
        let period = |seconds| Some(Duration { seconds, nanos: 0 });
        let state = ClientState {
            chain_id: "other".into(),
            trusting_period: period(50),
            unbonding_period: period(60),
            max_clock_drift: period(1),
            frozen_height: Some(Height::default()),
            latest_height: Some(height),
            ..ClientState::default()
        };
        let consensus = ConsensusState {
            timestamp: Some(at(90)),
            ..ConsensusState::default()
        };
        let allowed = ClientParams {
            allowed_clients: vec!["07-tendermint".into()],
        };
        client::set_params(ctx, &allowed).unwrap();
        client::set_client_state(ctx, CLIENT, &Any::pack(&state)).unwrap();
        client::set_client_consensus_state(ctx, CLIENT, &height, &Any::pack(&consensus)).unwrap();
        let connection = ConnectionEnd {
            client_id: CLIENT.into(),
            versions: vec![Version {
                identifier: "1".into(),
                features: vec!["ORDER_ORDERED".into(), "ORDER_UNORDERED".into()],
            }],
            counterparty: Some(Peer {
                connection_id: "connection-0".into(),
                ..Peer::default()
            }),
            ..ConnectionEnd::default()
        };
        connection::set_connection(ctx, HOP, &connection).unwrap();
        channel::set_next_channel_sequence(ctx, 1949).unwrap();
        set_enabled(ctx, true);
        ctx.events.take();
        check(ctx);
    }

    fn set_enabled(ctx: &mut Context<'_>, controller_enabled: bool) {
        let params = Params { controller_enabled };
        ctx.set(STORE, PARAMS.to_vec(), params.encode_to_vec())
            .unwrap();
    }

    fn message(version: &str) -> MsgRegisterInterchainAccount {
        MsgRegisterInterchainAccount {
            owner: OWNER.into(),
            connection_id: HOP.into(),
            version: version.into(),
            ordering: Order::Unordered as i32,
        }
    }

    /// The closed or open channel that an owner had before.
    fn set_previous(ctx: &mut Context<'_>, state: State) {
        let port = format!("{PORT_PREFIX}{OWNER}");
        register(ctx, &message("")).unwrap();
        let mut previous = channel::get_channel(ctx, &port, "channel-1949")
            .unwrap()
            .unwrap();
        previous.set_state(state);
        previous.version = AGREED.replace(r#""address":"""#, r#""address":"other1abc""#);
        channel::set_channel(ctx, &port, "channel-1949", &previous).unwrap();
        ctx.set(
            STORE,
            key("activeChannel", &port, HOP),
            b"channel-1949".to_vec(),
        )
        .unwrap();
    }

    #[test]
    fn opens_a_channel_as_mainnet_did() {
        with_connection(|ctx| {
            let response = register(ctx, &message("")).unwrap();
            let port = format!("{PORT_PREFIX}{OWNER}");
            assert_eq!(response.channel_id, "channel-1949");
            assert_eq!(response.port_id, port);
            let events = ctx.events.take();
            let attributes: Vec<_> = events[0]
                .attributes
                .iter()
                .map(|a| (a.key.as_str(), a.value.as_str()))
                .collect();
            assert_eq!(events[0].r#type, "channel_open_init");
            assert_eq!(
                attributes,
                [
                    ("port_id", port.as_str()),
                    ("channel_id", "channel-1949"),
                    ("counterparty_port_id", "icahost"),
                    ("connection_id", HOP),
                    ("version", AGREED),
                ]
            );
            assert_eq!(events[1].r#type, "message");
            assert_eq!(events.len(), 2);
            let opened = channel::get_channel(ctx, &port, "channel-1949").unwrap();
            assert_eq!(opened.unwrap().state(), State::Init);
            let next = register(ctx, &message(AGREED)).unwrap();
            assert_eq!(next.channel_id, "channel-1950");
        });
    }

    #[test]
    fn rejects_versions_that_do_not_fit() {
        for (from, to, codespace, code) in [
            ("ics27-1", "ics27-2", "interchainaccounts", 12),
            (r#""proto3""#, r#""amino""#, "interchainaccounts", 18),
            ("sdk_multi_msg", "other", "interchainaccounts", 2),
            (
                r#""address":"""#,
                r#""address":"a b""#,
                "interchainaccounts",
                13,
            ),
            ("connection-0", "connection-1", "connection", 8),
        ] {
            with_connection(|ctx| {
                let version = AGREED.replace(from, to);
                let error = register(ctx, &message(&version)).unwrap_err();
                assert_eq!((error.codespace, error.code), (codespace, code), "{to}");
            });
        }
        with_connection(|ctx| {
            set_enabled(ctx, false);
            let error = register(ctx, &message("")).unwrap_err();
            assert_eq!((error.codespace, error.code), ("icacontroller", 2));
        });
    }

    #[test]
    fn only_a_closed_channel_can_be_replaced() {
        with_connection(|ctx| {
            set_previous(ctx, State::Closed);
            let response = register(ctx, &message("")).unwrap();
            assert_eq!(response.channel_id, "channel-1950");
            let mut ordered = message("");
            ordered.set_ordering(Order::Ordered);
            let error = register(ctx, &ordered).unwrap_err();
            assert_eq!((error.codespace, error.code), ("channel", 6));
            let encoding = AGREED.replace(r#""proto3""#, r#""proto3json""#);
            let error = register(ctx, &message(&encoding)).unwrap_err();
            assert_eq!((error.codespace, error.code), ("interchainaccounts", 12));
        });
        for state in [State::Open, State::Init] {
            with_connection(|ctx| {
                set_previous(ctx, state);
                let error = register(ctx, &message("")).unwrap_err();
                assert_eq!((error.codespace, error.code), ("interchainaccounts", 10));
            });
        }
    }

    #[test]
    fn checks_the_message() {
        validate_register(&message("")).unwrap();
        let mut unordered = message("");
        unordered.ordering = 0;
        assert_eq!(validate_register(&unordered).unwrap_err().code, 6);
        let mut owner = message("");
        owner.owner = " ".into();
        assert_eq!(validate_register(&owner).unwrap_err().code, 5);
        let mut connection = message("");
        connection.connection_id = "a/b".into();
        assert!(validate_register(&connection).is_err());
    }
}
