//! Replays recorded mainnet answers (`scripts/record-fixture.py`): blocks
//! 34498703 (2 txs) and 34498704, and the state after block 34498702.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests fail by panicking"
)]

use std::collections::BTreeMap;

use anyhow::{Context as _, Result};
use gaia_verify::chain::{Config, Follower, HUB, Network, Time};
use gaia_verify::source::Source;
use gaia_verify::state;
use serde_json::Value;

const HEIGHT: i64 = 34_498_702;
/// Hash of header `HEIGHT`, also read from a second RPC provider.
const TRUSTED: &str = "A50F80E37B3FF8D405A062E561CAB6DB0764C16C96BF0B86F5A071105EE61F96";
/// `HEIGHT`'s time (2026-12-25T18:38:08Z) plus 30 s.
const NOW: Time = Time {
    seconds: 1_798_223_918,
    nanos: 0,
};

struct Recorded(BTreeMap<String, Value>);

impl Recorded {
    fn load() -> Self {
        let raw = include_str!("fixtures/cosmoshub-34498702.json");
        let mut fixture: Value = serde_json::from_str(raw).unwrap();
        Self(serde_json::from_value(fixture["results"].take()).unwrap())
    }

    /// The recording with the value at `pointer` in the answer to `path`
    /// replaced.
    fn tampered(path: &str, pointer: &str, value: impl Into<Value>) -> Self {
        let mut recorded = Self::load();
        let answer = recorded.0.get_mut(path).expect(path);
        *answer.pointer_mut(pointer).expect(pointer) = value.into();
        recorded
    }
}

impl Source for Recorded {
    fn get(&self, path: &str) -> Result<Value> {
        self.0
            .get(path)
            .cloned()
            .with_context(|| format!("not recorded: {path}"))
    }
}

fn start(source: &Recorded) -> Result<Follower> {
    Follower::new(source, HEIGHT, &hex::decode(TRUSTED)?, Config::default())
}

fn follow_two(source: &Recorded) -> Result<Vec<usize>> {
    let mut follower = start(source)?;
    (0..2)
        .map(|_| Ok(follower.advance(source, NOW)?.block.data.txs.len()))
        .collect()
}

fn app_hash() -> Vec<u8> {
    let source = Recorded::load();
    start(&source)
        .unwrap()
        .advance(&source, NOW)
        .unwrap()
        .app_hash
}

