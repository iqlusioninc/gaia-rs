//! A node of a chain with a small application, for a network with CometBFT's nodes:
//! see `testdata/validator.go`. `-init N` makes the files of N nodes instead.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    unreachable_pub,
    reason = "only for tests"
)]

use std::path::Path;
use std::time::Duration;

use gaia_consensus::Timeouts;

#[path = "../src/toy.rs"]
mod toy;

const MS: i64 = 1_000_000;

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();
    let (mut home, mut listen, mut peers) = (String::new(), None, vec![]);
    let (mut faulty, mut init) = (false, None);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().expect("a value");
        match arg.as_str() {
            "-home" => home = value(),
            "-listen" => listen = Some(value()),
            "-peers" => peers = value().split(',').map(Into::into).collect(),
            "-init" => init = Some(value().parse().unwrap()),
            "-faulty" => faulty = true,
            _ => panic!("{arg}"),
        }
    }
    let home = Path::new(&home);
    if let Some(validators) = init {
        for home in toy::homes(home, validators, 0) {
            let key = gaia_network::NodeKey::load(&home.join("node_key.json")).unwrap();
            println!("{}", key.id());
        }
        return;
    }
    let timeouts = Timeouts {
        propose: 500 * MS,
        propose_delta: 200 * MS,
        prevote: 200 * MS,
        prevote_delta: 100 * MS,
        precommit: 200 * MS,
        precommit_delta: 100 * MS,
        commit: 100 * MS,
        ..Timeouts::default()
    };
    let mut node = toy::start(home, faulty, timeouts, listen, peers);
    loop {
        if node.step(Duration::from_secs(1)).unwrap() {
            let state = node.executor().unwrap().state();
            let hash = hex::encode_upper(&state.app_hash);
            println!("executed {} app_hash={hash}", state.last_block_height);
        }
    }
}
