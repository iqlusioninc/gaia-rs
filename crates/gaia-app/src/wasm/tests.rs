//! Runs a contract that is written here. That real contracts give mainnet's
//! gas and events is checked by replaying blocks.
#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

use celestia_proto::cosmos::bank::v1beta1::Params;
use kvstore::unwind::{self, Unwind};
use sdk::coins::Coin as SdkCoin;
use sdk::store::{Kind, MultiStore};
use sdk::{ExecMode, Header};
use sha2::{Digest, Sha256};

use super::*;

const CONTRACT: [u8; 32] = [7; 32];
const SENDER: [u8; 20] = [1; 20];
const RECIPIENT: [u8; 20] = [2; 20];

fn bech32(address: &[u8]) -> String {
    sdk::address::to_bech32("cosmos", address)
}

/// A contract that always returns `response`.
pub(super) fn code(response: &str) -> Vec<u8> {
    let len = response.len();
    let bytes: String = response.bytes().map(|b| format!("\\{b:02x}")).collect();
    // A region is the offset, capacity and length of some memory.
    let region: String = [64, len, len]
        .iter()
        .flat_map(|n| u32::try_from(*n).unwrap().to_le_bytes())
        .map(|b| format!("\\{b:02x}"))
        .collect();
    let text = format!(
        r#"(module
            (memory (export "memory") 2)
            (global $free (mut i32) (i32.const 65536))
            (data (i32.const 16) "{region}")
            (data (i32.const 64) "{bytes}")
            (func (export "interface_version_8"))
            (func (export "deallocate") (param i32))
            (func (export "allocate") (param $size i32) (result i32)
                (local $region i32)
                (local.set $region (global.get $free))
                (i32.store (local.get $region) (i32.add (local.get $region) (i32.const 12)))
                (i32.store offset=4 (local.get $region) (local.get $size))
                (global.set $free
                    (i32.add (local.get $region) (i32.add (local.get $size) (i32.const 12))))
                (local.get $region))
            (func (export "execute") (param i32 i32 i32) (result i32) (i32.const 16))
            (func (export "query") (param i32 i32) (result i32) (i32.const 16))
            (func (export "sudo") (param i32 i32) (result i32) (i32.const 16)))"#
    );
    wat::parse_str(text).unwrap()
}