#[test]
fn diagnostics_reuse_the_checked_results_response() -> Result<()> {
    use std::cell::Cell;

    struct Once(Recorded, Cell<bool>);
    impl Source for Once {
        fn get(&self, path: &str) -> Result<Value> {
            let mut answer = self.0.get(path)?;
            if path == "/block_results?height=34498703" {
                assert!(!self.1.replace(true), "fetched the same results twice");
                // The recording omits events. They must be observable for
                // diagnostics without contributing to the signed root.
                answer["finalize_block_events"] = serde_json::json!([{"type":"block"}]);
                answer["txs_results"][0]["events"] = serde_json::json!([{"type":"tx"}]);
            }
            Ok(answer)
        }
    }

    let source = Once(Recorded::load(), Cell::new(false));
    let mut follower = start(&source.0)?;
    follower.advance(&source, NOW)?;
    let next = follower.advance(&source, NOW)?;
    let results = next.previous_results();
    assert_eq!(results.len(), 2);
    assert_eq!(
        ctypes::results_hash(results),
        next.block.header.last_results_hash
    );
    assert_eq!(results[0].gas_used, 505_052);
    assert_eq!(results[0].events[0].r#type, "tx");
    assert_eq!(next.previous_events()[0].r#type, "block");
    Ok(())
}

#[test]
fn rejects_results_labeled_with_another_height_without_advancing() -> Result<()> {
    let source = Recorded::tampered("/block_results?height=34498703", "/height", "34498702");
    let mut follower = start(&source)?;
    follower.advance(&source, NOW)?;
    let error = follower.advance(&source, NOW).unwrap_err();
    assert!(
        error.to_string().contains("block results height"),
        "{error}"
    );
    assert_eq!(follower.trusted_header()?.height, HEIGHT + 1);
    Ok(())
}

#[test]
fn verifies_mainnet_blocks() {
    assert_eq!(follow_two(&Recorded::load()).unwrap(), [2, 0]);
}

#[test]
fn rejects_another_trusted_hash() {
    assert!(Follower::new(&Recorded::load(), HEIGHT, &[0; 32], Config::default()).is_err());
}

#[test]
fn rejects_an_expired_trusted_header() {
    let source = Recorded::load();
    let late = Time {
        seconds: NOW.seconds + 15 * 24 * 3600,
        nanos: 0,
    };
    let error = start(&source).unwrap().advance(&source, late).unwrap_err();
    assert!(error.to_string().contains("expired"), "{error}");
}

/// Every part of an answer that verification relies on, changed in turn.
#[test]
fn rejects_tampered_blocks() {
    let zeros = "0".repeat(64);
    let cases: [(&str, &str, Value, &str); 6] = [
        (
            "/commit?height=34498703",
            "/signed_header/header/app_hash",
            zeros.clone().into(),
            "header 34498703",
        ),
        (
            "/validators?height=34498703&page=1&per_page=100",
            "/validators/0/voting_power",
            "1".into(),
            "header 34498703",
        ),
        (
            "/block?height=34498703",
            "/block/data/txs/0",
            "AAAA".into(),
            "signed part set",
        ),
        (
            "/block?height=34498703",
            "/block_id/parts/hash",
            zeros.into(),
            "another ID",
        ),
        (
            "/block_results?height=34498703",
            "/txs_results/0/gas_used",
            "1".into(),
            "transaction results of block 34498703",
        ),
        (
            "/consensus_params?height=34498703",
            "/consensus_params/block/max_gas",
            "1".into(),
            "consensus params",
        ),
    ];
    for (path, pointer, value, expected) in cases {
        let error = follow_two(&Recorded::tampered(path, pointer, value)).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains(expected), "{path} {pointer}: {error}");
    }
}

#[test]
fn rebuilds_the_app_hash_from_the_v29_stores() {
    let source = Recorded::load();
    let app_hash = app_hash();
    let roots = state::store_roots(&source, &state::STORES_V29, HEIGHT, &app_hash).unwrap();
    assert_eq!(roots.len(), 25);
    // A store that is left out is noticed, though every other proof holds.
    let error = state::store_roots(&source, &state::STORES_V29[1..], HEIGHT, &app_hash);
    assert!(error.unwrap_err().to_string().contains("rebuilt from 24"));
}

#[test]
fn store_inventory_hashes_in_name_order_but_returns_request_order() {
    let source = Recorded::load();
    let hash = app_hash();
    let mut names = state::STORES_V29;
    names.reverse();
    let roots = state::store_roots(&source, &names, HEIGHT, &hash).unwrap();
    for (info, name) in roots.iter().zip(names) {
        assert_eq!(info.name, name);
        assert_eq!(info.commit_id.unwrap().version, HEIGHT);
    }
    let repeated = state::store_roots(&source, &["bank", "bank"], HEIGHT, &hash);
    assert_eq!(
        repeated.unwrap_err().to_string(),
        "app hash: duplicate store name: bank"
    );
}

#[test]
fn proves_present_and_absent_keys() {
    let app_hash = app_hash();
    let get = |source: &Recorded, key: &[u8]| state::get(source, "bank", key, HEIGHT, &app_hash);
    let source = Recorded::load();
    let supply = get(&source, b"\x00uatom").unwrap().unwrap();
    let supply: u128 = std::str::from_utf8(&supply).unwrap().parse().unwrap();
    assert!(supply > 0);
    assert_eq!(get(&source, &[0xff, 0xee]).unwrap(), None);

    let absent =
        format!("/abci_query?path=%22/store/bank/key%22&data=0xffee&height={HEIGHT}&prove=true");
    let empty = Recorded::tampered(&absent, "/response/value", "");
    assert_eq!(get(&empty, &[0xff, 0xee]).unwrap(), None);
    let other_store = Recorded::tampered(&absent, "/response/proofOps/ops/1/key", "YWNj");
    assert!(get(&other_store, &[0xff, 0xee]).is_err());
    let other_key = Recorded::tampered(&absent, "/response/proofOps/ops/0/key", "AQ==");
    assert!(get(&other_key, &[0xff, 0xee]).is_err());

    let path = format!(
        "/abci_query?path=%22/store/bank/key%22&data=0x007561746f6d&height={HEIGHT}&prove=true"
    );
    for value in [Value::from("MQ=="), Value::from(""), Value::Null] {
        let source = Recorded::tampered(&path, "/response/value", value);
        assert!(get(&source, b"\x00uatom").is_err());
    }
}

#[test]
fn checks_the_trust_settings_before_fetching_a_block() {
    let source = Recorded(BTreeMap::new());
    let hash = [0; 32];
    let invalid = |height, hash: &[u8], config| {
        Follower::new(&source, height, hash, config)
            .unwrap_err()
            .to_string()
    };
    let config = Config::default();
    assert!(invalid(0, &hash, config).contains("trust height"));
    assert!(invalid(HEIGHT, &hash[..31], config).contains("32-byte"));
    for trusting_period_ns in [-1, 0, 21 * 24 * 3600 * 1_000_000_000_i64] {
        let bad = Config {
            trusting_period_ns,
            ..config
        };
        assert!(invalid(HEIGHT, &hash, bad).contains("trust period"));
    }
    let bad = Config {
        max_clock_drift_ns: -1,
        ..config
    };
    assert!(invalid(HEIGHT, &hash, bad).contains("negative clock drift"));
}

#[test]
fn checks_the_abci_response_before_using_a_proof() {
    let app_hash = app_hash();
    let path = format!(
        "/abci_query?path=%22/store/bank/key%22&data=0x007561746f6d&height={HEIGHT}&prove=true"
    );
    let cases: [(&str, Value, &str); 6] = [
        ("/response/code", 1.into(), "ABCI query failed"),
        (
            "/response/height",
            (HEIGHT - 1).to_string().into(),
            "response height",
        ),
        ("/response/height", Value::Null, "response height"),
        ("/response/key", "AA==".into(), "response key"),
        (
            "/response/proofOps/ops/0/type",
            "ics23:simple".into(),
            "IAVL proof",
        ),
        (
            "/response/proofOps/ops/1/type",
            "ics23:iavl".into(),
            "multistore proof",
        ),
    ];
    for (pointer, value, expected) in cases {
        let source = Recorded::tampered(&path, pointer, value);
        let error = state::get(&source, "bank", b"\x00uatom", HEIGHT, &app_hash).unwrap_err();
        assert!(error.to_string().contains(expected), "{pointer}: {error}");
    }

    let path =
        format!("/abci_query?path=%22/store/bank/key%22&data=0x00&height={HEIGHT}&prove=true");
    let source = Recorded::tampered(&path, "/response/height", HEIGHT - 1);
    let error = state::store_roots(&source, &state::STORES_V29, HEIGHT, &app_hash).unwrap_err();
    assert!(error.to_string().contains("response height"), "{error}");
}

#[test]
fn applications_choose_the_chain_id_and_trust_ceiling() -> Result<()> {
    let source = Recorded::load();
    let hash = hex::decode(TRUSTED)?;
    let cfg = Config::default();
    let mut hub = Follower::new(&source, HEIGHT, &hash, cfg)?;
    let mut explicit = Follower::for_network(HUB, &source, HEIGHT, &hash, cfg)?;
    assert_eq!(hub.advance(&source, NOW)?, explicit.advance(&source, NOW)?);

    let osmosis = Network {
        chain_id: "osmosis-1",
        unbonding_period_ns: 14 * 24 * 3600 * 1_000_000_000_i64,
    };
    // The Hub default equals Osmosis's ceiling, so even a matching hash
    // must fail before requesting the checkpoint.
    let empty = Recorded(BTreeMap::new());
    let result = Follower::for_network(osmosis, &empty, HEIGHT, &hash, cfg);
    assert!(result.unwrap_err().to_string().contains("trust period"));

    let short = Config {
        trusting_period_ns: osmosis.unbonding_period_ns / 2,
        ..cfg
    };
    let wrong_chain = Follower::for_network(osmosis, &source, HEIGHT, &hash, short);
    assert!(
        wrong_chain
            .unwrap_err()
            .to_string()
            .contains("trusted block")
    );
    let same_chain = Network {
        chain_id: HUB.chain_id,
        ..osmosis
    };
    Follower::for_network(same_chain, &source, HEIGHT, &hash, short)?;
    Ok(())
}

#[test]
fn ordered_reads_reuse_one_verified_absence_proof() -> Result<()> {
    use base64::Engine as _;
    use std::cell::Cell;

    struct Once(Recorded, Cell<bool>);
    impl Source for Once {
        fn get(&self, path: &str) -> Result<Value> {
            assert!(!self.1.replace(true), "second request for one point");
            self.0.get(path)
        }
    }

    let hash = app_hash();
    let key = &[0xff, 0xee];
    let once = Once(Recorded::load(), Cell::new(false));
    let op = state::absence_proof(&once, "bank", key, HEIGHT, &hash)?;
    assert_eq!(op.proof().key(), key);
    let path =
        format!("/abci_query?path=%22/store/bank/key%22&data=0xffee&height={HEIGHT}&prove=true");
    let rpc = &once.0;
    let raw = &rpc.0[&path]["response"]["proofOps"]["ops"][0]["data"];
    assert_eq!(
        op.proof().as_proto_bytes(),
        base64::engine::general_purpose::STANDARD.decode(raw.as_str().unwrap())?
    );
    assert!(state::absence_proof(rpc, "bank", b"\x00uatom", HEIGHT, &hash).is_err());
    assert!(state::absence_proof(rpc, "bank", key, HEIGHT, &[0; 32]).is_err());
    let swapped = Recorded::tampered(&path, "/response/key", "AA==");
    assert!(state::absence_proof(&swapped, "bank", key, HEIGHT, &hash).is_err());
    Ok(())
}

/// Pagination metadata is checked even when the returned validators and
/// signatures would otherwise verify. Failed responses leave trust in place.
#[test]
fn pins_validator_pages_and_params_to_the_requested_height() -> Result<()> {
    let first = "/validators?height=34498703&page=1&per_page=100";
    let second = "/validators?height=34498703&page=2&per_page=100";
    let good = Recorded::load();
    let mut follower = start(&good)?;
    for (path, field, number, reason) in [
        (first, "/block_height", "34498702", "wrong validator height"),
        (
            second,
            "/block_height",
            "34498704",
            "wrong validator height",
        ),
        (first, "/count", "99", "wrong validator count"),
        (second, "/count", "81", "wrong validator count"),
        (first, "/total", "0", "invalid validator total"),
        (first, "/total", "10001", "invalid validator total"),
        (second, "/total", "179", "validator total changed"),
        (
            "/consensus_params?height=34498703",
            "/block_height",
            "34498702",
            "wrong consensus params height",
        ),
    ] {
        let bad = Recorded::tampered(path, field, number);
        let e = follower.advance(&bad, NOW).unwrap_err();
        assert!(e.to_string().contains(reason), "{e}");
        assert_eq!(follower.trusted_header()?.height, HEIGHT);
    }
    // An empty page and an extra record both disagree with the
    // requested page boundaries, even when count matches the array.
    for n in [0, 101] {
        let mut bad = Recorded::load();
        let page = bad.0.get_mut(first).context("missing fixture")?;
        page["count"] = Value::from(n);
        page["validators"] = Value::Array(vec![Value::Null; n]);
        let e = follower.advance(&bad, NOW).unwrap_err();
        assert!(e.to_string().contains("wrong validator count"), "{e}");
        assert_eq!(follower.trusted_header()?.height, HEIGHT);
    }
    // The Celestia HTTP provider accepts servers that lower per_page.
    // Return the same authenticated set in two pages of 90 instead of
    // the usual 100 and 80.
    let mut smaller = good;
    let head = smaller.0.get_mut(first).context("first page")?;
    let mut rest = head["validators"]
        .as_array_mut()
        .context("first list")?
        .split_off(90);
    head["count"] = Value::from(90);
    let tail = smaller.0.get_mut(second).context("second page")?;
    rest.append(tail["validators"].as_array_mut().context("second list")?);
    tail["validators"] = Value::Array(rest);
    tail["count"] = Value::from(90);
    assert_eq!(follower.advance(&smaller, NOW)?.height, HEIGHT + 1);
    Ok(())
}

#[test]
fn node_and_follower_use_the_same_committed_parts() -> Result<()> {
    let rpc = Recorded::load();
    let mut follower = start(&rpc)?;
    let parent = follower.trusted_block();
    let next = follower.advance(&rpc, NOW)?;
    let state = follower.trusted_block();
    let signed = gaia_verify::source::signed_header(&rpc, next.height)?;
    assert_eq!(state.signed_header.as_ref(), Some(&signed));
    let commit = signed.commit.context("missing commit")?;
    let validators = state.validator_set.context("missing validators")?;
    ctypes::verify_commit(
        gaia_verify::CHAIN_ID,
        &validators,
        &commit.block_id,
        next.height,
        &commit,
    )
    .map_err(|e| anyhow::anyhow!("node commit verification failed: {e}"))?;
    let (block, parts) = gaia_verify::chain::signed_block(&rpc, next.height, &commit.block_id)?;
    assert_eq!(block, next.block);
    assert_eq!(block.data.txs.len(), 2);
    assert!(parts.is_complete());
    assert_eq!(parts.header(), commit.block_id.part_set_header);
    assert_eq!(parent.header().context("checkpoint")?.height, HEIGHT);
    Ok(())
}
