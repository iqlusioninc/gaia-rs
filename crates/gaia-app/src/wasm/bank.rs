//! What contracts ask x/bank about denoms: `BankQuerier`.

use celestia_proto::cosmos::bank::v1beta1::{
    Metadata, QueryDenomsMetadataRequest, QueryDenomsMetadataResponse,
};
use celestia_proto::cosmos::base::query::v1beta1::PageRequest;
use cosmwasm_std::Binary;
use prost::Message;
use sdk::Context;
use sdk::error::sdk as errors;
use serde::Serialize;

use super::{Result, go_json};
use crate::tokenfactory;

#[derive(Serialize)]
struct JsonMetadata {
    description: String,
    denom_units: Vec<JsonUnit>,
    base: String,
    display: String,
    name: String,
    symbol: String,
    uri: String,
    uri_hash: String,
}

#[derive(Serialize)]
struct JsonUnit {
    denom: String,
    exponent: u32,
    aliases: Vec<String>,
}

impl From<Metadata> for JsonMetadata {
    fn from(metadata: Metadata) -> Self {
        let units = metadata.denom_units.into_iter().map(|unit| JsonUnit {
            denom: unit.denom,
            exponent: unit.exponent,
            aliases: unit.aliases,
        });
        Self {
            description: metadata.description,
            denom_units: units.collect(),
            base: metadata.base,
            display: metadata.display,
            name: metadata.name,
            symbol: metadata.symbol,
            uri: metadata.uri,
            uri_hash: metadata.uri_hash,
        }
    }
}

#[derive(Serialize)]
struct DenomMetadata {
    metadata: JsonMetadata,
}

#[derive(Serialize)]
struct AllDenomMetadata {
    metadata: Vec<JsonMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_key: Option<Binary>,
}

pub(super) fn metadata(ctx: &mut Context<'_>, denom: &str) -> Result<Vec<u8>> {
    let metadata =
        tokenfactory::get_metadata(ctx, denom)?.ok_or_else(|| errors::not_found(denom))?;
    go_json(&DenomMetadata {
        metadata: metadata.into(),
    })
}

pub(super) fn all_metadata(
    ctx: &mut Context<'_>,
    page: Option<cosmwasm_std::PageRequest>,
) -> Result<Vec<u8>> {
    let request = QueryDenomsMetadataRequest {
        pagination: page.map(|page| PageRequest {
            key: page.key.unwrap_or_default().into(),
            limit: page.limit.into(),
            reverse: page.reverse,
            ..PageRequest::default()
        }),
    };
    let failed = |_| errors::invalid_request("");
    let answer = crate::query::shared_router()
        .route("/cosmos.bank.v1beta1.Query/DenomsMetadata")
        .ok_or_else(|| errors::logic("no query for metadata"))?;
    let answer = answer(ctx, &request.encode_to_vec()).map_err(failed)?;
    let answer = QueryDenomsMetadataResponse::decode(answer.as_slice())
        .map_err(|e| errors::logic(e.to_string()))?;
    let next_key = answer.pagination.unwrap_or_default().next_key;
    go_json(&AllDenomMetadata {
        metadata: answer.metadatas.into_iter().map(Into::into).collect(),
        next_key: (!next_key.is_empty()).then(|| next_key.into()),
    })
}
