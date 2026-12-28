//! Repeats messages that Gaia v29.2.1 ran in a test, one after the other, for
//! those that mainnet has hardly any of. The files in `testdata` have them.
#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

use std::collections::BTreeSet;

use celestia_core_proto::abci::{ExecTxResult, Misbehavior};
use celestia_core_proto::tendermint::types::EvidenceParams;
use celestia_proto::Any;
use cosmwasm_std::Binary;
use grpc_query::QueryError;
use kvstore::GasMeter;
use kvstore::unwind::{self, Unwind};
use prost::Message;
use protobuf_wkt::{Duration, Timestamp};
use sdk::router::MsgRouter;
use sdk::store::{Kind, MultiStore};
use sdk::{Context, ExecMode, Header, SdkError};
use serde::Deserialize;
use x_upgrade::NodeState;

use crate::SHARED_MODULE_RULES;
use crate::handshake::tests::{EmittedEvent, take_events};
use crate::router::Router;
use crate::tx::{self, BlockGas};
use crate::wasm::{AT_THE_LIMIT, Contracts, settle_out_of_gas};

#[derive(Deserialize)]
struct Fixtures {
    state: Vec<Entry>,
    cases: Vec<Case>,
}

/// Without a value if it was deleted.
#[derive(Deserialize)]
struct Entry {
    store: String,
    key: Binary,
    value: Option<Binary>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    r#type: String,
    value: Binary,
    error: Option<(String, u32, String)>,
    gas: u64,
    events: Vec<EmittedEvent>,
    #[serde(deserialize_with = "or_none")]
    changes: Vec<Entry>,
    /// What changes in the state first.
    #[serde(default)]
    before: Vec<Entry>,
    /// Whether the state goes back to the start afterwards.
    #[serde(default)]
    reset: bool,
    /// The gas that the message has, if there is a limit.
    #[serde(default)]
    limit: u64,
    #[serde(default)]
    limits: Vec<Limited>,
    /// The gas limit of a transaction.
    #[serde(default)]
    wanted: u64,
    /// The answer to queries.
    data: Option<Binary>,
}

/// The part of `RequestFinalizeBlock` that x/evidence reads.
#[derive(Clone, PartialEq, Message)]
struct BlockWithEvidence {
    #[prost(message, repeated, tag = "3")]
    misbehavior: Vec<Misbehavior>,
}

/// How the message fails with less gas than it takes.
#[derive(Deserialize)]
struct Limited {
    limit: u64,
    error: Option<(String, u32, String)>,
    gas: u64,
}

/// Go writes an empty list as `null`.
fn or_none<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Vec<Entry>, D::Error> {
    Option::deserialize(from).map(Option::unwrap_or_default)
}

const STORES: [&str; 23] = [
    "acc",
    "bank",
    "consensus",
    "ibc",
    "transfer",
    "icahost",
    "icacontroller",
    "tokenfactory",
    "liquid",
    "ratelimit",
    "distribution",
    "staking",
    "slashing",
    "authz",
    "feegrant",
    "gov",
    "mint",
    "upgrade",
    "evidence",
    "feemarket",
    "08-wasm",
    "packetfowardmiddleware",
    "wasm",
];

/// Go's JSON has U+FFFD for each byte of a text that is not UTF-8.
fn as_json_has_it(text: &str) -> String {
    let mut out = String::new();
    for chunk in gostr::to_go_bytes(text).utf8_chunks() {
        out.push_str(chunk.valid());
        out.extend(chunk.invalid().iter().map(|_| char::REPLACEMENT_CHARACTER));
    }
    out
}

/// Go's text for a proof of the wrong kind ends with where that is in memory.
fn without_address(text: &str) -> String {
    let Some((start, rest)) = text.split_once("got: int at index &{") else {
        return text.to_owned();
    };
    let end = rest.trim_start_matches(|c: char| c.is_ascii_digit() || c == '}');
    format!("{start}got: int at index{end}")
}

