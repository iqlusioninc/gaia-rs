#![allow(clippy::unwrap_used, clippy::panic, reason = "tests fail by panicking")]

use std::io::Read as _;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ctypes::Tx;
use ctypes::proto::abci::{ExecTxResult, ResponseCheckTx};
use gaia_execution::{CheckTx, Stores, Transactions as _};
use prost::Message as _;
use serde::Deserialize;

use crate::gossip::{Do, Gossip, Message, what_to_do};
use crate::mempool::Rules;
use crate::{Consensus, Mempool, MempoolLimits, NotTaken};

/// The application of `testdata/mempool.go` at a height.
struct Checks(i64);

impl CheckTx for Checks {
    fn check_tx(&self, tx: &[u8], again: bool) -> Result<ResponseCheckTx, String> {
        let number = |i: usize| i64::from(tx[i].cast_signed());
        Ok(ResponseCheckTx {
            code: if self.0 >= tx[0].into() { 7 } else { 0 },
            gas_wanted: number(1) + if again { number(2) } else { 0 },
            ..ResponseCheckTx::default()
        })
    }
}

fn rules(height: i64, max_bytes: i64, max_gas: i64) -> Rules {
    Rules {
        checks: Arc::new(Checks(height)),
        height,
        max_bytes,
        max_gas,
    }
}

#[derive(Deserialize)]
struct Operation {
    kind: String,
    tx: usize,
    txs: Option<Vec<usize>>,
    codes: Option<Vec<u32>>,
    max_bytes: i64,
    max_gas: i64,
    result: String,
    next: Option<Vec<usize>>,
    all: Vec<usize>,
    news: bool,
}

#[derive(Deserialize)]
struct History {
    limits: [usize; 4],
    txs: Vec<String>,
    operations: Vec<Operation>,
}

fn histories() -> Vec<History> {
    let stored = include_bytes!("../testdata/mempool.json.gz").to_vec();
    let bytes = std::env::var("MEMPOOL").map_or(stored, |path| std::fs::read(path).unwrap());
    let mut json = String::new();
    flate2::read::GzDecoder::new(&bytes[..])
        .read_to_string(&mut json)
        .unwrap();
    serde_json::from_str(&json).unwrap()
}

#[test]
fn does_what_comets_does() {
    for (i, history) in histories().iter().enumerate() {
        let [txs, bytes, tx_bytes, remembered] = history.limits;
        let mut mempool = Mempool::new(MempoolLimits {
            txs,
            bytes,
            tx_bytes,
            remembered,
        });
        let txs: Vec<_> = (history.txs.iter())
            .map(|tx| STANDARD.decode(tx).unwrap())
            .collect();
        let list = |indices: &[usize]| -> Vec<_> { indices.iter().map(|i| &txs[*i]).collect() };
        let mut height = 0;
        for (j, operation) in history.operations.iter().enumerate() {
            let place = format!("operation {j} of history {i}");
            let Operation {
                max_bytes, max_gas, ..
            } = *operation;
            match operation.kind.as_str() {
                "check" => {
                    let result = match mempool.check(&txs[operation.tx]) {
                        Ok(response) => format!("code {}", response.code),
                        // Go says nothing about it.
                        Err(NotTaken::Gas { .. }) => "code 0".into(),
                        Err(NotTaken::TooLarge { .. }) => "too large".into(),
                        Err(NotTaken::Full { .. }) => "full".into(),
                        Err(NotTaken::Known) => "known".into(),
                        Err(NotTaken::Failed(why)) => panic!("{place}: {why}"),
                    };
                    assert_eq!(result, operation.result, "{place}");
                }
                "block" => {
                    height += 1;
                    let block = operation.txs.as_deref().unwrap_or_default();
                    let block: Vec<_> = list(block).into_iter().cloned().map(Tx).collect();
                    let codes = operation.codes.iter().flatten();
                    let results: Vec<_> = codes
                        .map(|code| ExecTxResult {
                            code: *code,
                            ..ExecTxResult::default()
                        })
                        .collect();
                    mempool.update(rules(height, max_bytes, max_gas), &block, &results);
                }
                "propose" => {
                    let next = mempool.next(max_bytes, max_gas);
                    let expected = list(operation.next.as_deref().unwrap_or_default());
                    assert_eq!(next.iter().collect::<Vec<_>>(), expected, "{place}");
                }
                kind => panic!("{kind}"),
            }
            let all = mempool.all();
            assert_eq!(
                all.iter().collect::<Vec<_>>(),
                list(&operation.all),
                "{place}"
            );
            assert_eq!(mempool.take_news(), operation.news, "{place}");
        }
    }
}

