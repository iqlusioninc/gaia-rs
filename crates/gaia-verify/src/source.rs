//! Sources of CometBFT JSON-RPC results. Nothing a source returns is trusted.

use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ctypes::proto::abci::{Event, EventAttribute, ExecTxResult};
use ctypes::{Block, BlockId, ConsensusParams, LightBlock, SignedHeader, ValidatorSet};
use light::http::{
    block_from_json, commit_from_json, consensus_params_from_json, header_from_json,
    validator_from_json,
};
use serde_json::Value;

/// Validators requested per page (CometBFT's maximum).
const VALIDATORS_PER_PAGE: usize = 100;
/// Pages read before giving up: 10,000 validators.
const VALIDATOR_PAGES_MAX: usize = 100;

/// Answers GET requests on a CometBFT RPC server.
pub trait Source {
    /// The JSON-RPC `result` of `path`, such as `/block?height=5`.
    fn get(&self, path: &str) -> Result<Value>;
}

/// A CometBFT RPC server.
#[derive(Debug)]
pub struct Rpc(light::RpcClient);

impl Rpc {
    /// A client of the server at `url`.
    #[must_use]
    pub fn new(url: &str, timeout: Duration) -> Self {
        Self(light::RpcClient::new(url, timeout))
    }
}

impl Source for Rpc {
    fn get(&self, path: &str) -> Result<Value> {
        self.0
            .get_json(path)
            .map_err(|e| anyhow!("GET {path}: {e:?}"))
    }
}

/// An integer that CometBFT encodes as a JSON string or number (absent: 0).
pub(crate) fn int(v: &Value) -> Result<i64> {
    match v {
        Value::Null => Ok(0),
        Value::String(s) => s.parse().with_context(|| format!("integer {s:?}")),
        _ => v.as_i64().with_context(|| format!("integer {v}")),
    }
}

/// Base64 bytes (absent or null: empty).
pub(crate) fn bytes(v: &Value) -> Result<Vec<u8>> {
    match v {
        Value::Null => Ok(Vec::new()),
        Value::String(s) => Ok(STANDARD.decode(s)?),
        _ => bail!("expected base64, got {v}"),
    }
}

/// The server's latest height.
pub fn latest_height(source: &dyn Source) -> Result<i64> {
    int(&source.get("/status")?["sync_info"]["latest_block_height"])
}

/// The signed header and validator set at `height`. Checks only that the
/// server answered for that height.
pub fn light_block(source: &dyn Source, height: i64) -> Result<LightBlock> {
    let signed = &source.get(&format!("/commit?height={height}"))?["signed_header"];
    let header = header_from_json(&signed["header"]).map_err(|e| anyhow!("header: {e:?}"))?;
    if header.height != height {
        bail!("asked for header {height}, got {}", header.height);
    }
    let commit = commit_from_json(&signed["commit"]).map_err(|e| anyhow!("commit: {e:?}"))?;

    let mut validators = Vec::new();
    for page in 1..=VALIDATOR_PAGES_MAX {
        let answer = source.get(&format!(
            "/validators?height={height}&page={page}&per_page={VALIDATORS_PER_PAGE}"
        ))?;
        let list = answer["validators"].as_array().context("validators")?;
        for v in list {
            validators.push(validator_from_json(v).map_err(|e| anyhow!("validator: {e:?}"))?);
        }
        let total = usize::try_from(int(&answer["total"])?)?;
        if list.is_empty() || validators.len() >= total {
            break;
        }
    }
    let validator_set = ValidatorSet::from_existing_validators(validators)
        .map_err(|e| anyhow!("validator set: {e}"))?;
    Ok(LightBlock {
        signed_header: Some(SignedHeader {
            header: Some(header),
            commit: Some(commit),
        }),
        validator_set: Some(validator_set),
    })
}

/// The block at `height` and the ID the server reports for it.
pub fn block(source: &dyn Source, height: i64) -> Result<(BlockId, Block)> {
    let answer = source.get(&format!("/block?height={height}"))?;
    let mut block = block_from_json(&answer["block"]).map_err(|e| anyhow!("block: {e:?}"))?;
    // celestia-core carries a data root in `Data.hash` and encodes it.
    // CometBFT has no such field: unset, the hash is the transactions' root.
    block.data.hash = None;
    let id = &answer["block_id"];
    let parts = &id["parts"];
    let id = BlockId {
        hash: hex::decode(id["hash"].as_str().context("block_id.hash")?)?,
        part_set_header: ctypes::PartSetHeader {
            total: u32::try_from(int(&parts["total"])?)?,
            hash: hex::decode(parts["hash"].as_str().context("block_id.parts.hash")?)?,
        },
    };
    Ok((id, block))
}

/// The consensus-relevant fields of each transaction result at `height`, and
/// its events. No header commits to the events.
pub fn tx_results(source: &dyn Source, height: i64) -> Result<Vec<ExecTxResult>> {
    let answer = source.get(&format!("/block_results?height={height}"))?;
    transactions(&answer)
}

fn transactions(answer: &Value) -> Result<Vec<ExecTxResult>> {
    let list = match &answer["txs_results"] {
        Value::Null => return Ok(Vec::new()),
        Value::Array(list) => list,
        _ => bail!("expected a list of transaction results"),
    };
    list.iter()
        .map(|r| {
            Ok(ExecTxResult {
                code: u32::try_from(int(&r["code"])?)?,
                data: bytes(&r["data"])?,
                gas_wanted: int(&r["gas_wanted"])?,
                gas_used: int(&r["gas_used"])?,
                events: events(&r["events"]),
                ..ExecTxResult::default()
            })
        })
        .collect()
}

/// Fetch both sets of diagnostics from the same response as the results
/// that will be checked against the next header.
pub(crate) fn block_results(
    source: &dyn Source,
    height: i64,
) -> Result<(Vec<ExecTxResult>, Vec<Event>)> {
    let answer = source.get(&format!("/block_results?height={height}"))?;
    if int(&answer["height"])? != height {
        bail!("wrong block results height, expected {height}");
    }
    Ok((
        transactions(&answer)?,
        events(&answer["finalize_block_events"]),
    ))
}

/// The events of the block at `height` itself, not of its transactions. No
/// header commits to them.
pub fn block_events(source: &dyn Source, height: i64) -> Result<Vec<Event>> {
    let answer = source.get(&format!("/block_results?height={height}"))?;
    Ok(events(&answer["finalize_block_events"]))
}

fn events(list: &Value) -> Vec<Event> {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let attribute = |a: &Value| EventAttribute {
        key: text(&a["key"]),
        value: text(&a["value"]),
        index: a["index"].as_bool().unwrap_or_default(),
    };
    list.as_array()
        .into_iter()
        .flatten()
        .map(|event| Event {
            r#type: text(&event["type"]),
            attributes: event["attributes"]
                .as_array()
                .map(|list| list.iter().map(attribute).collect())
                .unwrap_or_default(),
        })
        .collect()
}

/// The consensus params in force at `height`.
pub fn consensus_params(source: &dyn Source, height: i64) -> Result<ConsensusParams> {
    let answer = source.get(&format!("/consensus_params?height={height}"))?;
    consensus_params_from_json(&answer["consensus_params"])
        .map_err(|e| anyhow!("consensus params: {e:?}"))
}
