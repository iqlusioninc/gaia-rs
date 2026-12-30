//! Checks proofs of what another chain stores like Go, with changed ones.
#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

use celestia_proto::ibc::core::commitment::v1::MerklePath;
use cosmwasm_std::Binary;
use prost::Message;
use serde::Deserialize;
use x_ibc::commitment;

#[derive(Deserialize)]
struct Case {
    proof: Option<Binary>,
    specs: Option<Vec<Option<Binary>>>,
    root: Option<Binary>,
    path: Vec<String>,
    value: Option<Binary>,
    #[serde(default)]
    error: String,
    #[serde(default)]
    panic: String,
}

#[test]
fn checks_proofs_as_go_does() {
    crate::configure_shared_crates().unwrap();
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("../../testdata/proofs.json")).unwrap();
    assert!(cases.len() >= 3000);
    let mut differences = vec![];
    for (i, case) in cases.into_iter().enumerate() {
        let specs = case.specs.unwrap_or_default().into_iter();
        let specs = specs.map(|spec| {
            let spec = spec.unwrap_or_default();
            Message::decode(spec.as_slice()).unwrap()
        });
        let specs: Vec<_> = specs.collect();
        let (bytes, root) = (
            case.proof.unwrap_or_default(),
            case.root.unwrap_or_default(),
        );
        let proof = commitment::decode_proof(&bytes).unwrap();
        let path = MerklePath {
            key_path: case.path,
        };
        let result = sdk::error::recover(|| match &case.value {
            Some(value) => {
                commitment::verify_membership_for(super::HOST, &proof, &specs, &root, &path, value)
            }
            None => commitment::verify_non_membership_for(
                super::HOST,
                &proof,
                &specs,
                &root,
                &path,
                &bytes,
            ),
        });
        let ours = match result {
            Ok(()) => (String::new(), String::new()),
            Err(e) if e.is_panic() => (String::new(), e.log),
            Err(e) => (e.log, String::new()),
        };
        let gos = (case.error, case.panic);
        if ours != gos {
            differences.push(format!("{i}: {ours:?}\n   instead of {gos:?}"));
        }
    }
    let count = differences.len();
    differences.truncate(30);
    assert!(count == 0, "{count}:\n{}", differences.join("\n"));
}
