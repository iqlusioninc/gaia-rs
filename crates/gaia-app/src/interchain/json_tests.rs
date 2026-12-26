//! Compares how messages in JSON are read with Gaia v29.2.1.
#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

use celestia_proto::Any;
use cosmwasm_std::Binary;

use super::*;

#[derive(Deserialize)]
struct Case {
    data: Binary,
    messages: Option<Vec<Option<Expected>>>,
    #[serde(default)]
    error: String,
    #[serde(default)]
    panic: String,
}

#[derive(Deserialize)]
struct Expected {
    url: String,
    value: Binary,
}

/// What gaia-rs says of messages that it knows it can not read yet.
const UNSUPPORTED: &str = "not implemented: ";

#[test]
fn reads_messages_in_json_as_gaia_does() {
    crate::configure_shared_crates().unwrap();
    sdk::version::set_app_version(crate::SHARED_MODULE_RULES);
    let fixtures = include_str!("../../testdata/json_messages.json");
    let cases: Vec<Case> = serde_json::from_str(fixtures).unwrap();
    let mut differences = vec![];
    let mut stops = 0;
    for case in &cases {
        let expected = match &case.messages {
            Some(all) => Ok(all
                .iter()
                .map(|message| {
                    message.as_ref().map(|message| Any {
                        type_url: message.url.clone(),
                        value: message.value.to_vec(),
                    })
                })
                .collect()),
            None if case.panic.is_empty() => Err(case.error.clone()),
            None => Err(format!("panic: {}", case.panic)),
        };
        let result = host::read_messages(&case.data, ENCODINGS[1]);
        let log = result.as_ref().err().map(|e| e.log.clone());
        // Some types are not implemented inside of other messages.
        if log.as_ref().is_some_and(|log| log.starts_with(UNSUPPORTED)) {
            stops += 1;
            continue;
        }
        let result = result.map_err(|error| {
            if error.is_panic() {
                format!("panic: {}", error.log)
            } else {
                format!("{} {}", error.codespace, error.code)
            }
        });
        if result != expected {
            let data = String::from_utf8_lossy(&case.data);
            differences.push(format!(
                "{data}\n   {result:?} ({log:?})\n   instead of {expected:?}"
            ));
        }
    }
    // Else the comparison would not say much.
    assert!(stops * 50 < cases.len(), "{stops} of {}", cases.len());
    let count = differences.len();
    differences.sort_by_key(String::len);
    if std::env::var_os("ALL").is_none() {
        differences.truncate(40);
    }
    assert!(
        count == 0,
        "{count} of {}:\n{}",
        cases.len(),
        differences.join("\n")
    );
}
