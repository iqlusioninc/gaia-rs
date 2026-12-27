//! State proofs against an app hash.
//!
//! The app hash in header `h + 1` commits to the state after block `h`. It is
//! the Merkle root of the root hashes of every IAVL store.

use anyhow::{Context as _, Result, anyhow, ensure};
use ics23_proofs::{CommitmentOp, CommitmentProofKind, ProofOp};
use multistore::{CommitId, StoreInfo};

use crate::source::{Source, bytes, int};

/// The IAVL stores of Gaia v29 (`app/keepers/keys.go`), sorted.
pub const STORES_V29: [&str; 25] = [
    "08-wasm",
    "acc",
    "authz",
    "bank",
    "consensus",
    "distribution",
    "evidence",
    "feegrant",
    "feemarket",
    "gov",
    "ibc",
    "icacontroller",
    "icahost",
    "liquid",
    "mint",
    "packetfowardmiddleware",
    "params",
    "provider",
    "ratelimit",
    "slashing",
    "staking",
    "tokenfactory",
    "transfer",
    "upgrade",
    "wasm",
];

/// A store's answer: the value, and the store and app hash proof ops.
struct Answer {
    value: Vec<u8>,
    key_op: CommitmentOp,
    store_op: CommitmentOp,
}

fn query(source: &dyn Source, store: &str, key: &[u8], height: i64) -> Result<Answer> {
    ensure!(height > 0, "state height must be positive");
    let answer = source.get(&format!(
        "/abci_query?path=%22/store/{store}/key%22&data=0x{}&height={height}&prove=true",
        hex::encode(key)
    ))?;
    let response = &answer["response"];
    ensure!(
        response["code"] == 0,
        "ABCI query failed for {store} at {height}"
    );
    ensure!(
        int(&response["height"])? == height,
        "wrong ABCI response height"
    );
    ensure!(bytes(&response["key"])? == key, "wrong ABCI response key");
    let ops = response["proofOps"]["ops"].as_array().with_context(|| {
        format!(
            "no proof from store {store} at {height}: {}",
            response["log"]
        )
    })?;
    let op = |i: usize| -> Result<CommitmentOp> {
        let op = ops.get(i).context("missing proof op")?;
        CommitmentOp::from_proof_op(ProofOp {
            field_type: op["type"].as_str().context("proof op type")?.to_owned(),
            key: bytes(&op["key"])?,
            data: bytes(&op["data"])?,
        })
        .map_err(|e| anyhow!("proof op of store {store}: {e}"))
    };
    ensure!(ops.len() == 2, "expected 2 proof ops, got {}", ops.len());
    ensure!(ops[0]["type"] == "ics23:iavl", "expected IAVL proof");
    ensure!(
        ops[1]["type"] == "ics23:simple",
        "expected multistore proof"
    );
    let (key_op, store_op) = (op(0)?, op(1)?);
    ensure!(key_op.key() == key, "proof is for another key");
    ensure!(
        store_op.key() == store.as_bytes(),
        "proof is for another store"
    );
    Ok(Answer {
        value: bytes(&response["value"])?,
        key_op,
        store_op,
    })
}

fn run(op: &CommitmentOp, args: &[&[u8]]) -> Result<[u8; 32]> {
    let roots = op.run(args).map_err(|e| anyhow!("proof: {e}"))?;
    roots.first().copied().context("proof without a root")
}

/// The value of `key` in `store` after block `height`, proven against
/// `app_hash` (from header `height + 1`). `None` when the key is proven
/// absent.
pub fn get(
    source: &dyn Source,
    store: &str,
    key: &[u8],
    height: i64,
    app_hash: &[u8],
) -> Result<Option<Vec<u8>>> {
    let answer = verified_query(source, store, key, height, app_hash)?;
    Ok((!answer.value.is_empty()).then_some(answer.value))
}

/// Return the IAVL operation that proves this exact key absent at this root.
/// Ordered readers can use its adjacent leaves without capturing the RPC
/// response themselves or requesting a second, unchecked proof.
pub fn absence_proof(
    source: &dyn Source,
    store: &str,
    key: &[u8],
    height: i64,
    app_hash: &[u8],
) -> Result<CommitmentOp> {
    ensure!(!key.is_empty(), "expected a nonempty key");
    let answer = verified_query(source, store, key, height, app_hash)?;
    let proof = answer.key_op.proof();
    ensure!(answer.value.is_empty(), "expected an absent key");
    ensure!(
        proof.kind() == CommitmentProofKind::NonExistence,
        "expected an IAVL gap"
    );
    ensure!(proof.key() == key, "wrong IAVL gap key");
    Ok(answer.key_op)
}

fn verified_query(
    source: &dyn Source,
    store: &str,
    key: &[u8],
    height: i64,
    app_hash: &[u8],
) -> Result<Answer> {
    let answer = query(source, store, key, height)?;
    let absent = answer.value.is_empty();
    let store_root = if absent {
        run(&answer.key_op, &[])?
    } else {
        run(&answer.key_op, &[&answer.value])?
    };
    let root = run(&answer.store_op, &[&store_root])?;
    ensure!(root == app_hash, "store {store} is not under the app hash");
    Ok(answer)
}

/// The root of each of `stores` after block `height`, each proven against
/// `app_hash`. Also rebuilds the app hash from the roots, so the call fails
/// if the chain has any other store.
pub fn store_roots(
    source: &dyn Source,
    stores: &[&str],
    height: i64,
    app_hash: &[u8],
) -> Result<Vec<StoreInfo>> {
    let mut infos = Vec::with_capacity(stores.len());
    for store in stores {
        // Any key works: only the proof of the store's root is used.
        let op = query(source, store, &[0], height)?.store_op;
        let hash: [u8; 32] = op
            .proof()
            .value()
            .and_then(|v| v.try_into().ok())
            .with_context(|| format!("store {store}: no root in proof"))?;
        ensure!(
            run(&op, &[&hash])? == app_hash,
            "store {store} is not under the app hash"
        );
        infos.push(StoreInfo {
            name: (*store).to_owned(),
            commit_id: Some(CommitId {
                version: height,
                hash,
            }),
        });
    }
    let rebuilt = multistore::commit_info_hash(&infos).map_err(|e| anyhow!("app hash: {e}"))?;
    ensure!(
        rebuilt == app_hash,
        "the app hash rebuilt from {} stores is {}, not {}",
        stores.len(),
        hex::encode_upper(rebuilt),
        hex::encode_upper(app_hash)
    );
    Ok(infos)
}
