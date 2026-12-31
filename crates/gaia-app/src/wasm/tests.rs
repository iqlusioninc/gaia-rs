//! Runs a contract that is written here. That real contracts give mainnet's
//! gas and events is checked by replaying blocks.
#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

use celestia_proto::cosmos::bank::v1beta1::Params;
use celestia_proto::ibc::core::channel::v1::{Channel, Counterparty, Packet, State};
use cosmos_sdk_wasmd::submessage::LimitedGas;
use kvstore::unwind::{self, Unwind};
use sdk::coins::Coin as SdkCoin;
use sdk::store::{Kind, MultiStore};
use sdk::{ExecMode, Header};
use x_ibc::router::Acknowledgement;
use x_transfer::relay::PacketData;

use super::administer::{
    MsgAddCodeUploadParamsAddresses, MsgPinCodes, MsgRemoveCodeUploadParamsAddresses,
    MsgStoreAndInstantiateContract, MsgStoreAndInstantiateContractResponse,
    MsgStoreAndMigrateContract, MsgStoreAndMigrateContractResponse, MsgSudoContract,
    MsgSudoContractResponse, MsgUnpinCodes, MsgUpdateContractLabel, MsgUpdateInstantiateConfig,
};
use super::manage::{
    MsgClearAdmin, MsgInstantiateContract, MsgInstantiateContract2, MsgInstantiateContractResponse,
    MsgMigrateContract, MsgStoreCode, MsgStoreCodeResponse, MsgUpdateAdmin,
};
use super::*;
use crate::handshake::Proposal;
use crate::transfer::callbacks;

const CONTRACT: [u8; 32] = [7; 32];
const SENDER: [u8; 20] = [1; 20];
const RECIPIENT: [u8; 20] = [2; 20];

fn bech32(address: &[u8]) -> String {
    sdk::address::to_bech32("cosmos", address)
}

/// A contract that always returns `response`.
pub(super) fn code(response: &str) -> Vec<u8> {
    code_with_queries(response, response)
}

/// A contract that returns `answer` to queries, and otherwise `response`.
pub(crate) fn code_with_queries(response: &str, answer: &str) -> Vec<u8> {
    let (response, answer) = (data(64, response), data(32_768, answer));
    let text = format!(
        r#"(module
            (memory (export "memory") 2)
            (global $free (mut i32) (i32.const 65536))
            {response}
            {answer}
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
            (func (export "instantiate") (param i32 i32 i32) (result i32) (i32.const 16))
            (func (export "execute") (param i32 i32 i32) (result i32) (i32.const 16))
            (func (export "migrate") (param i32 i32) (result i32) (i32.const 16))
            (func (export "query") (param i32 i32) (result i32) (i32.const 32720))
            (func (export "sudo") (param i32 i32) (result i32) (i32.const 16))
            (func (export "ibc_source_callback") (param i32 i32) (result i32) (i32.const 16))
            (func (export "ibc_destination_callback") (param i32 i32) (result i32)
                (i32.const 16))
            (func (export "ibc_channel_open") (param i32 i32) (result i32) (i32.const 16))
            (func (export "ibc_channel_connect") (param i32 i32) (result i32) (i32.const 16))
            (func (export "ibc_channel_close") (param i32 i32) (result i32) (i32.const 16))
            (func (export "ibc_packet_receive") (param i32 i32) (result i32) (i32.const 16))
            (func (export "ibc_packet_ack") (param i32 i32) (result i32) (i32.const 16))
            (func (export "ibc_packet_timeout") (param i32 i32) (result i32) (i32.const 16)))"#
    );
    wat::parse_str(text).unwrap()
}

/// Some text in a contract's memory, with its region 48 bytes before.
fn data(offset: usize, text: &str) -> String {
    let escape = |bytes: &[u8]| -> String { bytes.iter().map(|b| format!("\\{b:02x}")).collect() };
    // A region is the offset, capacity and length of some memory.
    let region = [offset, text.len(), text.len()].map(|n| u32::try_from(n).unwrap().to_le_bytes());
    format!(
        r#"(data (i32.const {}) "{}") (data (i32.const {offset}) "{}")"#,
        offset - 48,
        escape(&region.concat()),
        escape(text.as_bytes())
    )
}

