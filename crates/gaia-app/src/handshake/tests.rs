//! Repeats handshakes of mainnet, with their proofs. They are from before the
//! blocks that are replayed.
#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

use celestia_proto::cosmos::auth::v1beta1::BaseAccount;
use celestia_proto::ibc::applications::interchain_accounts::controller::v1::Params as Controller;
use celestia_proto::ibc::applications::interchain_accounts::host::v1::Params as Host;
use celestia_proto::ibc::applications::interchain_accounts::v1::InterchainAccount;
use celestia_proto::ibc::core::channel::v1::{Order, Packet};
use celestia_proto::ibc::core::client::v1::Params;
use celestia_proto::ibc::core::commitment::v1::MerkleRoot;
use celestia_proto::ibc::core::connection::v1::Params as ConnectionParams;
use celestia_proto::ibc::lightclients::tendermint::v1::{
    ClientState as TendermintState, ConsensusState,
};
use cosmwasm_std::Binary;
use protobuf_wkt::Timestamp;
use sdk::router::MsgRouter;
use sdk::store::{Kind, MultiStore};
use sdk::{ExecMode, Header};
use serde::Deserialize;

use super::*;
use crate::wasm::Contracts;

const QUASAR: &str = "icacontroller-quad1cezzlkw2wjlna275uthww3xg8pgt73acklfq4m";
const QUASAR_HOP: &str = "connection-1280";
const SIGNER: &str = "cosmos13pxn9n3qw79e03844rdadagmg0nshmwf7qvuye";

/// The other chain's block that a proof is from.
#[derive(Deserialize)]
struct Consensus {
    id: String,
    height: [u64; 2],
    root: String,
    time: [i64; 2],
}

/// The type and attributes.
pub(crate) type EmittedEvent = (String, Vec<(String, String)>);

