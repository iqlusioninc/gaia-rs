//! State proofs against an app hash.
//!
//! The app hash in header `h + 1` commits to the state after block `h`. It is
//! the Merkle root of the root hashes of every IAVL store.

use anyhow::{Context as _, Result, anyhow, ensure};
use cosmos_sdk_proofs::commit::{CommitId, StoreInfo, commit_info_hash};
use cosmos_sdk_proofs::{CommitmentOp, ProofOp, StoreProof};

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
    value: Option<Vec<u8>>,
    proof: StoreProof,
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
    let op = |i: usize| -> Result<ProofOp> {
        let op = ops.get(i).context("missing proof op")?;
        Ok(ProofOp {
            field_type: op["type"].as_str().context("proof op type")?.to_owned(),
            key: bytes(&op["key"])?,
            data: bytes(&op["data"])?,
        })
    };
    ensure!(ops.len() == 2, "expected 2 proof ops, got {}", ops.len());
    let proof = StoreProof::from_ops([op(0)?, op(1)?], store.as_bytes(), key)?;
    let value = bytes(&response["value"])?;
    // Comet may encode a missing value as null or empty bytes. An empty
    // answer can only be accepted with a proof of non-membership.
    Ok(Answer {
        value: (!value.is_empty()).then_some(value),
        proof,
    })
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
    let answer = query(source, store, key, height)?;
    answer.proof.verify(app_hash, answer.value.as_deref())?;
    Ok(answer.value)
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
    let answer = query(source, store, key, height)?;
    ensure!(answer.value.is_none(), "expected an absent key");
    Ok(answer.proof.verify(app_hash, None)?)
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
        let proof = query(source, store, &[0], height)?.proof;
        let hash = proof.store_root(app_hash)?;
        infos.push(StoreInfo {
            name: (*store).to_owned(),
            commit_id: Some(CommitId {
                version: height,
                hash,
            }),
        });
    }
    let rebuilt = commit_info_hash(&infos).map_err(|e| anyhow!("app hash: {e}"))?;
    ensure!(
        rebuilt == app_hash,
        "the app hash rebuilt from {} stores is {}, not {}",
        stores.len(),
        hex::encode_upper(rebuilt),
        hex::encode_upper(app_hash)
    );
    Ok(infos)
}