/// Calls a contract that returns `response`, with 100uatom and `gas`.
fn execute<T>(
    response: &str,
    gas: u64,
    check: impl FnOnce(&mut Context<'_>, Result<Any>, Option<Unwind>) -> T,
) -> T {
    with_contract(response, |ctx, router| {
        let message = MsgExecuteContract {
            sender: bech32(&SENDER),
            contract: bech32(&CONTRACT),
            msg: b"{}".to_vec(),
            funds: funds(),
        };
        ctx.gas = GasMeter::new(gas);
        let (result, unwound) = unwind::scope(|| router.execute_contract(ctx, &message));
        check(ctx, result, unwound)
    })
}

/// A chain with a contract that always returns `response`.
fn with_contract<T>(response: &str, run: impl FnOnce(&mut Context<'_>, Router<'_>) -> T) -> T {
    with_chain(|ctx, contracts| {
        let hash = contracts
            .store(STORE, &code(response), ExecMode::Finalize)
            .unwrap()
            .unwrap();
        for address in [&CONTRACT[..], &RECIPIENT] {
            let account = x_auth::new_account_with_address(ctx, address).unwrap();
            x_auth::set_account(ctx, &account).unwrap();
        }
        let info = CodeInfo {
            code_hash: hash.as_slice().to_vec(),
            creator: bech32(&SENDER),
            ..CodeInfo::default()
        };
        ctx.set(STORE, wasmd::code_key(5), info.encode_to_vec())
            .unwrap();
        let info = ContractInfo {
            code_id: 5,
            creator: bech32(&SENDER),
            ..ContractInfo::default()
        };
        ctx.set(STORE, [&[2][..], &CONTRACT].concat(), info.encode_to_vec())
            .unwrap();
        run(ctx, Router::new(contracts, Some(0), 0))
    })
}

fn funds() -> Vec<Coin> {
    vec![Coin {
        denom: "uatom".into(),
        amount: "100".into(),
    }]
}

/// A chain where the sender has 100uatom and anyone may store code.
fn with_chain<T>(run: impl FnOnce(&mut Context<'_>, &Contracts) -> T) -> T {
    crate::configure_shared_crates().unwrap();
    sdk::version::set_app_version(12);
    let dir = tempfile::tempdir().unwrap();
    let mut stores = MultiStore::new();
    for store in [STORE, x_bank::STORE_KEY, x_auth::STORE_KEY, "ibc"] {
        stores.mount(store, Kind::Iavl).unwrap();
    }
    let mut header = Header::default();
    // Contracts cannot run in a block without a time.
    header.time.nanos = 1;
    let ctx = &mut Context::new(&mut stores, header, ExecMode::Finalize);
    let params = Params {
        default_send_enabled: true,
        ..Params::default()
    };
    x_bank::set_params(ctx, params).unwrap();
    let coin = SdkCoin::new("uatom", 100);
    x_bank::set_balance(ctx, &SENDER, &coin).unwrap();
    let account = x_auth::new_account_with_address(ctx, &SENDER).unwrap();
    x_auth::set_account(ctx, &account).unwrap();
    let params = manage::Params {
        code_upload_access: Some(manage::AccessConfig {
            permission: manage::EVERYBODY,
            ..manage::AccessConfig::default()
        }),
        instantiate_default_permission: manage::EVERYBODY,
    };
    ctx.set(STORE, [0x10], params.encode_to_vec()).unwrap();
    ctx.events.take();
    run(ctx, &Contracts::new(dir.path().to_owned()))
}

#[test]
fn bank_query_bytes_follow_wasmd_in_raw_key_order() {
    with_chain(|ctx, contracts| {
        let query = |ctx: &mut Context<'_>, value: serde_json::Value| {
            let raw = serde_json::to_vec(&serde_json::json!({"bank":value})).unwrap();
            let request = super::request::parse(&raw).unwrap();
            Router::new(contracts, Some(0), 9)
                .answer(ctx, &CONTRACT, request)
                .unwrap()
        };
        let owner = bech32(&SENDER);
        assert_eq!(
            query(
                ctx,
                serde_json::json!({"all_balances":{"address":bech32(&RECIPIENT)}})
            ),
            br#"{"amount":[]}"#
        );
        assert_eq!(
            query(
                ctx,
                serde_json::json!({"balance":{"address":owner,"denom":"uatom"}})
            ),
            br#"{"amount":{"denom":"uatom","amount":"100"}}"#
        );
        // Exercise Go string quoting on a raw keeper key, separately
        // from the validation of a denomination supplied by a contract.
        let mut key = x_bank::balance_key(&SENDER, "x_y");
        let pos = key.len() - 2;
        key[pos] = 0xff;
        ctx.set(x_bank::STORE_KEY, key, b"9".to_vec()).unwrap();
        assert_eq!(
            query(ctx, serde_json::json!({"all_balances":{"address":owner}})),
            br#"{"amount":[{"denom":"uatom","amount":"100"},{"denom":"x\ufffdy","amount":"9"}]}"#
        );
    });
}

// Gaia v29's CustomQuerier through wasmd QueryHandler and wasmvm RustQuery.
// The SDK accepts 1..=255 address bytes, and a full denom keeps the spelling
// supplied by the contract. The returned failures expose only codespace and code.
#[test]
fn full_denom_queries_preserve_gaia_addresses_and_redact_errors() {
    use cosmwasm_std::{ContractResult, SystemResult};

    with_chain(|ctx, contracts| {
        let run = |ctx: &mut Context<'_>, creator: &str, subdenom: &str| {
            let request = serde_json::json!({
                "custom": {
                    "full_denom": {"creator_addr": creator, "subdenom": subdenom}
                }
            });
            let raw = serde_json::to_vec(&request).unwrap();
            query::sub_query(ctx, &raw, 1_000_000_000, |child, query| {
                Router::new(contracts, Some(0), 9).answer(child, &CONTRACT, query)
            })
            .unwrap()
        };
        let valid = bech32(&[0; 20]);
        for creator in [bech32(&[0; 11]), valid.to_ascii_uppercase()] {
            let value = format!(r#"{{"denom":"factory/{creator}/unit"}}"#);
            assert_eq!(
                run(ctx, &creator, "unit"),
                SystemResult::Ok(ContractResult::Ok(Binary::from(value.as_bytes())))
            );
        }
        let too_long = bech32(&[0; 256]);
        let subdenom = "x".repeat(45);
        for (creator, sub, error) in [
            ("not-bech32", "unit", "codespace: undefined, code: 1"),
            (too_long.as_str(), "unit", "codespace: sdk, code: 9"),
            (
                &valid,
                subdenom.as_str(),
                "codespace: tokenfactory, code: 8",
            ),
            (&valid, "bad!", "codespace: undefined, code: 1"),
        ] {
            assert_eq!(
                run(ctx, creator, sub),
                SystemResult::Ok(ContractResult::Err(error.to_owned())),
                "{creator} {sub}"
            );
        }
    });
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
fn survives_a_panic_of_the_vm() {
    with_contract(OK, |ctx, router| {
        let code = get_code(ctx, 5).unwrap();
        ctx.gas = GasMeter::new(1_000_000);
        let mut run = |crashes: bool| {
            let entry = |_: &mut ContractInstance| {
                assert!(!crashes, "a bug of the VM");
                Ok(vec![])
            };
            let before = ctx.gas.consumed();
            let result = router.run(ctx, &CONTRACT, &code, entry, |_| Ok(()));
            (result.unwrap(), ctx.gas.consumed() - before)
        };
        assert_eq!(run(true), (Err("Caught panic".into()), 0));
        // Later calls work.
        assert_eq!(run(false), (Ok(()), 0));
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
fn contract_events_preserve_duplicate_keys_and_keeper_errors() {
    let attribute = |key: &str, value: &str| Attribute {
        key: key.into(),
        value: value.into(),
    };
    let fields = [attribute(" k ", "  "), attribute("k", " v ")];
    let mut events = Vec::new();
    emit_events("owner", &fields, &[], |event| events.push(event)).unwrap();
    assert_eq!(events.len(), 1);
    let emitted = &events[0];
    assert_eq!(emitted.r#type, "wasm");
    let pairs = emitted
        .attributes
        .iter()
        .map(|a| (a.key.as_str(), a.value.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        pairs,
        [("_contract_address", "owner"), ("k", ""), ("k", "v")]
    );
    for (key, text) in [
        ("  ", "Empty attribute key. Value:  x "),
        (
            " _custom",
            "Attribute key starts with reserved prefix _: '_custom'",
        ),
    ] {
        events.clear();
        let failure = emit_events("owner", &[attribute(key, " x ")], &[], |event| {
            events.push(event)
        })
        .unwrap_err();
        assert!(events.is_empty());
        assert!(matches!(failure.kind, FailureKind::Redacted));
        assert_eq!(failure.error.code, 21);
        assert!(failure.error.log.contains(text));
    }
}

#[test]
fn charges_for_events_beyond_the_free_bytes() {
    let attribute = |len: usize| Attribute {
        key: "k".into(),
        value: "v".repeat(len - 1),
    };
    // 10 for each attribute; the first 100 bytes are free.
    assert_eq!(event_costs(&[attribute(100)], &[]), 10);
    assert_eq!(event_costs(&[attribute(60), attribute(60)], &[]), 20 + 20);
    let event = response::Event {
        kind: "abc".into(),
        attributes: vec![attribute(50)],
    };
    assert_eq!(event_costs(&[attribute(100)], &[event]), 10 + 23 + 60);
}

#[test]
fn rejects_ambiguous_json() {
    let deep = |depth| [vec![b'['; depth], vec![b']'; depth]].concat();
    let good: [&[u8]; 7] = [
        b"{}",
        br#"{"a":{"a":1},"b":[{"a":1}]}"#,
        b"null",
        b" 1e999 ",
        br#"{"\ud83d\ude00":"\u00e9","\\":"\"a\"","a":["a","a"]}"#,
        &deep(200),
        &deep(10_000),
    ];
    for json in good {
        check_json(json).unwrap();
    }
    let bad: [(&[u8], &str); 12] = [
        (b"", "invalid"),
        (b"{", "invalid"),
        (b"{} {}", "invalid"),
        (b"\"\\x\"", "invalid"),
        (&deep(10_001), "invalid"),
        (b"\"\xff\"", "invalid utf-8: invalid"),
        (br#"{"a":1,"a":2}"#, "duplicate object key: invalid"),
        (
            br#"{"b":[{"a":1,"\u0061" :2}]}"#,
            "duplicate object key: invalid",
        ),
        (br#"["\ud83d"]"#, "unpaired utf-16 surrogate: invalid"),
        (br#"["\ude00\ud83d"]"#, "unpaired utf-16 surrogate: invalid"),
        (br#"["\ud83d\u0061"]"#, "unpaired utf-16 surrogate: invalid"),
        (
            br#"[{"a":1,"a":2},"\ud83d"]"#,
            "duplicate object key: invalid",
        ),
    ];
    for (json, log) in bad {
        assert_eq!(check_json(json).unwrap_err().log, log);
    }
}

#[test]
fn writes_json_as_go_does() {
    let json = go_json(&"<a & b>\u{2028}\u{e9}").unwrap();
    let expected = "\"\\u003ca \\u0026 b\\u003e\\u2028\u{e9}\"";
    assert_eq!(String::from_utf8(json).unwrap(), expected);
}

const OK: &str = r#"{"ok":{"messages":[],"attributes":[],"events":[],"data":"AQI="}}"#;

/// Sends a message, after transactions that consumed 9 gas.
fn send<M: Message + prost::Name>(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    message: &M,
) -> Result<Any> {
    let router = Router::new(contracts, Some(0), 9);
    router.handle_wasm(ctx, &Any::pack(message)).unwrap()
}

fn store(ctx: &mut Context<'_>, contracts: &Contracts, code: Vec<u8>) -> u64 {
    let message = MsgStoreCode {
        sender: bech32(&SENDER),
        wasm_byte_code: code,
        instantiate_permission: None,
    };
    let response = send(ctx, contracts, &message).unwrap();
    let response = MsgStoreCodeResponse::decode(response.value.as_slice()).unwrap();
    response.code_id
}

fn new_contract(code_id: u64) -> MsgInstantiateContract {
    MsgInstantiateContract {
        sender: bech32(&SENDER),
        admin: bech32(&SENDER),
        code_id,
        label: "test".into(),
        msg: b"{}".to_vec(),
        funds: vec![],
    }
}

fn instantiate(ctx: &mut Context<'_>, contracts: &Contracts, code_id: u64) -> String {
    let response = send(ctx, contracts, &new_contract(code_id)).unwrap();
    let response = MsgInstantiateContractResponse::decode(response.value.as_slice()).unwrap();
    assert_eq!(response.data, [1, 2]);
    response.address
}

/// The keys and values that start with `prefix`.
fn stored(ctx: &mut Context<'_>, prefix: u8) -> Vec<(Vec<u8>, Vec<u8>)> {
    let entries = ctx.prefix_iter(STORE, &[prefix]).unwrap();
    entries.into_items().unwrap()
}

#[test]
fn stores_code_compressed_or_not() {
    use std::io::Write;

    with_chain(|ctx, contracts| {
        let plain = code(OK);
        assert_eq!(store(ctx, contracts, plain.clone()), 1);
        let before = ctx.gas.consumed();
        assert!(before >= 3 * plain.len() as u64);
        let mut gzip = flate2::write::GzEncoder::new(vec![], flate2::Compression::default());
        gzip.write_all(&plain).unwrap();
        assert_eq!(store(ctx, contracts, gzip.finish().unwrap()), 2);
        let [first, second] = [1, 2].map(|id| get_code(ctx, id).unwrap());
        assert_eq!(first, second);
        let event = &ctx.events.take()[0];
        let keys: Vec<_> = event.attributes.iter().map(|a| a.key.as_str()).collect();
        assert_eq!(keys, ["code_checksum", "code_id"]);
    });
}

#[test]
fn rejects_bad_code() {
    with_chain(|ctx, contracts| {
        for bad in [
            b"\0asm\x01\0\0\0".to_vec(),
            b"no".to_vec(),
            vec![0x1f, 0x8b, 8],
        ] {
            let message = MsgStoreCode {
                sender: bech32(&SENDER),
                wasm_byte_code: bad,
                instantiate_permission: None,
            };
            let error = send(ctx, contracts, &message).unwrap_err().error;
            assert_eq!((error.codespace, error.code), ("wasm", 2));
        }
        assert!(stored(ctx, 1).is_empty());
    });
}

#[test]
fn creates_and_migrates_a_contract() {
    with_chain(|ctx, contracts| {
        let old = store(ctx, contracts, code(OK));
        let new = store(ctx, contracts, code(&OK.replace("AQI=", "Aw==")));
        ctx.events.take();
        let address = instantiate(ctx, contracts, old);
        let events = ctx.events.take();
        let attributes = events[0].attributes.iter();
        let attributes: Vec<_> = attributes.map(|a| (&*a.key, &*a.value)).collect();
        assert_eq!(events[0].r#type, "instantiate");
        assert_eq!(
            attributes,
            [("_contract_address", &*address), ("code_id", "1")]
        );

        let contract = parse_address(&address, "contract").unwrap();
        let info = get_contract(ctx, &contract).unwrap();
        assert_eq!((info.code_id, info.label.as_str()), (old, "test"));
        // The height, and the gas of the block's earlier transactions.
        let position = [[0; 8], 9u64.to_be_bytes()].concat();
        let by_code = |id: u64| [&[6], &id.to_be_bytes()[..], &position, &contract].concat();
        assert_eq!(stored(ctx, 6), [(by_code(old), vec![])]);
        let by_creator = [&[9, 20], &SENDER[..], &position, &contract].concat();
        assert_eq!(stored(ctx, 9), [(by_creator, vec![])]);

        let mut migrate = MsgMigrateContract {
            sender: bech32(&RECIPIENT),
            contract: address.clone(),
            code_id: new,
            msg: b"{}".to_vec(),
        };
        let error = send(ctx, contracts, &migrate).unwrap_err().error;
        assert_eq!((error.codespace, error.code), ("sdk", 4));
        migrate.sender = bech32(&SENDER);
        send(ctx, contracts, &migrate).unwrap();
        assert_eq!(get_contract(ctx, &contract).unwrap().code_id, new);
        assert_eq!(stored(ctx, 6), [(by_code(new), vec![])]);
        let history: Vec<_> = stored(ctx, 5).into_iter().map(|(key, _)| key).collect();
        let entry = |n: u64| [&[5], &contract[..], &n.to_be_bytes()].concat();
        assert_eq!(history, [entry(1), entry(2)]);

        let update = MsgUpdateAdmin {
            sender: bech32(&SENDER),
            new_admin: bech32(&RECIPIENT),
            contract: address.clone(),
        };
        send(ctx, contracts, &update).unwrap();
        let mut clear = MsgClearAdmin {
            sender: bech32(&SENDER),
            contract: address,
        };
        assert!(send(ctx, contracts, &clear).is_err());
        clear.sender = bech32(&RECIPIENT);
        send(ctx, contracts, &clear).unwrap();
        assert_eq!(get_contract(ctx, &contract).unwrap().admin, "");
    });
}

#[test]
fn does_not_create_a_contract_twice() {
    with_chain(|ctx, contracts| {
        let id = store(ctx, contracts, code(OK));
        assert_ne!(
            instantiate(ctx, contracts, id),
            instantiate(ctx, contracts, id)
        );
        let MsgInstantiateContract {
            sender,
            admin,
            code_id,
            label,
            msg,
            funds,
        } = new_contract(id);
        let message = MsgInstantiateContract2 {
            sender,
            admin,
            code_id,
            label,
            msg,
            funds,
            salt: vec![1],
            fix_msg: false,
        };
        send(ctx, contracts, &message).unwrap();
        let error = send(ctx, contracts, &message).unwrap_err().error;
        assert_eq!((error.codespace, error.code), ("wasm", 15));
    });
}

#[test]
fn contracts_of_governance_may_use_any_code() {
    with_chain(|ctx, contracts| {
        // A contract that creates one from the code 1.
        let creates = r#"{"ok":{"messages":[{"id":0,"msg":{"wasm":{"instantiate":{"admin":null,"code_id":1,"msg":"e30=","funds":[],"label":"inner"}}},"gas_limit":null,"reply_on":"never"}],"attributes":[],"events":[],"data":null}}"#;
        for code in [code(OK), code(creates)] {
            let nobody = manage::AccessConfig {
                permission: 1,
                ..manage::AccessConfig::default()
            };
            let message = MsgStoreCode {
                sender: bech32(&SENDER),
                wasm_byte_code: code,
                instantiate_permission: Some(nobody),
            };
            send(ctx, contracts, &message).unwrap();
        }
        let mut message = new_contract(2);
        let error = send(ctx, contracts, &message).unwrap_err().error;
        assert_eq!((error.codespace, error.code), ("sdk", 4));
        message.sender = bech32(&x_auth::module_address("gov"));
        send(ctx, contracts, &message).unwrap();
        assert_eq!(stored(ctx, 2).len(), 2);
    });
}

#[test]
fn does_not_take_a_used_account() {
    with_chain(|ctx, contracts| {
        let id = store(ctx, contracts, code(OK));
        // The first contract's address, from a run that is undone.
        let branch = ctx.branch();
        let address = instantiate(ctx, contracts, id);
        ctx.discard(branch);
        let address = parse_address(&address, "contract").unwrap();
        let mut account = x_auth::new_account_with_address(ctx, &address).unwrap();
        x_auth::set_account(ctx, &account).unwrap();
        let branch = ctx.branch();
        instantiate(ctx, contracts, id);
        ctx.discard(branch);
        account.base_mut().sequence = 1;
        x_auth::set_account(ctx, &account).unwrap();
        let error = send(ctx, contracts, &new_contract(id)).unwrap_err().error;
        assert_eq!((error.codespace, error.code), ("wasm", 3));
    });
}

fn governance() -> String {
    bech32(&x_auth::module_address("gov"))
}

/// The error's codespace, code and text.
fn refused(result: Result<Any>) -> (&'static str, u32, String) {
    let error = result.unwrap_err().error;
    (error.codespace, error.code, error.log)
}

/// The only event's kind and attributes.
fn only_event(ctx: &mut Context<'_>) -> (String, Vec<(String, String)>) {
    let events = ctx.events.take();
    assert_eq!(events.len(), 1, "{events:?}");
    let attributes = events[0].attributes.iter();
    let attributes = attributes.map(|a| (a.key.clone(), a.value.clone()));
    (events[0].r#type.clone(), attributes.collect())
}

fn pairs(attributes: &[(&str, &str)]) -> Vec<(String, String)> {
    let owned = |&(key, value): &(&str, &str)| (key.to_owned(), value.to_owned());
    attributes.iter().map(owned).collect()
}

#[test]
fn changes_who_may_instantiate_a_code() {
    with_chain(|ctx, contracts| {
        let id = store(ctx, contracts, code(OK));
        let allow = |sender: &[u8], permission, addresses: Vec<String>| {
            let access = manage::AccessConfig {
                permission,
                addresses,
            };
            MsgUpdateInstantiateConfig {
                sender: bech32(sender),
                code_id: id,
                new_instantiate_permission: Some(access),
            }
        };
        ctx.events.take();
        let addresses = [&SENDER, &RECIPIENT].map(|a| bech32(a));
        let message = allow(&SENDER, manage::ANY_OF_ADDRESSES, addresses.to_vec());
        send(ctx, contracts, &message).unwrap();
        let both = addresses.join(",");
        let expected = pairs(&[
            ("code_permission", "AnyOfAddresses"),
            ("code_id", "1"),
            ("authorized_addresses", &both),
        ]);
        let kind = "update_code_access_config".to_owned();
        assert_eq!(only_event(ctx), (kind, expected));

        let message = allow(&RECIPIENT, manage::NOBODY, vec![]);
        let refusal = refused(send(ctx, contracts, &message));
        assert_eq!((refusal.0, refusal.1), ("sdk", 4));
        send(ctx, contracts, &allow(&SENDER, manage::NOBODY, vec![])).unwrap();
        assert!(send(ctx, contracts, &new_contract(id)).is_err());

        // The chain's default limits what a code's owner may allow.
        let mut params = manage::Params::load(ctx).unwrap();
        for (default, permission, addresses, allowed) in [
            (manage::NOBODY, manage::NOBODY, vec![], true),
            (manage::NOBODY, manage::EVERYBODY, vec![], false),
            (manage::ANY_OF_ADDRESSES, manage::EVERYBODY, vec![], false),
            (
                manage::ANY_OF_ADDRESSES,
                manage::ANY_OF_ADDRESSES,
                vec![bech32(&RECIPIENT)],
                true,
            ),
            (manage::EVERYBODY, manage::EVERYBODY, vec![], true),
        ] {
            params.instantiate_default_permission = default;
            params.save(ctx).unwrap();
            let mut message = allow(&SENDER, permission, addresses);
            let result = send(ctx, contracts, &message);
            assert_eq!(result.is_ok(), allowed, "{default} {permission}");
            message.sender = governance();
            send(ctx, contracts, &message).unwrap();
        }
    });
}

#[test]
fn changes_a_contract_s_label() {
    with_chain(|ctx, contracts| {
        let id = store(ctx, contracts, code(OK));
        let contract = instantiate(ctx, contracts, id);
        let address = parse_address(&contract, "contract").unwrap();
        ctx.events.take();
        let mut message = MsgUpdateContractLabel {
            sender: bech32(&RECIPIENT),
            new_label: "new".into(),
            contract: contract.clone(),
        };
        let refusal = refused(send(ctx, contracts, &message));
        let log = "can not modify contract: unauthorized";
        assert_eq!(refusal, ("sdk", 4, log.into()));
        message.sender = bech32(&SENDER);
        send(ctx, contracts, &message).unwrap();
        assert_eq!(get_contract(ctx, &address).unwrap().label, "new");
        let attributes = pairs(&[("_contract_address", &contract), ("new_label", "new")]);
        assert_eq!(
            only_event(ctx),
            ("update_contract_label".into(), attributes)
        );
    });
}

#[test]
fn governance_pins_codes() {
    with_chain(|ctx, contracts| {
        let [one, two] = [(); 2].map(|()| store(ctx, contracts, code(OK)));
        ctx.events.take();
        let mut pin = MsgPinCodes {
            authority: bech32(&SENDER),
            code_ids: vec![two],
        };
        assert_eq!(refused(send(ctx, contracts, &pin)).1, 14);
        pin.authority = governance();
        let before = ctx.gas.consumed();
        send(ctx, contracts, &pin).unwrap();
        assert!(ctx.gas.consumed() - before > 500_000);
        let attributes = pairs(&[("code_id", "2")]);
        assert_eq!(only_event(ctx), ("pin_code".into(), attributes.clone()));
        assert_eq!(stored(ctx, 7), [(wasmd::pin_key(two), vec![1])]);
        let [plain, pinned] = [one, two].map(|id| setup_cost(ctx, id).unwrap());
        assert_eq!((plain, pinned), (60_000, 2_000));

        pin.code_ids = vec![one, 9];
        let missing = refused(send(ctx, contracts, &pin));
        assert_eq!(missing, ("wasm", 28, "code id 9: no such code".into()));
        ctx.events.take();
        let unpin = MsgUnpinCodes {
            authority: governance(),
            code_ids: vec![two],
        };
        send(ctx, contracts, &unpin).unwrap();
        assert_eq!(only_event(ctx), ("unpin_code".into(), attributes));
        assert!(!is_pinned(ctx, two).unwrap());

        for (ids, log) in [
            (vec![], "empty code ids"),
            (vec![1, 2, 1], "duplicate code ids"),
            (
                (1..=51).collect(),
                "total number of code ids is greater than 50",
            ),
        ] {
            pin.code_ids = ids;
            let log = format!("{log}: invalid request");
            assert_eq!(pin.validate().unwrap_err().log, log);
        }
    });
}

#[test]
fn governance_calls_a_contract() {
    with_chain(|ctx, contracts| {
        let id = store(ctx, contracts, code(OK));
        let contract = instantiate(ctx, contracts, id);
        ctx.events.take();
        let mut message = MsgSudoContract {
            authority: bech32(&SENDER),
            contract: contract.clone(),
            msg: b"{}".to_vec(),
        };
        let log = format!(
            "invalid authority; expected {}, got {}: invalid",
            governance(),
            message.authority
        );
        let refusal = refused(send(ctx, contracts, &message));
        assert_eq!(refusal, ("wasm", 14, log));
        message.authority = governance();
        let response = send(ctx, contracts, &message).unwrap();
        let response = MsgSudoContractResponse::decode(response.value.as_slice()).unwrap();
        assert_eq!(response.data, [1, 2]);
        let attributes = pairs(&[("_contract_address", &contract)]);
        assert_eq!(only_event(ctx), ("sudo".into(), attributes));

        let fails = store(ctx, contracts, code(r#"{"error":"no"}"#));
        let mut info = get_contract(ctx, &parse_address(&contract, "").unwrap()).unwrap();
        info.code_id = fails;
        let key = [&[2][..], &parse_address(&contract, "").unwrap()].concat();
        ctx.set(STORE, key, info.encode_to_vec()).unwrap();
        let refusal = refused(send(ctx, contracts, &message));
        let log = "no: execute wasm contract failed";
        assert_eq!(refusal, ("wasm", 5, log.into()));
    });
}

#[test]
fn stores_code_and_uses_it() {
    with_chain(|ctx, contracts| {
        let nobody = manage::AccessConfig {
            permission: manage::NOBODY,
            ..manage::AccessConfig::default()
        };
        let mut create = MsgStoreAndInstantiateContract {
            authority: bech32(&SENDER),
            wasm_byte_code: code(OK),
            instantiate_permission: Some(nobody.clone()),
            label: "test".into(),
            msg: b"{}".to_vec(),
            ..MsgStoreAndInstantiateContract::default()
        };
        // Not even its owner may use the code, unless it is governance.
        assert_eq!(refused(send(ctx, contracts, &create)).1, 4);
        create.authority = governance();
        let response = send(ctx, contracts, &create).unwrap();
        let response = response.value.as_slice();
        let created = MsgStoreAndInstantiateContractResponse::decode(response).unwrap();
        assert_eq!(created.data, [1, 2]);
        let address = parse_address(&created.address, "contract").unwrap();
        assert_eq!(get_contract(ctx, &address).unwrap().admin, "");

        let mut migrate = MsgStoreAndMigrateContract {
            authority: bech32(&SENDER),
            wasm_byte_code: code(&OK.replace("AQI=", "Aw==")),
            instantiate_permission: None,
            contract: created.address,
            msg: b"{}".to_vec(),
        };
        assert_eq!(refused(send(ctx, contracts, &migrate)).1, 4);
        migrate.authority = governance();
        let response = send(ctx, contracts, &migrate).unwrap();
        let response = response.value.as_slice();
        let migrated = MsgStoreAndMigrateContractResponse::decode(response).unwrap();
        assert_eq!(migrated.data, [3]);
        let info = get_contract(ctx, &address).unwrap();
        assert_eq!(info.code_id, migrated.code_id);
        let code = get_code(ctx, migrated.code_id).unwrap();
        assert_eq!(code.code_hash, migrated.checksum);
    });
}

#[test]
fn governance_changes_who_may_upload() {
    with_chain(|ctx, contracts| {
        let [one, two, three] = [1, 2, 3].map(|n| bech32(&[n; 20]));
        let mut add = MsgAddCodeUploadParamsAddresses {
            authority: governance(),
            addresses: vec![three.clone(), one.clone()],
        };
        let refusal = refused(send(ctx, contracts, &add));
        assert_eq!(refusal, ("wasm", 14, "permission: invalid".into()));

        let uploaders = |ctx: &mut Context<'_>| {
            let params = manage::Params::load(ctx).unwrap();
            params.code_upload_access.unwrap().addresses
        };
        let mut params = manage::Params::load(ctx).unwrap();
        params.code_upload_access = Some(manage::AccessConfig {
            permission: manage::ANY_OF_ADDRESSES,
            addresses: vec![two.clone(), one.clone()],
        });
        params.save(ctx).unwrap();
        send(ctx, contracts, &add).unwrap();
        assert_eq!(uploaders(ctx), [two.clone(), one.clone(), three.clone()]);
        let remove = MsgRemoveCodeUploadParamsAddresses {
            authority: governance(),
            addresses: vec![one, bech32(&[4; 20])],
        };
        send(ctx, contracts, &remove).unwrap();
        assert_eq!(uploaders(ctx), [two, three]);
        add.authority = bech32(&SENDER);
        assert_eq!(refused(send(ctx, contracts, &add)).1, 14);
    });
}

fn packet() -> Packet {
    let port = format!("wasm.{}", bech32(&CONTRACT));
    Packet {
        sequence: 3,
        source_port: port.clone(),
        source_channel: "channel-1".into(),
        destination_port: port,
        destination_channel: "channel-2".into(),
        data: b"{}".to_vec(),
        timeout_height: None,
        timeout_timestamp: 9,
    }
}

/// The acknowledgement by a contract that returns `response`, and the
/// attributes of the last event.
fn receive(response: &str) -> (sdk::Result<Option<Acknowledgement>>, Vec<(String, String)>) {
    with_contract(response, |ctx, router| {
        let ack = router.receive_packet(ctx, &packet(), &bech32(&SENDER));
        let event = ctx.events.take().pop();
        let attributes = event.map(|event| event.attributes).unwrap_or_default();
        let attributes = attributes.into_iter().map(|a| (a.key, a.value));
        (ack, attributes.collect())
    })
}

#[test]
fn contracts_acknowledge_packets() {
    let response = r#"{"ok":{"acknowledgement":"MQ==","messages":[],"attributes":[],"events":[]}}"#;
    let (ack, attributes) = receive(response);
    let ack = ack.unwrap().unwrap();
    assert!(ack.success);
    assert_eq!(ack.bytes, b"1");
    let expected = [
        ("module".to_owned(), "wasm".to_owned()),
        ("_contract_address".to_owned(), bech32(&CONTRACT)),
        ("success".to_owned(), "true".to_owned()),
    ];
    assert_eq!(attributes, expected);
}

#[test]
fn reports_a_contract_s_error_to_the_other_chain() {
    let (ack, attributes) = receive(r#"{"error":"no <thanks>"}"#);
    let ack = ack.unwrap().unwrap();
    assert!(!ack.success);
    let expected = br#"{"error":"no \u003cthanks\u003e"}"#;
    assert_eq!(ack.bytes, expected);
    assert_eq!(attributes.len(), 3);

    // What a message that the contract sends fails with is redacted.
    let (ack, attributes) = receive(
        r#"{"ok":{"acknowledgement":"MQ==","attributes":[],"events":[],"messages":[{"id":0,"msg":
        {"ibc":{"send_packet":{"channel_id":"","data":"","timeout":{"timestamp":"5"}}}},
        "gas_limit":null,"reply_on":"never"}]}}"#,
    );
    let expected =
        br#"{"error":"ABCI error: wasm/17: error handling packet: see events for details"}"#;
    assert_eq!(ack.unwrap().unwrap().bytes, expected);
    let expected = "ibc not supported: unsupported for this contract";
    assert_eq!(attributes[3], ("error".to_owned(), expected.to_owned()));
}

#[test]
fn contracts_can_acknowledge_a_packet_later() {
    let response = r#"{"ok":{"acknowledgement":null,"messages":[],"attributes":[],"events":[]}}"#;
    with_contract(response, |ctx, router| {
        let ack = router.receive_packet(ctx, &packet(), &bech32(&SENDER));
        assert!(ack.unwrap().is_none());
        let port = &packet().destination_port;
        let key = [
            b"\x11",
            port.as_bytes(),
            b"\0\0\0\x09channel-2\0\0\0\0\0\0\0\x03",
        ]
        .concat();
        let stored = ctx.get(STORE, &key).unwrap().unwrap();
        assert_eq!(Packet::decode(&*stored).unwrap().data, packet().data);
        // The timeout height, which Go always writes.
        assert!(stored.windows(3).any(|bytes| bytes == [0x3a, 0, 0x40]));

        let write = |ctx: &mut Context<'_>, sequence| {
            let message = serde_json::json!({ "write_acknowledgement": {
                "channel_id": "channel-2", "packet_sequence": sequence, "ack": { "data": "ZG9uZQ==" },
            }});
            let message = go_json::read_as(message.to_string().as_bytes()).unwrap();
            packets::dispatch(ctx, router.contracts, port, message)
                .map_err(|e| (e.error.codespace, e.error.code))
        };
        assert_eq!(write(ctx, 4).unwrap_err(), ("wasm", 14));
        assert_eq!(write(ctx, 3).unwrap_err().0, "channel");
        let channel = Channel {
            state: State::Open.into(),
            ..Channel::default()
        };
        x_ibc::channel::set_channel(ctx, port, "channel-2", &channel).unwrap();
        write(ctx, 3).unwrap();
        assert!(x_ibc::channel::has_packet_acknowledgement(ctx, port, "channel-2", 3).unwrap());
        assert_eq!(write(ctx, 3).unwrap_err(), ("wasm", 14));
    });
}

#[test]
fn contracts_choose_the_version_of_a_channel() {
    let port = format!("wasm.{}", bech32(&CONTRACT));
    let counterparty = Counterparty::default();
    let ask = |response: &str, version: &str| {
        let proposal = Proposal {
            port: &port,
            id: "channel-2",
            hop: "connection-1",
            ordering: 1,
            counterparty: &counterparty,
            version,
        };
        with_contract(response, |ctx, router| {
            [
                router.channel_open_init(ctx, &proposal),
                router.channel_open_try(ctx, &proposal),
            ]
            .map(|answer| answer.map_err(|e| e.code))
        })
    };
    let [version, other] = ["mine", "theirs"].map(|v| Ok(v.to_owned()));
    let answers = ask(r#"{"ok":{"version":"mine"}}"#, "theirs");
    assert_eq!(answers, [version.clone(), version]);
    assert_eq!(ask(r#"{"ok":null}"#, "theirs"), [other.clone(), other]);
    assert_eq!(ask(r#"{"ok":null}"#, ""), [Err(12), Ok(String::new())]);
    assert_eq!(ask(r#"{"error":"no"}"#, "theirs"), [Err(5), Err(5)]);
}

#[test]
fn tells_contracts_about_their_channels() {
    let port = &format!("wasm.{}", bech32(&CONTRACT));
    let response = r#"{"ok":{"messages":[],"attributes":[{"key":"a","value":"b"}],"events":[]}}"#;
    with_contract(response, |ctx, router| {
        let error = router.channel_open_ack(ctx, port, "channel-2").unwrap_err();
        assert_eq!((error.codespace, error.code), ("channel", 3));
        let channel = Channel::default();
        x_ibc::channel::set_channel(ctx, port, "channel-2", &channel).unwrap();
        router.channel_open_ack(ctx, port, "channel-2").unwrap();
        router.channel_open_confirm(ctx, port, "channel-2").unwrap();
        router.channel_close_init(ctx, port, "channel-2").unwrap();
        router
            .channel_close_confirm(ctx, port, "channel-2")
            .unwrap();
        assert_eq!(ctx.events.take().len(), 4);
    });
    with_contract(r#"{"error":"no"}"#, |ctx, router| {
        let channel = Channel::default();
        x_ibc::channel::set_channel(ctx, port, "channel-2", &channel).unwrap();
        let error = router.channel_close_init(ctx, port, "channel-2");
        assert_eq!(error.unwrap_err().code, 5);
    });
}

#[test]
fn does_not_receive_a_packet_when_the_contract_crashes() {
    // The response cannot be read as one that wasmvm accepts.
    let payload = "A".repeat(4 * (MAX_PAYLOAD / 3 + 1));
    let (ack, _) = receive(&format!(
        r#"{{"ok":{{"acknowledgement":"MQ==","attributes":[],"events":[],"messages":[{{"id":0,
        "payload":"{payload}","msg":{{"bank":{{"send":{{"to_address":"","amount":[]}}}}}},
        "gas_limit":null,"reply_on":"never"}}]}}}}"#
    ));
    assert!(ack.unwrap_err().is_panic());
}

#[test]
fn tells_contracts_what_became_of_a_packet() {
    let done = r#"{"ok":{"messages":[],"attributes":[],"events":[]}}"#;
    with_contract(done, |ctx, router| {
        let relayer = &bech32(&SENDER);
        router
            .acknowledge_packet(ctx, &packet(), b"1", relayer)
            .unwrap();
        router.time_out_packet(ctx, &packet(), relayer).unwrap();
    });
    with_contract(r#"{"error":"no"}"#, |ctx, router| {
        let relayer = &bech32(&SENDER);
        let error = router.time_out_packet(ctx, &packet(), relayer).unwrap_err();
        assert_eq!((error.codespace, error.code), ("wasm", 5));
        assert_eq!(error.log, "on timeout: no: execute wasm contract failed");
    });
}

/// Runs `test` with a transfer of the contract that asks for callbacks, on an
/// open channel. The contract returns `response`.
fn with_callback(
    response: &str,
    memo: &str,
    test: impl FnOnce(&mut Context<'_>, Router<'_>, &Packet, &PacketData),
) {
    with_contract(response, |ctx, router| {
        let channel = Channel {
            state: State::Open.into(),
            version: "ics20-1".into(),
            ..Channel::default()
        };
        let packet = Packet {
            source_port: "transfer".into(),
            destination_port: "transfer".into(),
            ..packet()
        };
        for id in [&packet.source_channel, &packet.destination_channel] {
            x_ibc::channel::set_channel(ctx, "transfer", id, &channel).unwrap();
        }
        let data = PacketData {
            sender: bech32(&CONTRACT),
            memo: memo.replace("ADDRESS", &bech32(&CONTRACT)),
            ..PacketData::default()
        };
        test(ctx, router, &packet, &data);
    });
}

const SOURCE: &str = r#"{"src_callback":{"address":"ADDRESS","gas_limit":"200000"}}"#;
const DESTINATION: &str = r#"{"dest_callback":{"address":"ADDRESS"}}"#;
const NOTED: &str =
    r#"{"ok":{"messages":[],"attributes":[{"key":"noted","value":"yes"}],"events":[]}}"#;

/// The events' types, and the result and error of the last one.
fn reported(ctx: &mut Context<'_>) -> (Vec<String>, String, Option<String>) {
    let events = ctx.events.take();
    let find = |key: &str| {
        let mut attributes = events.last().unwrap().attributes.iter();
        attributes.find(|a| a.key == key).map(|a| a.value.clone())
    };
    let (result, error) = (find("callback_result").unwrap(), find("callback_error"));
    let kinds = events.into_iter().map(|event| event.r#type).collect();
    (kinds, result, error)
}

#[test]
fn contracts_are_called_about_their_transfers() {
    with_callback(NOTED, SOURCE, |ctx, router, packet, data| {
        for ack in [Some(&b"1"[..]), None] {
            callbacks::settle_packet(
                ctx,
                router,
                callbacks::Path::Channels,
                packet,
                data,
                ack,
                &bech32(&SENDER),
            )
            .unwrap();
            let (kinds, result, error) = reported(ctx);
            assert_eq!(kinds, ["wasm", "ibc_src_callback"]);
            assert_eq!((result.as_str(), error), ("success", None));
        }

        // Sending only checks who sends.
        callbacks::send_packet(ctx, callbacks::Path::Channels, packet, data).unwrap();
        assert_eq!(reported(ctx).0, ["ibc_src_callback"]);
        let mut others = data.clone();
        others.sender = bech32(&SENDER);
        let error =
            callbacks::send_packet(ctx, callbacks::Path::Channels, packet, &others).unwrap_err();
        assert_eq!((error.codespace, error.code), ("wasm", 5));
    });
    with_callback(r#"{"error":"no"}"#, SOURCE, |ctx, router, packet, data| {
        callbacks::settle_packet(
            ctx,
            router,
            callbacks::Path::Channels,
            packet,
            data,
            None,
            &bech32(&SENDER),
        )
        .unwrap();
        let (kinds, result, error) = reported(ctx);
        assert_eq!(kinds, ["ibc_src_callback"]);
        assert_eq!(result, "failure");
        let expected = "on source chain callback timeout: no: execute wasm contract failed";
        assert_eq!(error.unwrap(), expected);
    });
}

/// Transfers over IBC v2 have no channels that the middleware could read.
#[test]
fn contracts_are_called_without_channels() {
    let path = callbacks::Path::Clients;
    let with_response =
        |response: &str,
         memo: &str,
         check: &dyn Fn(&mut Context<'_>, Router<'_>, &Packet, &PacketData)| {
            with_contract(response, |ctx, router| {
                let data = PacketData {
                    sender: bech32(&CONTRACT),
                    memo: memo.replace("ADDRESS", &bech32(&CONTRACT)),
                    ..PacketData::default()
                };
                check(ctx, router, &packet(), &data);
            });
        };
    with_response(NOTED, SOURCE, &|ctx, router, packet, data| {
        for ack in [Some(&b"1"[..]), None] {
            let relayer = &bech32(&SENDER);
            callbacks::settle_packet(ctx, router, path, packet, data, ack, relayer).unwrap();
            let (kinds, result, error) = reported(ctx);
            assert_eq!(kinds, ["wasm", "ibc_src_callback"]);
            assert_eq!((result.as_str(), error), ("success", None));
        }
        callbacks::send_packet(ctx, path, packet, data).unwrap();
        assert_eq!(reported(ctx).0, ["ibc_src_callback"]);
    });
    for (response, is_accepted) in [(NOTED, true), (r#"{"error":"no"}"#, false)] {
        with_response(response, DESTINATION, &|ctx, router, packet, data| {
            let result = callbacks::receive_packet(ctx, router, path, packet, data, b"1");
            assert_eq!(result.unwrap().is_ok(), is_accepted);
            assert_eq!(reported(ctx).0.last().unwrap(), "ibc_dest_callback");
        });
    }
}

#[test]
fn contracts_can_refuse_what_is_received_for_them() {
    let receive = |response: &str, expected: Option<u32>| {
        with_callback(response, DESTINATION, |ctx, router, packet, data| {
            let result = callbacks::receive_packet(
                ctx,
                router,
                callbacks::Path::Channels,
                packet,
                data,
                b"1",
            )
            .unwrap();
            assert_eq!(result.err().map(|e| e.code), expected);
            let (kinds, ..) = reported(ctx);
            assert_eq!(kinds.last().unwrap(), "ibc_dest_callback");
        });
    };
    receive(NOTED, None);
    receive(r#"{"error":"no"}"#, Some(5));
    let invalid = r#"{"dest_callback":{}}"#;
    with_callback(NOTED, invalid, |ctx, router, packet, data| {
        let result =
            callbacks::receive_packet(ctx, router, callbacks::Path::Channels, packet, data, b"1")
                .unwrap();
        assert_eq!(result.unwrap_err().code, 8);
        assert!(ctx.events.take().is_empty());
    });
}

#[test]
fn callbacks_have_their_own_gas_limit() {
    let settle = |ctx: &mut Context<'_>, router: Router<'_>, packet: &Packet, data: &PacketData| {
        let relayer = bech32(&SENDER);
        unwind::scope(|| {
            callbacks::settle_packet(
                ctx,
                router,
                callbacks::Path::Channels,
                packet,
                data,
                None,
                &relayer,
            )
        })
    };
    // Loading the contract costs 60000.
    let low = r#"{"src_callback":{"address":"ADDRESS","gas_limit":"50000"}}"#;
    with_callback(NOTED, low, |ctx, router, packet, data| {
        ctx.gas = GasMeter::new(1_000_000);
        let (result, unwound) = settle(ctx, router, packet, data);
        assert!(unwound.is_none());
        result.unwrap();
        assert!((50_000..60_000).contains(&ctx.gas.consumed()));
        let (kinds, result, error) = reported(ctx);
        assert_eq!(kinds, ["ibc_src_callback"]);
        assert_eq!(result, "failure");
        let expected = "ibc timeout_packet callback out of gas: callback out of gas";
        assert_eq!(error.unwrap(), expected);
    });
    // The transaction has less left than the callback may use.
    with_callback(NOTED, SOURCE, |ctx, router, packet, data| {
        ctx.gas = GasMeter::new(50_000);
        let (_, unwound) = settle(ctx, router, packet, data);
        assert!(matches!(unwound, Some(Unwind::OutOfGas)));
        settle_out_of_gas(&mut ctx.gas);
        assert_eq!(ctx.gas.consumed(), 50_000);
    });
}

// All three values come from the Gaia v29 keeper's runtime gas conversions.
#[test]
fn runtime_gas_matches_the_gaia_keeper_boundaries() {
    with_chain(|ctx, _| {
        ctx.gas = GasMeter::new(u64::MAX / 2);
        ctx.gas.consume(3, "setup").unwrap();
        assert_eq!(vm_gas_left(ctx).unwrap(), 18_446_744_073_708_991_616);
        ctx.gas = GasMeter::new(u64::MAX);
        ctx.gas.consume(u64::MAX - 1, "setup").unwrap();
        assert_eq!(vm_gas_left(ctx).unwrap(), u64::MAX);
        ctx.gas.consume(1, "setup").unwrap();
        assert_eq!(vm_gas_left(ctx).unwrap(), 0);
        ctx.gas = GasMeter::new(u64::MAX / GAS_MULTIPLIER + 1);
        let error = sdk::error::recover(|| vm_gas_left(ctx)).unwrap_err();
        assert!(error.is_panic());
        assert!(error.log.contains("ToWasmVMGas"));

        ctx.gas = GasMeter::new(2);
        consume_vm_gas(ctx, GAS_MULTIPLIER + 1).unwrap();
        assert_eq!(ctx.gas.consumed(), 1);
        let (_, unwound) = unwind::scope(|| consume_vm_gas(ctx, GAS_MULTIPLIER));
        assert!(unwound.is_some());
        assert_eq!(settle_out_of_gas(&mut ctx.gas), (AT_THE_LIMIT, 2));
    });
}

#[test]
fn subquery_settles_uncapped_gas_and_discards_child_state() {
    let request = br#"{"bank":{"all_balances":{"address":"cosmos1test"}}}"#;
    with_chain(|ctx, _| {
        ctx.events.take();
        ctx.events
            .emit(sdk::event::event("parent", [("source", "query")]));
        ctx.set(STORE, b"probe".to_vec(), b"parent".to_vec())
            .unwrap();
        let depth = ctx.multistore().depth();
        let mut used = 0;
        ctx.gas = GasMeter::new(100_000);
        ctx.gas.consume(11, "setup").unwrap();
        let response = query::sub_query(ctx, request, 50_001 * GAS_MULTIPLIER - 1, |child, _| {
            assert_eq!(child.gas.limit(), Some(50_000));
            assert_eq!(child.gas.consumed(), 0);
            assert_eq!(
                child.get(STORE, b"probe").unwrap(),
                Some(b"parent".to_vec())
            );
            child
                .set(STORE, b"probe".to_vec(), b"child".to_vec())
                .unwrap();
            child
                .events
                .emit(sdk::event::event("child", [("source", "query")]));
            used = child.gas.consumed();
            Ok(b"{}".to_vec())
        });
        assert!(response.is_ok());
        assert!(used > 0);
        assert_eq!(ctx.gas.consumed(), 11 + used);
        assert_eq!(ctx.multistore().depth(), depth);
        assert_eq!(only_event(ctx).0, "parent");
        assert_eq!(ctx.get(STORE, b"probe").unwrap(), Some(b"parent".to_vec()));

        for limit in [3, 4] {
            ctx.gas = GasMeter::new(limit);
            ctx.gas.consume(1, "setup").unwrap();
            let error = query::sub_query(ctx, request, 2 * GAS_MULTIPLIER, |child, _| {
                assert!(child.gas.consume(3, "plugin").is_err());
                Ok(vec![])
            });
            assert!(error.is_err());
            assert_eq!(ctx.gas.limit(), Some(limit));
            assert_eq!(ctx.gas.consumed(), 4);
            assert_eq!(
                ctx.gas.first_out_of_gas(),
                (limit == 3).then_some(("contract sub-query", 4))
            );
            assert_eq!(ctx.multistore().depth(), depth);
        }
    });
}

#[test]
fn bad_custom_event_keeps_the_module_event_and_discards_the_custom_group() {
    let response = r#"{"ok":{"messages":[],"attributes":[{"key":"action","value":"test"}],"events":[{"type":"valid","attributes":[]},{"type":"bad","attributes":[{"key":" _reserved","value":"no"}]}],"data":null}}"#;
    execute(response, 1_000_000, |ctx, result, unwound| {
        assert!(unwound.is_none());
        let error = result.unwrap_err().error;
        assert_eq!(error.codespace, "wasm");
        assert_eq!(error.code, 21);
        let events: Vec<_> = ctx.events.take().into_iter().map(|e| e.r#type).collect();
        assert_eq!(
            events,
            ["coin_spent", "coin_received", "transfer", "execute", "wasm"]
        );
    });
}

// A submessage uses an isolated meter only below Limit()-GasConsumed().
// The parent trace distinguishes a child settlement from individual bank
// operations even when both happen to charge the same total.
#[test]
fn submessage_gas_isolated_strictly_below_the_remaining_budget() {
    for (parent, requested, isolated) in [
        (Some(200_000), 1, true),
        (Some(200_000), 199_992, true),
        (Some(200_000), 199_993, false),
        (None, u64::MAX - 8, true),
        (None, u64::MAX - 7, false),
        (None, u64::MAX, false),
    ] {
        with_chain(|ctx, contracts| {
            let raw = serde_json::to_vec(&serde_json::json!({"ok":{
                "messages":[{"id":1,"msg":{"bank":{"send":{
                    "to_address":bech32(&RECIPIENT),
                    "amount":[{"denom":"uatom","amount":"1"}]
                }}},"gas_limit":requested,"reply_on":"never"}]
            }}))
            .unwrap();
            let response = response::read::<Response>(&raw).unwrap().unwrap().unwrap();
            ctx.gas = parent.map_or_else(GasMeter::infinite, GasMeter::new);
            ctx.gas.consume(7, "prior").unwrap();
            ctx.gas.record_charges();
            let depth = ctx.multistore().depth();
            let outcome = Router::new(contracts, Some(0), 9).dispatch_submessages(
                ctx,
                &SENDER,
                "",
                response.messages.0,
            );
            assert_eq!(ctx.multistore().depth(), depth);
            let trace = ctx.gas.take_charges();
            if requested == 1 {
                assert_eq!(outcome.unwrap_err().error.code, 11);
                assert_eq!(ctx.gas.consumed(), 8);
                assert_eq!(trace, [(1, "Sub-Message OutOfGas panic")]);
                assert!(ctx.gas.first_out_of_gas().is_none());
                assert_eq!(balance(ctx, &SENDER), "100");
                assert_eq!(balance(ctx, &RECIPIENT), "0");
                return;
            }
            outcome.unwrap();
            let total = ctx.gas.consumed() - 7;
            assert!(total > 0);
            assert_eq!(
                trace == [(total, "From limited Sub-Message")],
                isolated,
                "{parent:?} {requested}"
            );
            assert_eq!(balance(ctx, &RECIPIENT), "1");
        });
    }
}

#[test]
fn recovered_child_oog_bills_raw_usage_above_its_cap() {
    with_chain(|ctx, _contracts| {
        ctx.gas = GasMeter::new(1_000);
        ctx.gas.consume(100, "prior").unwrap();
        ctx.gas.record_charges();
        let limit = LimitedGas::select(ctx.gas.limit(), ctx.gas.consumed(), Some(10)).unwrap();

        let (result, unwound) = unwind::scope(|| {
            messages::with_gas_limit::<()>(ctx, limit, |ctx| {
                let (_, child_unwound) = unwind::scope(|| {
                    assert!(ctx.gas.consume(11, "child work").is_err());
                });
                assert_eq!(child_unwound, Some(Unwind::OutOfGas));
                Err(sdk::error::internal("child recovered its gas panic").into())
            })
        });

        assert!(unwound.is_none());
        assert_eq!(
            result.unwrap_err().error.log,
            "child recovered its gas panic"
        );
        assert_eq!(ctx.gas.consumed(), 111);
        assert_eq!(ctx.gas.take_charges(), [(11, "From limited Sub-Message")]);
        assert!(ctx.gas.first_out_of_gas().is_none());
    });
}

#[test]
fn recovered_child_oog_parent_settlement_retries_with_the_child_cap() {
    with_chain(|ctx, _contracts| {
        ctx.gas = GasMeter::new(100);
        ctx.gas.consume(85, "prior").unwrap();
        ctx.gas.record_charges();
        let limit = LimitedGas::select(ctx.gas.limit(), ctx.gas.consumed(), Some(10)).unwrap();

        let (result, unwound) = unwind::scope(|| {
            messages::with_gas_limit::<()>(ctx, limit, |ctx| {
                let (_, child_unwound) = unwind::scope(|| {
                    assert!(ctx.gas.consume(20, "child work").is_err());
                });
                assert_eq!(child_unwound, Some(Unwind::OutOfGas));
                Err(sdk::error::internal("child recovered its gas panic").into())
            })
        });

        assert_eq!(unwound, Some(Unwind::OutOfGas));
        let error = result.unwrap_err().error;
        assert_eq!((error.codespace, error.code), ("sdk", 11));
        assert_eq!(ctx.gas.consumed(), 115);
        assert_eq!(
            ctx.gas.take_charges(),
            [
                (20, "From limited Sub-Message"),
                (10, "Sub-Message OutOfGas panic"),
            ]
        );
        assert_eq!(
            ctx.gas.first_out_of_gas(),
            Some(("Sub-Message OutOfGas panic", 115))
        );
    });
}
