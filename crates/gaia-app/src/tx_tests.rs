//! Compares how transactions are decoded and validated with Gaia v29.2.1.
#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

use std::collections::BTreeMap;

use celestia_proto::cosmos::bank::v1beta1::{DenomUnit, Metadata};
use celestia_proto::wire_table::{self, FieldInfo};
use cosmwasm_std::Binary;
use kvstore::GasMeter;
use sdk::store::{Kind, MultiStore};
use sdk::{Context, ExecMode, Header};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::router;

#[derive(Deserialize)]
struct Case {
    tx: Binary,
    messages: Option<Vec<Expected>>,
    #[serde(default)]
    error: String,
    #[serde(default)]
    invalid: String,
    #[serde(default)]
    signers: String,
    #[serde(default)]
    amino: String,
    #[serde(default)]
    amino_text: String,
    #[serde(default)]
    textual: String,
    #[serde(default)]
    textual_text: String,
}

#[derive(Deserialize)]
struct Expected {
    url: String,
    value: Binary,
}

#[test]
fn decodes_transactions_as_gaia_does() {
    crate::configure_shared_crates().unwrap();
    sdk::version::set_app_version(crate::SHARED_MODULE_RULES);
    let fixtures = include_str!("../testdata/transactions.json");
    let cases: Vec<Case> = serde_json::from_str(fixtures).unwrap();
    let mut differences = vec![];
    for case in &cases {
        let expected = match &case.messages {
            Some(all) => Ok(all
                .iter()
                .map(|message| (message.url.clone(), message.value.to_vec()))
                .collect::<Vec<_>>()),
            None => Err(case.error.clone()),
        };
        let result = txdecode::default_tx_decode(&case.tx);
        let log = result.as_ref().err().map(|e| e.log.clone());
        let result = result
            .map(|tx| {
                let messages = tx.gogo_msgs().iter().map(txdecode::gogo_marshaled_wire);
                messages.map(|any| (any.type_url, any.value)).collect()
            })
            .map_err(|error| format!("{} {}", error.codespace, error.code));
        if result != expected {
            let tx = hex::encode(&case.tx);
            differences.push(format!(
                "{tx}\n   {result:?} ({log:?})\n   instead of {expected:?}"
            ));
        }
    }
    report(differences, cases.len());
}

#[test]
fn validates_messages_as_gaia_does() {
    crate::configure_shared_crates().unwrap();
    sdk::version::set_app_version(crate::SHARED_MODULE_RULES);
    let fixtures = include_str!("../testdata/transactions.json");
    let cases: Vec<Case> = serde_json::from_str(fixtures).unwrap();
    let mut differences = vec![];
    for case in &cases {
        let Ok(tx) = txdecode::default_tx_decode(&case.tx) else {
            continue;
        };
        let messages: Vec<_> = tx.gogo_msgs().iter().map(router::as_held_by_go).collect();
        let checked = messages.iter().try_for_each(router::validate);
        let result = match &checked {
            Ok(()) => {
                let mut urls = messages.iter().map(|message| &message.type_url);
                let has_all = urls.all(|url| router::has_handler(url));
                let missing = if has_all { "" } else { "no handler" };
                missing.to_owned()
            }
            Err(error) if error.is_panic() => "panic".to_owned(),
            Err(error) => format!("{} {}", error.codespace, error.code),
        };
        if let Some(what) = crate::UNSUPPORTED.take() {
            differences.push(format!("stops at {what}: {}", messages[0].type_url));
        } else if result != case.invalid {
            let urls: Vec<_> = messages.iter().map(|m| &m.type_url).collect();
            let log = checked.err().map(|error| error.log);
            differences.push(format!(
                "{urls:?}: {result:?} ({log:?}) instead of {:?}: {}",
                case.invalid,
                hex::encode(&messages[0].value)
            ));
        }
    }
    report(differences, cases.len());
}