struct Panics;

impl CheckTx for Panics {
    fn check_tx(&self, _: &[u8], _: bool) -> Result<ResponseCheckTx, String> {
        panic!("on purpose");
    }
}

/// A transaction that could not be checked may come again.
#[test]
fn survives_failed_checks() {
    let mempool = Mempool::default();
    let tx = [9, 1, 0];
    let failing: [Arc<dyn CheckTx>; 2] = [Arc::new(()), Arc::new(Panics)];
    for checks in failing {
        let rules = Rules {
            checks,
            ..rules(1, 100, -1)
        };
        mempool.update(rules, &[], &[]);
        for _ in 0..2 {
            assert!(matches!(mempool.check(&tx), Err(NotTaken::Failed(_))));
        }
    }
    mempool.update(rules(1, 100, -1), &[], &[]);
    assert_eq!(mempool.check(&tx).unwrap().code, 0);
    // One that waits already is dropped then.
    let rules = Rules {
        checks: Arc::new(Panics),
        ..rules(2, 100, -1)
    };
    mempool.update(rules, &[], &[]);
    assert!(mempool.is_empty());
}

#[test]
fn takes_transactions_of_peers() {
    let mempool = Mempool::new(MempoolLimits {
        tx_bytes: 20,
        ..MempoolLimits::default()
    });
    let consensus = Consensus::new(Stores::in_memory().unwrap(), 1);
    let gossip = Gossip::new(mempool.clone(), consensus);
    let give = |peer, txs: &[&[u8]]| {
        let txs = txs.iter().map(|tx| tx.to_vec()).collect();
        gossip.handle(peer, &Message::new(txs).encode_to_vec())
    };
    let (a, b) = (&[9, 1, 0, 1][..], &[9, 1, 0, 2][..]);
    // No application checks them yet.
    give(1, &[a]).unwrap();
    assert!(mempool.is_empty());

    mempool.update(rules(3, 100, -1), &[], &[]);
    // The first one is refused, and that is no reason to disconnect.
    give(1, &[&[3, 1, 0], a]).unwrap();
    give(2, &[a, b]).unwrap();
    assert_eq!(mempool.all(), [a, b]);
    let (first, waiting) = mempool.after(0).unwrap();
    assert_eq!((&*waiting.tx, waiting.height), (a, 3));
    assert!(waiting.is_from(1) && waiting.is_from(2) && !waiting.is_from(3));
    assert_eq!(what_to_do(&waiting, 3, Some(2)), Do::Send);
    assert_eq!(what_to_do(&waiting, 2, Some(2)), Do::Skip);
    assert_eq!(what_to_do(&waiting, 3, Some(1)), Do::Wait);
    assert_eq!(what_to_do(&waiting, 3, None), Do::Wait);
    let (second, waiting) = mempool.after(first).unwrap();
    assert_eq!(&*waiting.tx, b);
    assert!(!waiting.is_from(1) && waiting.is_from(2));
    assert!(mempool.after(second).is_none());
    // One that is gone does not stop those who sent it last.
    mempool.update(
        rules(4, 100, -1),
        &[Tx(a.to_vec())],
        &[ExecTxResult::default()],
    );
    assert_eq!(mempool.after(first).unwrap().0, second);

    for wrong in [&[][..], &[a, &[]], &[&[9; 21]], &[&[9; 11], &[9; 10]]] {
        assert!(give(1, wrong).is_err(), "{wrong:?}");
    }
    assert!(gossip.handle(1, &[]).is_err());
    assert!(gossip.handle(1, &[0xff]).is_err());
    assert_eq!(mempool.all(), [b]);
}
