//! Repeats messages that Gaia v29.2.1 ran in a test, one after the other.
//! Governance has sent hardly any of them on mainnet.
#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

use celestia_proto::Any;
use cosmwasm_std::Binary;
use sdk::error::recover;
use sdk::router::MsgRouter;
use sdk::store::{Kind, MultiStore};
use sdk::{ExecMode, Header};
use serde::Deserialize;

use super::*;
use crate::handshake::tests::{EmittedEvent, take_events};
use crate::router::Router;
use crate::wasm::Contracts;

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
    changes: Vec<Entry>,
}

const STORES: [&str; 10] = [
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
];

type State = Vec<(&'static str, Vec<u8>, Vec<u8>)>;

fn state(ctx: &mut Context<'_>) -> State {
    let mut all = vec![];
    for store in STORES {
        let entries = ctx.iterator(store, None, None).unwrap().into_items();
        all.extend(entries.unwrap().into_iter().map(|(k, v)| (store, k, v)));
    }
    all
}

#[test]
fn does_what_go_does() {
    crate::configure_shared_crates().unwrap();
    sdk::version::set_app_version(SHARED_MODULE_RULES);
    let fixtures = include_str!("../../testdata/governed.json");
    let fixtures: Fixtures = serde_json::from_str(fixtures).unwrap();
    let mut stores = MultiStore::new();
    for store in STORES.into_iter().chain(["08-wasm"]) {
        stores.mount(store, Kind::Iavl).unwrap();
    }
    let header = Header {
        height: 100,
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
    let dir = tempfile::tempdir().unwrap();
    let contracts = Contracts::new(dir.path().to_owned());
    let router = &Router::new(&contracts, None, 0);
    let mut differences = vec![];
    for case in &fixtures.cases {
        let before = state(ctx);
        let message = Any {
            type_url: case.r#type.clone(),
            value: case.value.to_vec(),
        };
        let gas = ctx.gas.consumed();
        let result = recover(|| router.handle(ctx, &message));
        let gas = ctx.gas.consumed() - gas;
        let events = take_events(ctx);
        let after = state(ctx);
        for (store, key, value) in &before {
            ctx.set(store, key.clone(), value.clone()).unwrap();
        }
        for (store, key, _) in &after {
            if !before.iter().any(|(s, k, _)| (s, k) == (store, key)) {
                ctx.delete(store, key).unwrap();
            }
        }
        for entry in &case.changes {
            apply(ctx, entry).unwrap();
        }
        let expected = state(ctx);
        let error = result
            .err()
            .map(|e| (e.codespace.to_string(), e.code, e.log));
        if error != case.error || after != expected {
            let stored = after == expected;
            differences.push(format!(
                "{}: {error:?} instead of {:?}, stored the same: {stored}",
                case.name, case.error
            ));
        } else if case.error.is_none() && (events != case.events || gas != case.gas) {
            differences.push(format!(
                "{}: {events:?} with gas {gas} instead of {:?} with {}",
                case.name, case.events, case.gas
            ));
        }
        assert!(crate::UNSUPPORTED.take().is_none(), "{}", case.name);
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}