/// Compare both protobuf handlers with the SDK chosen by Gaia v29.2.1.
/// The fixture records the digest of the ordered per-transaction digests.
#[test]
#[expect(
    deprecated,
    reason = "the registered auxiliary handler must omit the deprecated tip"
)]
fn direct_signing_matches_the_gaia_sdk() {
    use celestia_proto::cosmos::tx::v1beta1::{Fee, Tip};
    use x_ante::signing::{SIGN_MODE_DIRECT, SIGN_MODE_DIRECT_AUX, SignerData, get_sign_bytes};

    #[derive(Deserialize)]
    struct Digests {
        count: usize,
        direct: String,
        auxiliary: String,
    }

    crate::configure_shared_crates().unwrap();
    sdk::version::set_app_version(crate::SHARED_MODULE_RULES);
    assert_eq!(sdk::version::sdk_version(0), crate::SDK_VERSION);
    let expected: Digests = serde_json::from_str(include_str!("../testdata/direct.json")).unwrap();
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("../testdata/transactions.json")).unwrap();
    let signer = SignerData {
        address: "signer".into(),
        chain_id: "cosmoshub-4".into(),
        account_number: 1 << 20,
        sequence: 17,
        pub_key: celestia_proto::Any {
            type_url: "/example.PublicKey".into(),
            value: vec![1, 2, 3],
        },
    };
    let mut direct = Sha256::new();
    let mut auxiliary = Sha256::new();
    let mut count = 0;
    for case in cases.into_iter().filter(|c| c.messages.is_some()) {
        let mut tx = txdecode::default_tx_decode(&case.tx).unwrap();
        // The direct handler must retain the exact original wire bytes.
        // Give the auxiliary handler an explicit payer, as in direct_test.go.
        tx.auth_info.fee = Some(Fee {
            payer: "other".into(),
            ..Fee::default()
        });
        tx.auth_info.tip = Some(Tip {
            tipper: "signer".into(),
            ..Tip::default()
        });
        let sign = |mode| get_sign_bytes(mode, &signer, &tx).unwrap().unwrap();
        direct.update(Sha256::digest(sign(SIGN_MODE_DIRECT)));
        auxiliary.update(Sha256::digest(sign(SIGN_MODE_DIRECT_AUX)));
        count += 1;
    }
    assert_eq!(count, expected.count);
    assert_eq!(hex::encode(direct.finalize()), expected.direct);
    assert_eq!(hex::encode(auxiliary.finalize()), expected.auxiliary);
}

#[test]
fn signs_amino_json_as_gaia_does() {
    crate::configure_shared_crates().unwrap();
    sdk::version::set_app_version(crate::SHARED_MODULE_RULES);
    let fixtures = include_str!("../testdata/transactions.json");
    let cases: Vec<Case> = serde_json::from_str(fixtures).unwrap();
    let signer = x_ante::signing::SignerData {
        address: "a".into(),
        chain_id: "gaia-app".into(),
        account_number: 1,
        sequence: 2,
        pub_key: celestia_proto::Any::default(),
    };
    let mut differences = vec![];
    for case in &cases {
        let Ok(tx) = txdecode::default_tx_decode(&case.tx) else {
            continue;
        };
        if tx.auth_info.fee.is_none() {
            assert_eq!(case.amino, "");
            continue;
        }
        let signers = x_ante::txview::signers(&tx).map_or_else(
            |_| "error".to_owned(),
            |all| {
                format!(
                    "[{}]",
                    all.iter().map(hex::encode).collect::<Vec<_>>().join(" ")
                )
            },
        );
        if signers != case.signers {
            let urls: Vec<_> = tx.gogo_msgs().iter().map(|m| &m.type_url).collect();
            let expected = &case.signers;
            differences.push(format!(
                "{urls:?}: signed by {signers} instead of {expected}"
            ));
        }
        let signed = x_ante::aminojson::sign_bytes(&signer, &tx);
        let result = match &signed {
            Ok(json) => hex::encode(&Sha256::digest(json)[..8]),
            Err(_) => "error".to_owned(),
        };
        if result != case.amino {
            let urls: Vec<_> = tx.gogo_msgs().iter().map(|m| &m.type_url).collect();
            let signed = signed.map(|json| String::from_utf8_lossy(&json).into_owned());
            differences.push(format!(
                "{urls:?}: {signed:?}\n   instead of {} {}",
                case.amino, case.amino_text
            ));
        }
    }
    report(differences, cases.len());
}

