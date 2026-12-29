//! A node of a chain with a small application, for a network with CometBFT's nodes:
//! see `testdata/validator.go`. `-init N` makes the files of N nodes instead. With `-user
//! NAME`, it also sends transactions. Use `-check-mixed DIR` after all nodes stop.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    unreachable_pub,
    reason = "only for tests"
)]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use ctypes::vote::PRECOMMIT_TYPE;
use ctypes::{BlockId, DuplicateVoteEvidence, Evidence, PartSetHeader, Vote};
use gaia_consensus::Timeouts;
use gaia_execution::Stores;
use privval::{FilePv, FilePvKey, PrivValidator as _};

#[path = "validator/mixed.rs"]
mod mixed;

#[path = "../src/toy.rs"]
mod toy;

const MS: i64 = 1_000_000;

fn signed_twice(key: &Path, stores: &Stores, height: i64) -> Evidence {
    let key = FilePvKey::from_json(&std::fs::read(key).unwrap()).unwrap();
    let time = stores.meta(height).unwrap().unwrap().header.time;
    let validators = stores.validators(height).unwrap();
    let vote = |n: u8| {
        let vote = Vote {
            vote_type: PRECOMMIT_TYPE,
            height,
            block_id: BlockId {
                hash: vec![n; 32],
                part_set_header: PartSetHeader {
                    total: 1,
                    hash: vec![n; 32],
                },
            },
            timestamp: time,
            validator_address: key.pub_key().address(),
            validator_index: validators
                .get_by_address(&key.pub_key().address())
                .unwrap()
                .0,
            ..Vote::default()
        };
        let mut vote = vote.to_proto();
        let mut signer = FilePv::new(key.clone(), None, None);
        signer.sign_vote("toy", &mut vote).unwrap();
        Vote::from_proto(&vote).unwrap()
    };
    let evidence = DuplicateVoteEvidence::new(vote(1), vote(2), time, &validators);
    Evidence::DuplicateVote(evidence.unwrap())
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();
    let (mut home, mut listen, mut peers, mut seeds) = (String::new(), None, vec![], None);
    let (mut faulty, mut init, mut user, mut accuse) = (false, None, None, None);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().expect("a value");
        match arg.as_str() {
            "-check-mixed" => {
                if let Err(error) = mixed::verify(Path::new(&value())) {
                    eprintln!("{error}");
                    std::process::exit(1);
                }
                return;
            }
            "-home" => home = value(),
            "-listen" => listen = Some(value()),
            "-peers" => peers = value().split(',').map(Into::into).collect(),
            // To find other nodes, first through these. `none` for those that connect.
            "-seeds" => {
                let list = value();
                let seeds_ = list.split(',').filter(|seed| *seed != "none");
                seeds = Some(seeds_.map(Into::into).collect());
            }
            "-init" => init = Some(value().parse().unwrap()),
            // Sign twice with this validator's key file, and report it.
            "-accuse" => accuse = Some(value()),
            "-user" => user = Some(value()),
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
    let mut node = toy::start(home, faulty, timeouts, listen, peers, seeds);
    let height = Arc::new(AtomicI64::new(0));
    if let Some(user) = user {
        let (mempool, height) = (node.mempool().clone(), height.clone());
        std::thread::spawn(move || {
            for i in 0..u64::MAX {
                std::thread::sleep(Duration::from_millis(20));
                // Every tenth is soon too late, and may never be in a block.
                let soon = i % 10 == 0;
                let last = if soon {
                    height.load(Ordering::SeqCst) + 1
                } else {
                    1_000_000
                };
                let tx = format!("user {last} {user}-{}-{i}", std::process::id());
                let taken = mempool.check(tx.as_bytes()).is_ok_and(|r| r.code == 0);
                if taken && !soon {
                    println!("sent {tx}");
                }
            }
        });
    }
    let mut told = Instant::now();
    loop {
        if told.elapsed() >= Duration::from_secs(1) {
            println!("peers {}", node.network().peers());
            told = Instant::now();
        }
        if node.step(Duration::from_secs(1)).unwrap() {
            let executor = node.executor().unwrap();
            let state = executor.state();
            let last = state.last_block_height;
            if last >= 6
                && let Some(key) = accuse.take()
            {
                let evidence = signed_twice(Path::new(&key), executor.stores(), last);
                executor.evidence().add_evidence(evidence).unwrap();
                println!("accused at {last}");
            }
            height.store(last, Ordering::SeqCst);
            let block = executor.stores().block(last).unwrap().unwrap().0;
            for evidence in &block.block().evidence.evidence {
                let Evidence::DuplicateVote(evidence) = evidence else {
                    continue;
                };
                let vote = evidence.vote_a.as_ref().unwrap();
                let address = hex::encode_upper(&vote.validator_address);
                println!("evidence {last} {address} at {}", vote.height);
            }
            for tx in &block.block().data.txs {
                if tx.0.starts_with(b"user") {
                    println!("tx {last} {}", String::from_utf8_lossy(&tx.0));
                }
            }
            println!(
                "executed {last} app_hash={}",
                hex::encode_upper(&state.app_hash)
            );
        }
    }
}