/// What was emitted since the last time.
pub(crate) fn take_events(ctx: &mut Context<'_>) -> Vec<EmittedEvent> {
    let events = ctx.events.take().into_iter().map(|event| {
        let attributes = event.attributes.into_iter().map(|a| (a.key, a.value));
        (event.r#type, attributes.collect())
    });
    events.collect()
}

/// A message of mainnet.
#[derive(Deserialize)]
pub(crate) struct Step {
    height: i64,
    time: [i64; 2],
    client: Option<Consensus>,
    r#type: String,
    value: Binary,
    /// What was stored, if other steps do not store it.
    before: Vec<(String, String, Binary)>,
    /// The first ones that it emitted.
    events: Vec<EmittedEvent>,
}

impl Step {
    pub(crate) fn message(&self) -> Any {
        Any {
            type_url: self.r#type.clone(),
            value: self.value.to_vec(),
        }
    }
}

fn steps() -> Vec<Step> {
    serde_json::from_str(include_str!("../../testdata/handshakes.json")).unwrap()
}

fn step(height: i64) -> Step {
    let found = steps().into_iter().find(|step| step.height == height);
    found.unwrap()
}

fn timestamp([seconds, nanos]: [i64; 2]) -> Timestamp {
    let nanos = i32::try_from(nanos).unwrap();
    Timestamp { seconds, nanos }
}

/// The standard proof specs and periods, from a client of mainnet.
fn client_of_mainnet() -> TendermintState {
    let message = MsgCreateClient::decode(&*step(34_269_092).value).unwrap();
    TendermintState::decode(&*message.client_state.unwrap().value).unwrap()
}

fn x_bank_params() -> celestia_proto::cosmos::bank::v1beta1::Params {
    celestia_proto::cosmos::bank::v1beta1::Params {
        default_send_enabled: true,
        ..Default::default()
    }
}

pub(crate) fn with_chain(run: impl FnOnce(&mut Context<'_>, &Router<'_>)) {
    crate::configure_shared_crates().unwrap();
    sdk::version::set_app_version(12);
    let mut stores = MultiStore::new();
    for store in [STORE, "acc", "bank", "icahost", "icacontroller", "transfer"] {
        stores.mount(store, Kind::Iavl).unwrap();
    }
    let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
    let allowed_clients = vec![ibc::TENDERMINT.into()];
    client::set_params(ctx, &Params { allowed_clients }).unwrap();
    let params = ConnectionParams {
        max_expected_time_per_block: 30_000_000_000,
    };
    connection::set_params(ctx, &params).unwrap();
    client::set_next_client_sequence(ctx, 1526).unwrap();
    connection::set_next_connection_sequence(ctx, 1319).unwrap();
    channel::set_next_channel_sequence(ctx, 1946).unwrap();
    x_transfer::set_port(ctx, transfer::PORT).unwrap();
    let params = Host {
        host_enabled: true,
        allow_messages: vec!["*".into()],
    };
    x_icahost::set_params(ctx, &params).unwrap();
    let params = Controller {
        controller_enabled: true,
    };
    ctx.set("icacontroller", b"params".to_vec(), params.encode_to_vec())
        .unwrap();
    let params = x_bank_params();
    x_bank::set_params(ctx, params).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let contracts = Contracts::new(dir.path().to_owned());
    run(ctx, &Router::new(&contracts, Some(0), 0));
    assert!(crate::UNSUPPORTED.take().is_none());
}

/// Prepares the state for a step's message.
pub(crate) fn prepare(ctx: &mut Context<'_>, step: &Step) {
    ctx.header.chain_id = "cosmoshub-4".into();
    ctx.header.height = step.height;
    ctx.header.time = timestamp(step.time);
    for (store, key, value) in &step.before {
        ctx.set(store, key.as_bytes().to_vec(), value.to_vec())
            .unwrap();
    }
    if let Some(consensus) = &step.client {
        let [revision_number, revision_height] = consensus.height;
        let height = Height {
            revision_number,
            revision_height,
        };
        let state = TendermintState {
            latest_height: Some(height),
            ..client_of_mainnet()
        };
        tm::set_client_state(ctx, &consensus.id, &state).unwrap();
        let state = ConsensusState {
            timestamp: Some(timestamp(consensus.time)),
            root: Some(MerkleRoot {
                hash: hex::decode(&consensus.root).unwrap(),
            }),
            next_validators_hash: vec![1; 32],
        };
        tm::set_consensus_state(ctx, &consensus.id, &state, &height).unwrap();
        tm::set_consensus_metadata(ctx, &consensus.id, &height).unwrap();
    }
    ctx.events.take();
}

/// Runs a step's message and compares its events with mainnet's.
pub(crate) fn repeat(ctx: &mut Context<'_>, router: &Router<'_>, step: &Step) -> Any {
    prepare(ctx, step);
    let response = router.handle(ctx, &step.message()).unwrap();
    let events = take_events(ctx);
    assert_eq!(events[..step.events.len()], step.events);
    response
}

pub(crate) fn code_of(result: Result<Any>) -> (String, u32) {
    let error = result.unwrap_err();
    (error.codespace.to_string(), error.code)
}

#[test]
fn opens_a_channel_on_a_new_connection_as_mainnet_did() {
    with_chain(|ctx, router| {
        let steps: Vec<_> = steps()
            .into_iter()
            .filter(|s| s.height > 34_000_000)
            .collect();
        let responses: Vec<_> = steps.iter().map(|step| repeat(ctx, router, step)).collect();
        let created = MsgCreateClientResponse::decode(&*responses[0].value).unwrap();
        assert_eq!(created.client_id, "07-tendermint-1526");
        let creator = ctx.get(STORE, b"clients/07-tendermint-1526/creator");
        assert!(creator.unwrap().is_some());
        let opened = MsgChannelOpenTryResponse::decode(&*responses[3].value).unwrap();
        assert_eq!(opened.channel_id, "channel-1946");
        assert_eq!(opened.version, transfer::VERSION);

        let connection = get_connection(ctx, "connection-1319").unwrap();
        assert_eq!(connection.state(), ConnectionState::Open);
        let paths = connection::get_client_connection_paths(ctx, "07-tendermint-1526");
        assert_eq!(paths.unwrap().unwrap(), ["connection-1319"]);
        let channel = get_channel(ctx, transfer::PORT, "channel-1946").unwrap();
        assert_eq!(channel.state(), State::Open);
        // They are open already.
        for step in [&steps[2], &steps[4]] {
            assert!(router.handle(ctx, &step.message()).is_err());
        }
    });
}

#[test]
fn verifies_what_the_other_chain_has() {
    with_chain(|ctx, router| {
        let steps = steps();
        let find = |height| steps.iter().find(|step| step.height == height).unwrap();
        repeat(ctx, router, find(34_269_092));
        let step = find(34_269_097);
        prepare(ctx, step);
        let mut message = MsgConnectionOpenTry::decode(&*step.value).unwrap();
        message.delay_period += 1;
        let branch = ctx.branch();
        let error = code_of(router.handle(ctx, &Any::pack(&message)));
        ctx.discard(branch);
        assert_eq!(error, ("commitment".to_owned(), 2));
        repeat(ctx, router, step);
        repeat(ctx, router, find(34_269_102));

        let step = find(34_269_104);
        prepare(ctx, step);
        let mut message = MsgChannelOpenTry::decode(&*step.value).unwrap();
        message.counterparty_version = "ics20-2".into();
        let error = code_of(router.handle(ctx, &Any::pack(&message)));
        assert_eq!(error, ("commitment".to_owned(), 2));
    });
}

/// Creates the account that the other chain already had.
fn create_account(ctx: &mut Context<'_>, address: &str) {
    let account = x_auth::Account::Interchain(InterchainAccount {
        base_account: Some(BaseAccount {
            address: address.to_owned(),
            ..BaseAccount::default()
        }),
        account_owner: QUASAR.to_owned(),
    });
    x_auth::set_account(ctx, &account).unwrap();
}

#[test]
fn replaces_an_interchain_account_s_channel_as_mainnet_did() {
    with_chain(|ctx, router| {
        let close = step(32_786_477);
        x_icahost::set_active_channel_id(ctx, QUASAR_HOP, QUASAR, "channel-1911").unwrap();
        let address = close.before.last().unwrap().2.to_vec();
        create_account(ctx, &String::from_utf8(address).unwrap());
        channel::set_next_channel_sequence(ctx, 1928).unwrap();

        // The old channel is still open.
        let open = step(32_794_123);
        prepare(ctx, &close);
        prepare(ctx, &open);
        let error = code_of(router.handle(ctx, &open.message()));
        assert_eq!(error, ("interchainaccounts".to_owned(), 10));

        repeat(ctx, router, &close);
        channel::set_next_channel_sequence(ctx, 1928).unwrap();
        repeat(ctx, router, &open);
        // Its version has the address of the account.
        let confirm = Step {
            before: vec![],
            ..step(32_794_130)
        };
        repeat(ctx, router, &confirm);
        let active = x_icahost::get_active_channel_id(ctx, QUASAR_HOP, QUASAR).unwrap();
        assert_eq!(active.unwrap(), "channel-1928");
    });
}

#[test]
fn learns_an_interchain_account_s_address_as_mainnet_did() {
    with_chain(|ctx, router| {
        let step = step(33_507_862);
        repeat(ctx, router, &step);
        let message = MsgChannelOpenAck::decode(&*step.value).unwrap();
        let key = |prefix| format!("{prefix}/{}/connection-790", message.port_id);
        let mut get = |prefix| {
            let value = ctx.get("icacontroller", key(prefix).as_bytes()).unwrap();
            String::from_utf8(value.unwrap()).unwrap()
        };
        assert_eq!(get("activeChannel"), "channel-1940");
        let address = get("owner");
        assert!(!address.is_empty() && message.counterparty_version.contains(&address));
    });
}

/// A connection that is open, of the client of the last steps.
fn open_connection(ctx: &mut Context<'_>, router: &Router<'_>) {
    for step in steps() {
        if (34_269_092..=34_269_102).contains(&step.height) {
            repeat(ctx, router, &step);
        }
    }
}

fn proposed(state: State, counterparty: (&str, &str), version: &str) -> Channel {
    Channel {
        state: state.into(),
        ordering: Order::Unordered.into(),
        counterparty: Some(Counterparty {
            port_id: counterparty.0.into(),
            channel_id: counterparty.1.into(),
        }),
        connection_hops: vec!["connection-1319".into()],
        version: version.into(),
        upgrade_sequence: 0,
    }
}

fn open(port: &str, channel: Channel) -> Any {
    Any::pack(&MsgChannelOpenInit {
        port_id: port.into(),
        channel: Some(channel),
        signer: SIGNER.into(),
    })
}

#[test]
fn asks_for_channels() {
    with_chain(|ctx, router| {
        open_connection(ctx, router);
        let ask = |port, other, version| open(port, proposed(State::Init, (other, ""), version));
        let response = router
            .handle(ctx, &ask("transfer", "transfer", " "))
            .unwrap();
        let response = MsgChannelOpenInitResponse::decode(&*response.value).unwrap();
        assert_eq!(response.channel_id, "channel-1946");
        assert_eq!(response.version, transfer::VERSION);
        let channel = get_channel(ctx, "transfer", "channel-1946").unwrap();
        assert_eq!(channel.state(), State::Init);

        let mut ordered = proposed(State::Init, ("transfer", ""), "");
        ordered.set_ordering(Order::Ordered);
        for (message, codespace, code) in [
            (ask("transfer", "transfer", "ics20-2"), "transfer", 2),
            (ask("transfers", "transfer", ""), "port", 4),
            (ask("other", "transfer", ""), "port", 5),
            (
                ask("icahost", "icacontroller-a", ""),
                "interchainaccounts",
                5,
            ),
            (
                ask("icacontroller", "icahost", ""),
                "interchainaccounts",
                15,
            ),
            (
                ask("icacontroller-a", "other", ""),
                "interchainaccounts",
                16,
            ),
            (open("transfer", ordered), "channel", 6),
        ] {
            let error = code_of(router.handle(ctx, &message));
            assert_eq!(error, (codespace.to_owned(), code));
        }
        let message = ask("icacontroller-a", "icahost", "");
        let response = router.handle(ctx, &message).unwrap();
        let response = MsgChannelOpenInitResponse::decode(&*response.value).unwrap();
        assert!(response.version.contains("connection-1319"));

        // Accounts cannot close channels.
        let message = Any::pack(&MsgChannelCloseInit {
            port_id: "transfer".into(),
            channel_id: "channel-1946".into(),
            signer: SIGNER.into(),
        });
        let error = code_of(router.handle(ctx, &message));
        assert_eq!(error, ("ibc".to_owned(), 8));
    });
}

#[test]
fn creates_an_interchain_account() {
    with_chain(|ctx, router| {
        open_connection(ctx, router);
        ctx.header.app_hash = vec![3; 32];
        let counterparty = Counterparty {
            port_id: "icacontroller-a".into(),
            channel_id: "channel-0".into(),
        };
        let proposal = Proposal {
            port: "icahost",
            id: "channel-1946",
            hop: "connection-1319",
            ordering: Order::Unordered.into(),
            counterparty: &counterparty,
            version: "not JSON",
        };
        let version = interchain::host::open_try(ctx, &proposal).unwrap();
        let key = x_icahost::key_owner_account("icacontroller-a", "connection-1319");
        let address = ctx.get("icahost", &key).unwrap().unwrap();
        let address = String::from_utf8(address).unwrap();
        assert!(version.contains(&format!(r#""address":"{address}""#)));
        assert!(version.contains(r#""host_connection_id":"connection-1319""#));
        let bytes = sdk::address::acc_from_bech32(&address).unwrap();
        assert_eq!(bytes.len(), 32);
        let account = x_auth::get_account(ctx, &bytes).unwrap();
        assert!(matches!(account, Some(x_auth::Account::Interchain(_))));
        // The same one is used again.
        assert_eq!(interchain::host::open_try(ctx, &proposal).unwrap(), version);

        // An account that the chain did not create is not used.
        let base = x_auth::new_account_with_address(ctx, &bytes).unwrap();
        x_auth::set_account(ctx, &base).unwrap();
        let error = interchain::host::open_try(ctx, &proposal).unwrap_err();
        assert_eq!((error.codespace, error.code), ("interchainaccounts", 19));
    });
}

#[test]
fn asks_for_connections() {
    with_chain(|ctx, router| {
        repeat(ctx, router, &step(34_269_092));
        let mut message = MsgConnectionOpenInit {
            client_id: "07-tendermint-1526".into(),
            counterparty: Some(ConnectionCounterparty {
                client_id: "07-tendermint-0".into(),
                connection_id: String::new(),
                prefix: Some(connection::commitment_prefix()),
            }),
            version: None,
            delay_period: 5,
            signer: SIGNER.into(),
        };
        router.handle(ctx, &Any::pack(&message)).unwrap();
        let events = ctx.events.take();
        assert_eq!(events[0].r#type, "connection_open_init");
        assert_eq!(events[0].attributes.len(), 3);
        let connection = get_connection(ctx, "connection-1319").unwrap();
        assert_eq!(connection.state(), ConnectionState::Init);
        assert_eq!(connection.delay_period, 5);

        // The other chain has to answer with one of the versions.
        let mut answer = MsgConnectionOpenAck {
            connection_id: "connection-1319".into(),
            counterparty_connection_id: "connection-0".into(),
            version: Some(Version {
                identifier: "2".into(),
                features: vec!["ORDER_UNORDERED".into()],
            }),
            proof_try: vec![1],
            signer: SIGNER.into(),
            ..MsgConnectionOpenAck::default()
        };
        let error = code_of(router.handle(ctx, &Any::pack(&answer)));
        assert_eq!(error, ("connection".to_owned(), 6));
        let version = answer.version.as_mut().unwrap();
        version.features = vec!["a".into(); MAX_VERSIONS + 1];
        let error = code_of(router.handle(ctx, &Any::pack(&answer)));
        assert_eq!(error, ("connection".to_owned(), 9));

        message.version = Some(Version::default());
        assert!(router.handle(ctx, &Any::pack(&message)).is_err());
        message.version = None;
        message.client_id = "07-tendermint-9".into();
        let error = code_of(router.handle(ctx, &Any::pack(&message)));
        assert_eq!(error, ("client".to_owned(), 29));
    });
}

#[test]
fn a_packet_that_is_not_pending_does_not_time_out_again() {
    with_chain(|ctx, router| {
        open_connection(ctx, router);
        let channel = proposed(State::Open, ("transfer", "channel-0"), transfer::VERSION);
        channel::set_channel(ctx, "transfer", "channel-7", &channel).unwrap();
        let packet = Packet {
            sequence: 1,
            source_port: "transfer".into(),
            source_channel: "channel-7".into(),
            destination_port: "transfer".into(),
            destination_channel: "channel-0".into(),
            data: vec![1],
            timeout_height: None,
            timeout_timestamp: 1,
        };
        let message = ibc::MsgTimeoutOnClose {
            packet: Some(packet.clone()),
            proof_unreceived: vec![1],
            proof_close: vec![1],
            proof_height: Some(Height::default()),
            next_sequence_recv: 1,
            signer: SIGNER.into(),
            counterparty_upgrade_sequence: 0,
        };
        let message = Any::pack(&message);
        let response = router.handle(ctx, &message).unwrap();
        // `NOOP`.
        assert_eq!(response.value, [8, 1]);
        assert!(ctx.events.take().is_empty());

        // The proof that the channel is closed comes first.
        let commitment = channel::commit_packet(&packet);
        channel::set_packet_commitment(ctx, "transfer", "channel-7", 1, &commitment).unwrap();
        let error = router.handle(ctx, &message).unwrap_err();
        assert!(error.log.contains("failed channel state verification"));
    });
}

#[test]
fn stops_at_other_light_clients() {
    crate::configure_shared_crates().unwrap();
    // Go fails for the first one, but cannot even read the second.
    for (kind, stops) in [
        ("", false),
        ("/ibc.lightclients.other.v1.ClientState", true),
    ] {
        let state = Any {
            type_url: kind.into(),
            ..Any::default()
        };
        let client = MsgCreateClient {
            client_state: Some(state),
            signer: x_auth::bech32(&[7; 20]).unwrap(),
            ..MsgCreateClient::default()
        };
        validate_create(&client).unwrap_err();
        assert_eq!(crate::UNSUPPORTED.take().is_some(), stops);
    }
}

#[test]
fn finds_the_module_of_a_port() {
    for (port, module) in [
        ("transfer", Module::Transfer),
        ("icahost", Module::Host),
        ("icacontroller-icahost", Module::Controller),
        ("wasm.cosmos1transfer", Module::Transfer),
        ("wasm.cosmos1", Module::Contracts),
    ] {
        assert_eq!(module_of(port).unwrap(), module);
    }
    assert!(module_of("ibc").is_err());
}

/// The embedded SDK selects Gaia's module path for printable signer errors.
#[test]
fn handshake_uses_the_gaia_address_diagnostic() {
    crate::configure_shared_crates().unwrap();
    let text = cosmos_sdk_types::address::bech32::convert_and_encode("cosmos", &[]).unwrap();
    let err = super::validate_signer(&text).unwrap_err();
    assert!(err.log.contains("addresses cannot be empty: unknown address [cosmos/cosmos-sdk@v0.53.9/types/address.go:173]"), "{}",err.log);
}