/// Descriptions of denoms, as in `transactions_test.go`.
fn describe_denoms(ctx: &mut Context<'_>) {
    let all: [(_, _, &[_]); 7] = [
        (
            "stake",
            "STAKE",
            &[("stake", 0), ("mstake", 3), ("STAKE", 6)],
        ),
        ("uatom", "uatom", &[("uatom", 0)]),
        ("aaa", "a a", &[("aaa", 20), ("a a", 1)]),
        ("bbb", "path/bbb", &[("path/bbb", 0)]),
        ("ccc", "C", &[("ccc", 0), ("C", 100)]),
        ("ddd", "D,D", &[("ddd", 0), ("D,D", 1)]),
        ("eee", "", &[]),
    ];
    for (base, display, units) in all {
        let units = units.iter().map(|(denom, exponent)| DenomUnit {
            denom: (*denom).to_owned(),
            exponent: *exponent,
            aliases: vec![],
        });
        let metadata = Metadata {
            base: base.to_owned(),
            display: display.to_owned(),
            denom_units: units.collect(),
            ..Metadata::default()
        };
        x_bank::set_denom_metadata(ctx, &metadata).unwrap();
    }
}

/// The screens in `SIGN_MODE_TEXTUAL`, and the gas for looking up the coins
/// in them.
#[test]
fn signs_texts_as_gaia_does() {
    crate::configure_shared_crates().unwrap();
    sdk::version::set_app_version(crate::SHARED_MODULE_RULES);
    let fixtures = include_str!("../testdata/transactions.json");
    let cases: Vec<Case> = serde_json::from_str(fixtures).unwrap();
    let mut key = vec![10, 33, 2];
    key.extend_from_slice(&[7; 32]);
    let signer = x_ante::signing::SignerData {
        address: "a".into(),
        chain_id: "gaia-app".into(),
        account_number: 1,
        sequence: 2000,
        pub_key: celestia_proto::Any {
            type_url: "/cosmos.crypto.secp256k1.PubKey".to_owned(),
            value: key,
        },
    };
    let mut stores = MultiStore::new();
    stores.mount(x_bank::STORE_KEY, Kind::Iavl).unwrap();
    let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
    describe_denoms(ctx);
    let mode = x_ante::signing::SIGN_MODE_TEXTUAL;
    let mut differences = vec![];
    for case in &cases {
        let Ok(tx) = txdecode::default_tx_decode(&case.tx) else {
            continue;
        };
        if tx.auth_info.fee.is_none() {
            assert_eq!(case.textual, "");
            continue;
        }
        ctx.gas = GasMeter::infinite();
        let signed = x_ante::signing::get_sign_bytes_in(ctx, mode, &signer, &tx);
        let result = match &signed {
            Ok(Ok(screens)) => hex::encode(&Sha256::digest(screens)[..8]),
            Ok(Err(_)) => "error".to_owned(),
            Err(_) => "panic".to_owned(),
        };
        let result = format!("{result} {}", ctx.gas.consumed());
        if result != case.textual {
            let urls: Vec<_> = tx.gogo_msgs().iter().map(|m| &m.type_url).collect();
            let signed =
                signed.map(|of| of.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()));
            differences.push(format!(
                "{urls:?}: {result} {signed:?}\n   instead of {} {}",
                case.textual, case.textual_text
            ));
        }
    }
    report(differences, cases.len());
}

#[test]
fn runs_signed_transactions_as_gaia_does() {
    crate::go_cases::repeat_transactions(include_str!("../testdata/signed.json"));
}

#[test]
fn checks_transactions_as_gaia_does() {
    crate::go_cases::repeat_transactions(include_str!("../testdata/checks.json"));
}

#[test]
fn simulates_transactions_as_gaia_does() {
    crate::go_cases::repeat_transactions(include_str!("../testdata/simulations.json"));
}