type State = Vec<(&'static str, Vec<u8>, Vec<u8>)>;

fn state(ctx: &mut Context<'_>) -> State {
    let mut all = vec![];
    for store in STORES {
        let entries = ctx.iterator(store, None, None).unwrap().into_items();
        all.extend(entries.unwrap().into_iter().map(|(k, v)| (store, k, v)));
    }
    all
}

fn is_query(kind: &str) -> bool {
    kind.contains(".Query/")
}

/// Runs a message like a transaction does, without a limit if it is zero. Also
/// returns the gas that this takes.
fn run(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    router: &Router<'_>,
    message: &Any,
    limit: u64,
) -> (sdk::Result<Vec<u8>>, u64) {
    ctx.gas = match limit {
        0 => GasMeter::infinite(),
        limit => GasMeter::new(limit),
    };
    let (result, unwound) = unwind::scope(|| match message.type_url.as_str() {
        "BeginBlock" => crate::ibc::clients::begin_block(ctx).map(|()| vec![]),
        "Evidence" => {
            let block = BlockWithEvidence::decode(&*message.value).unwrap();
            ctx.misbehavior = block.misbehavior;
            ctx.consensus_params.evidence = Some(EvidenceParams {
                max_age_num_blocks: 50,
                max_age_duration: Some(Duration {
                    seconds: 1000,
                    nanos: 0,
                }),
                max_bytes: 0,
            });
            crate::evidence::begin_block(ctx).map(|()| vec![])
        }
        "Proposals" => x_gov::end_block(ctx, router).map(|()| vec![]),
        "Upgrade" => {
            let node = &mut NodeState {
                downgrade_verified: message.value.is_empty(),
                ..NodeState::default()
            };
            crate::upgrade::pre_block(ctx, node).map(|()| vec![])
        }
        "FeeMarket" => crate::feemarket::end_block(ctx).map(|()| vec![]),
        path if is_query(path) => crate::query::answer(ctx, contracts, path, &message.value)
            .unwrap_or_else(|| Err(QueryError::Plain("not implemented".into())))
            .map_err(crate::query::to_sdk),
        _ => router.handle(ctx, message).map(|answer| answer.value),
    });
    let result = match (unwound, result) {
        (Some(Unwind::OutOfGas), _) => {
            let location = settle_out_of_gas(&mut ctx.gas).0;
            Err(SdkError::new("sdk", 11, location))
        }
        (Some(Unwind::Panic(log)), Err(e)) if e.is_panic() && e.log.contains(&log) => Err(e),
        (Some(Unwind::Panic(log)), _) if is_query(&message.type_url) => {
            Err(QueryError::Panic(log).to_sdk())
        }
        (Some(Unwind::Panic(log)), _) => Err(SdkError::new("undefined", 111_222, log)),
        (None, result) => result,
    };
    let gas = ctx.gas.consumed();
    ctx.gas = GasMeter::infinite();
    (result, gas)
}

/// Fails if a message has another result here than in Go. They run at a time
/// in seconds.
pub(crate) fn repeat(fixtures: &str, seconds: i64) {
    crate::configure_shared_crates().unwrap();
    crate::install_staking_hooks();
    sdk::version::set_app_version(SHARED_MODULE_RULES);
    let fixtures: Fixtures = serde_json::from_str(fixtures).unwrap();
    let mut stores = MultiStore::new();
    for store in STORES {
        stores.mount(store, Kind::Iavl).unwrap();
    }
    let header = Header {
        chain_id: "gaia-app".to_owned(),
        height: 100,
        time: Timestamp { seconds, nanos: 0 },
        next_validators_hash: vec![7; 32],
        ..Header::default()
    };
    let ctx = &mut Context::new(&mut stores, header, ExecMode::Finalize);
    let apply = |ctx: &mut Context<'_>, entry: &Entry| match &entry.value {
        Some(value) => ctx.set(&entry.store, entry.key.to_vec(), value.to_vec()),
        None => ctx.delete(&entry.store, &entry.key),
    };
    for entry in &fixtures.state {
        apply(ctx, entry).unwrap();
    }
    let start = state(ctx);
    let dir = tempfile::tempdir().unwrap();
    let contracts = Contracts::new(dir.path().to_owned());
    let router = &Router::new(&contracts, None, 0);
    let mut differences = vec![];
    for case in &fixtures.cases {
        for entry in &case.before {
            apply(ctx, entry).unwrap();
        }
        let before = state(ctx);
        let message = Any {
            type_url: case.r#type.clone(),
            value: case.value.to_vec(),
        };
        for limited in &case.limits {
            let branch = ctx.branch();
            let depth = ctx.multistore().depth();
            let (result, gas) = run(ctx, &contracts, router, &message, limited.limit);
            while ctx.multistore().depth() > depth {
                ctx.multistore().discard_branch();
            }
            ctx.discard(branch);
            take_events(ctx);
            let error = result
                .err()
                .map(|e| (e.codespace.to_string(), e.code, as_json_has_it(&e.log)));
            // At the limit, Go has several names for the location. They are only
            // in the log, which is not part of the results' hash.
            let expected = limited.error.clone().map(|(codespace, code, log)| {
                let is_at_the_limit = log == "Wasmer function execution"
                    || log.contains(" callback out of gas; commitGasLimit: ");
                let log = if code == 11 && is_at_the_limit {
                    AT_THE_LIMIT.into()
                } else {
                    log
                };
                (codespace, code, log)
            });
            if (&error, gas) != (&expected, limited.gas) {
                differences.push(format!(
                    "{} with {} gas: {error:?} with gas {gas} instead of {:?} with {}",
                    case.name, limited.limit, limited.error, limited.gas
                ));
            }
        }
        let (result, mut gas) = run(ctx, &contracts, router, &message, case.limit);
        let kind = &*case.r#type;
        if ["Evidence", "FeeMarket", "Proposals", "Upgrade"].contains(&kind) || is_query(kind) {
            // There is no limit or record of it in queries and when a block
            // begins or ends, and Go reads some values more often.
            gas = case.gas;
        }
        let mut events = take_events(ctx);
        for (_, attributes) in &mut events {
            for (_, value) in attributes {
                *value = as_json_has_it(value);
            }
        }
        if is_query(kind) {
            // What it stores is only for itself.
            for (store, key, _) in state(ctx) {
                ctx.delete(store, &key).unwrap();
            }
            for (store, key, value) in &before {
                ctx.set(store, key.clone(), value.clone()).unwrap();
            }
        }
        let after = state(ctx);
        let old: BTreeSet<_> = before.iter().collect();
        let new: BTreeSet<_> = after.iter().collect();
        for (store, key, _) in new.difference(&old) {
            ctx.delete(store, key).unwrap();
        }
        for (store, key, value) in old.difference(&new) {
            ctx.set(store, key.clone(), value.clone()).unwrap();
        }
        for entry in &case.changes {
            apply(ctx, entry).unwrap();
        }
        let expected = state(ctx);
        let data = result.as_ref().ok().cloned();
        let error = result
            .err()
            .map(|e| (e.codespace.to_string(), e.code, as_json_has_it(&e.log)));
        let is_same = match (&error, &case.error) {
            // What a failed message stored is dropped with its transaction.
            (Some(ours), Some(gos)) => {
                (&ours.0, ours.1, &*ours.2) == (&gos.0, gos.1, &*without_address(&gos.2))
            }
            (ours, gos) => ours == gos && after == expected,
        };
        if !is_same {
            let expected: BTreeSet<_> = expected.iter().collect();
            let other = new.difference(&expected);
            let other: Vec<String> = other
                .map(|(store, key, value)| {
                    format!("{store} {}: {}", hex::encode(key), hex::encode(value))
                })
                .collect();
            differences.push(format!(
                "{}: {error:?} instead of {:?}, stored otherwise: {other:?}",
                case.name, case.error
            ));
        } else if case.error.is_none() && (events != case.events || gas != case.gas) {
            differences.push(format!(
                "{}: {events:?} with gas {gas} instead of {:?} with {}",
                case.name, case.events, case.gas
            ));
        }
        let is_query = is_query(&case.r#type) || case.r#type.ends_with(".MsgModuleQuerySafe");
        if is_query
            && data.as_deref().unwrap_or_default() != case.data.as_deref().unwrap_or_default()
        {
            differences.push(format!(
                "{}: answered {} instead of {}",
                case.name,
                hex::encode(data.unwrap_or_default()),
                hex::encode(case.data.clone().unwrap_or_default())
            ));
        }
        // Go's gas is not recorded if it panics without a limit.
        let is_recorded = is_query && case.gas != 0 || case.limit != 0;
        if is_recorded && case.error.is_some() && gas != case.gas {
            differences.push(format!(
                "{}: failed with gas {gas} instead of {}",
                case.name, case.gas
            ));
        }
        if let Some(what) = crate::UNSUPPORTED.take() {
            differences.push(format!("{}: stopped at {what}", case.name));
        }
        if case.reset {
            for (store, key, _) in state(ctx) {
                ctx.delete(store, &key).unwrap();
            }
            for (store, key, value) in &start {
                ctx.set(store, key.clone(), value.clone()).unwrap();
            }
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

/// Fails if a whole transaction has another result here than in Go, in a block
/// or when it is checked for the mempool.
pub(crate) fn repeat_transactions(fixtures: &str) {
    crate::configure_shared_crates().unwrap();
    crate::install_staking_hooks();
    sdk::version::set_app_version(SHARED_MODULE_RULES);
    let fixtures: Fixtures = serde_json::from_str(fixtures).unwrap();
    let mut stores = MultiStore::new();
    for store in STORES {
        stores.mount(store, Kind::Iavl).unwrap();
    }
    let header = Header {
        chain_id: "gaia-app".to_owned(),
        height: 2,
        time: Timestamp {
            seconds: 1_700_000_000,
            nanos: 0,
        },
        next_validators_hash: vec![7; 32],
        proposer_address: vec![9; 20],
        ..Header::default()
    };
    let ctx = &mut Context::new(&mut stores, header, ExecMode::Finalize);
    let apply = |ctx: &mut Context<'_>, entry: &Entry| match &entry.value {
        Some(value) => ctx.set(&entry.store, entry.key.to_vec(), value.to_vec()),
        None => ctx.delete(&entry.store, &entry.key),
    };
    let set_all = |ctx: &mut Context<'_>, all: &State| {
        for (store, key, _) in state(ctx) {
            ctx.delete(store, &key).unwrap();
        }
        for (store, key, value) in all {
            ctx.set(store, key.clone(), value.clone()).unwrap();
        }
    };
    for entry in &fixtures.state {
        apply(ctx, entry).unwrap();
    }
    ctx.consensus_params = x_consensus::get_params(ctx).unwrap().unwrap();
    let max_gas = ctx.consensus_params.block.as_ref().unwrap().max_gas;
    let start = state(ctx);
    let dir = tempfile::tempdir().unwrap();
    let contracts = Contracts::new(dir.path().to_owned());
    let mut differences = vec![];
    for case in &fixtures.cases {
        for entry in &case.before {
            apply(ctx, entry).unwrap();
        }
        let before = state(ctx);
        ctx.consensus_params = x_consensus::get_params(ctx).unwrap().unwrap();
        ctx.mode = match &*case.r#type {
            "Check" => ExecMode::Check,
            "Recheck" => ExecMode::ReCheck,
            "Simulate" => ExecMode::Simulate,
            _ => ExecMode::Finalize,
        };
        let result = if ctx.mode == ExecMode::Finalize {
            let block_gas = &mut BlockGas::new(max_gas);
            tx::run(ctx, &contracts, &case.value, block_gas)
        } else if ctx.mode == ExecMode::Simulate {
            tx::simulate(ctx, &contracts, &case.value)
        } else {
            let checked = tx::check(ctx, &contracts, &case.value);
            ExecTxResult {
                code: checked.code,
                codespace: checked.codespace,
                log: checked.log,
                data: checked.data,
                gas_wanted: checked.gas_wanted,
                gas_used: checked.gas_used,
                events: checked.events,
                ..ExecTxResult::default()
            }
        };
        let after = state(ctx);
        set_all(ctx, &before);
        for entry in &case.changes {
            apply(ctx, entry).unwrap();
        }
        let expected = state(ctx);
        let error = (result.code != 0)
            .then(|| (result.codespace, result.code, as_json_has_it(&result.log)));
        let is_same = match (&error, &case.error) {
            // A panic, whose text no other node sees.
            (Some(ours), Some(gos)) if gos.1 == 111_222 => ours.1 == gos.1,
            (ours, gos) => ours == gos,
        };
        let name = &case.name;
        if let Some(what) = crate::UNSUPPORTED.take() {
            differences.push(format!("{name}: stopped at {what}"));
        } else if !is_same {
            differences.push(format!("{name}: {error:?}\n   instead of {:?}", case.error));
        } else if (result.gas_used, result.gas_wanted)
            != (case.gas.cast_signed(), case.wanted.cast_signed())
        {
            differences.push(format!(
                "{name}: gas {} of {} instead of {} of {}",
                result.gas_used, result.gas_wanted, case.gas, case.wanted
            ));
        } else if after != expected {
            let show = |ours: &State, other: &State| {
                let entries = ours.iter().filter(|entry| !other.contains(entry));
                let texts = entries.map(|(store, key, value)| {
                    format!("{store} {}: {}", hex::encode(key), hex::encode(value))
                });
                texts.collect::<Vec<_>>()
            };
            differences.push(format!(
                "{name}: stored {:?}\n   instead of {:?}",
                show(&after, &expected),
                show(&expected, &after)
            ));
        } else if case.error.is_none() || ctx.mode != ExecMode::Finalize {
            let events = result.events.into_iter().map(|event| {
                let attributes = event.attributes.into_iter();
                (event.r#type, attributes.map(|a| (a.key, a.value)).collect())
            });
            let events: Vec<EmittedEvent> = events.collect();
            if events != case.events || *result.data != *case.data.as_deref().unwrap_or_default() {
                differences.push(format!(
                    "{name}: {events:?}\n   instead of {:?}",
                    case.events
                ));
            }
        }
        if case.reset {
            set_all(ctx, &start);
        }
    }
    let count = differences.len();
    differences.truncate(60);
    assert!(count == 0, "{count}:\n{}", differences.join("\n"));
}