/// Calls a contract that returns `response`, with 100uatom and `gas`.
fn execute<T>(
    response: &str,
    gas: u64,
    check: impl FnOnce(&mut Context<'_>, Result<Any>, Option<Unwind>) -> T,
) -> T {
    crate::configure_shared_crates().unwrap();
    sdk::version::set_app_version(12);
    let dir = tempfile::tempdir().unwrap();
    let code = code(response);
    let hash = Sha256::digest(&code).to_vec();
    std::fs::create_dir(dir.path().join("wasm")).unwrap();
    std::fs::write(dir.path().join("wasm").join(hex::encode(&hash)), &code).unwrap();

    let mut stores = MultiStore::new();
    for store in [STORE, x_bank::STORE_KEY, x_auth::STORE_KEY] {
        stores.mount(store, Kind::Iavl).unwrap();
    }
    let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
    let params = Params {
        default_send_enabled: true,
        ..Params::default()
    };
    x_bank::set_params(ctx, params).unwrap();
    let coin = SdkCoin::new("uatom", 100);
    x_bank::set_balance(ctx, &SENDER, &coin).unwrap();
    for address in [&SENDER[..], &CONTRACT, &RECIPIENT] {
        let account = x_auth::new_account_with_address(ctx, address).unwrap();
        x_auth::set_account(ctx, &account).unwrap();
    }
    let info = CodeInfo {
        code_hash: hash,
        creator: bech32(&SENDER),
    };
    ctx.set(STORE, code_key(1, 5), info.encode_to_vec())
        .unwrap();
    let info = ContractInfo {
        code_id: 5,
        creator: bech32(&SENDER),
        ..ContractInfo::default()
    };
    ctx.set(STORE, [&[2][..], &CONTRACT].concat(), info.encode_to_vec())
        .unwrap();

    let contracts = Contracts::new(dir.path().to_owned());
    let message = MsgExecuteContract {
        sender: bech32(&SENDER),
        contract: bech32(&CONTRACT),
        msg: b"{}".to_vec(),
        funds: vec![Coin {
            denom: "uatom".into(),
            amount: "100".into(),
        }],
    };
    ctx.events.take();
    ctx.gas = GasMeter::new(gas);
    let (result, unwound) =
        unwind::scope(|| Router::new(&contracts, Some(0)).execute_contract(ctx, &message));
    check(ctx, result, unwound)
}

fn balance(ctx: &mut Context<'_>, address: &[u8]) -> String {
    let coin = x_bank::get_balance(ctx, address, "uatom").unwrap();
    coin.amount.to_string()
}

#[test]
fn runs_a_contract_and_what_it_sends() {
    let response = format!(
        r#"{{"ok":{{"messages":[{{"id":0,"msg":{{"bank":{{"send":{{"to_address":"{}","amount":[{{"denom":"uatom","amount":"40"}}]}}}}}},"gas_limit":null,"reply_on":"never"}}],"attributes":[{{"key":"action","value":"test"}}],"events":[{{"type":"custom","attributes":[]}}],"data":"AQI="}}}}"#,
        bech32(&RECIPIENT)
    );
    execute(&response, 1_000_000, |ctx, result, unwound| {
        assert!(unwound.is_none());
        let response = result.unwrap();
        let response = MsgExecuteContractResponse::decode(response.value.as_slice()).unwrap();
        assert_eq!(response.data, [1, 2]);
        assert_eq!(balance(ctx, &CONTRACT), "60");
        assert_eq!(balance(ctx, &RECIPIENT), "40");
        let events: Vec<_> = ctx.events.take().into_iter().map(|e| e.r#type).collect();
        let transfer = ["coin_spent", "coin_received", "transfer"];
        let own = ["execute", "wasm", "wasm-custom"];
        assert_eq!(events, [&transfer[..], &own, &transfer].concat());
    });
}

#[test]
fn reports_a_contract_s_error() {
    execute(r#"{"error":"no"}"#, 1_000_000, |_, result, unwound| {
        assert!(unwound.is_none());
        let error = result.unwrap_err().error;
        assert_eq!((error.codespace, error.code), ("wasm", 5));
        assert_eq!(error.log, "no: execute wasm contract failed");
    });
}

#[test]
fn stops_when_out_of_gas() {
    execute(r#"{"error":"no"}"#, 70_000, |_, _, unwound| {
        assert!(matches!(unwound, Some(Unwind::OutOfGas)));
    });
}

#[test]
fn does_not_exceed_the_limit_when_the_vm_reaches_it() {
    let mut meter = GasMeter::new(100);
    meter.consume(100, "contract").unwrap();
    let (_, unwound) = unwind::scope(|| meter.consume(1, AT_THE_LIMIT));
    assert!(unwound.is_some());
    assert_eq!(settle_out_of_gas(&mut meter), (AT_THE_LIMIT, 100));
    assert_eq!(meter.consumed(), 100);
}

#[test]
fn charges_for_events_beyond_the_free_bytes() {
    let attribute = |len: usize| Attribute::new("k", "v".repeat(len - 1));
    // 10 for each attribute; the first 100 bytes are free.
    assert_eq!(event_costs(&[attribute(100)], &[]), 10);
    assert_eq!(event_costs(&[attribute(60), attribute(60)], &[]), 20 + 20);
    let event = cosmwasm_std::Event::new("abc").add_attributes([attribute(50)]);
    assert_eq!(event_costs(&[attribute(100)], &[event]), 10 + 23 + 60);
}

#[test]
fn rejects_ambiguous_json() {
    for good in ["{}", r#"{"a":{"a":1},"b":[{"a":1}]}"#, "null", " 1 "] {
        check_json(good.as_bytes()).unwrap();
    }
    for bad in ["", "{", r#"{"a":1,"a":2}"#, r#"{"b":[{"a":1,"\u0061":2}]}"#] {
        assert!(check_json(bad.as_bytes()).is_err(), "{bad}");
    }
}

#[test]
fn writes_json_as_go_does() {
    let json = go_json(&"<a & b>\u{2028}\u{e9}").unwrap();
    let expected = "\"\\u003ca \\u0026 b\\u003e\\u2028\u{e9}\"";
    assert_eq!(String::from_utf8(json).unwrap(), expected);
}