/// The numbers and types of all fields are Gaia's.
#[test]
fn has_gaias_fields() {
    crate::configure_shared_crates().unwrap();
    let fixtures = include_str!("../testdata/json_types.json");
    let types: serde_json::Value = serde_json::from_str(fixtures).unwrap();
    let messages = types["messages"].as_object().unwrap();
    let mut differences = vec![];
    for (name, fields) in messages {
        let Some(info) = wire_table::message(name) else {
            differences.push(format!("{name} is missing"));
            continue;
        };
        let mut expected = BTreeMap::new();
        for field in fields.as_array().unwrap() {
            // Those of a `oneof`, or the field itself.
            let members = field["members"].as_array();
            for member in members.map_or(core::slice::from_ref(field), Vec::as_slice) {
                let number = member["number"].as_u64().unwrap();
                expected.insert(number, member["shape"].as_str().unwrap());
            }
        }
        for field in info.fields {
            let shape = expected.remove(&u64::from(field.number));
            if !shape.is_some_and(|shape| has_shape(field, shape)) {
                differences.push(format!("{name}: {field:?} instead of {shape:?}"));
            }
        }
        for (number, shape) in expected {
            differences.push(format!("{name}: no field {number}, {shape}"));
        }
    }
    report(differences, messages.len());
}

/// Whether a field has a Go type as `json_types_test.go` writes it.
fn has_shape(field: &FieldInfo, shape: &str) -> bool {
    let is_list = shape.starts_with("[ ");
    let element = shape.trim_start_matches("[ ");
    let is_pointer = element.starts_with("* ");
    let kind = element.trim_start_matches("* ");
    let numbers: &[u8] = match kind {
        "bool" => &[8],
        "uint64" => &[4],
        "int64" => &[3],
        "uint32" => &[13],
        "int32" | "AccessType" => &[5, 14],
        "string" => &[9],
        "bytes" => &[12],
        "Any" | "Time" | "Duration" => &[11],
        _ if kind.starts_with("M:") => &[11],
        // Enumerations and types with methods of their own.
        _ => return field.repeated == is_list,
    };
    let is_message = kind.strip_prefix("M:");
    // Go has no pointer to an element of a list, or in a `oneof`.
    let may_be_null =
        numbers != [11] || is_list || field.oneof >= 0 || field.nullable == is_pointer;
    field.repeated == is_list
        && numbers.contains(&field.ty)
        && is_message.is_none_or(|name| name == field.type_name)
        && field.std_time == (kind == "Time")
        && field.std_duration == (kind == "Duration")
        && may_be_null
}

fn report(mut differences: Vec<String>, cases: usize) {
    let count = differences.len();
    differences.sort_by_key(String::len);
    if std::env::var_os("ALL").is_none() {
        differences.truncate(40);
    }
    assert!(
        count == 0,
        "{count} of {cases}:\n{}",
        differences.join("\n")
    );
}

#[test]
fn explicit_payer_uses_gaia_signer_order_and_address_identity() {
    use celestia_proto::Any;
    use celestia_proto::cosmos::bank::v1beta1::MsgSend;
    use celestia_proto::cosmos::tx::v1beta1::Fee;
    use prost::Message as _;
    use sdk::tx::Tx;
    use x_ante::txview::signers;

    crate::configure_shared_crates().unwrap();
    sdk::version::set_app_version(crate::SHARED_MODULE_RULES);
    assert_eq!(sdk::version::sdk_version(0), crate::SDK_VERSION);
    let first = [2; 20];
    let second = [1; 20];
    let third = [3; 20];
    let payer = x_auth::bech32(&first).unwrap();
    assert!(payer.starts_with("cosmos1"));
    let mut tx = Tx::default();
    for sender in [first, second, first] {
        let msg = MsgSend {
            from_address: x_auth::bech32(&sender).unwrap(),
            to_address: x_auth::bech32(&third).unwrap(),
            amount: vec![],
        };
        tx.body.messages.push(Any {
            type_url: "/cosmos.bank.v1beta1.MsgSend".into(),
            value: msg.encode_to_vec(),
        });
    }
    for spelling in [payer.to_ascii_uppercase(), payer] {
        tx.auth_info.fee = Some(Fee {
            payer: spelling,
            ..Fee::default()
        });
        assert_eq!(signers(&tx).unwrap(), [first, second]);
    }
    tx.auth_info.fee = Some(Fee {
        payer: x_auth::bech32(&third).unwrap(),
        ..Fee::default()
    });
    assert_eq!(signers(&tx).unwrap(), [first, second, third]);
}
