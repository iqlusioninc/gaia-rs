use celestia_proto::Any;
use celestia_proto::cosmos::base::query::v1beta1::{PageRequest, PageResponse};
use grpc_query::error::{QResult, QueryError, invalid_arg, not_found};
use grpc_query::pagination::{Collection, collection_paginate};
use grpc_query::util::{decode, go_hex_decode};
use sdk::Context;

use crate::query::{run, types};

/// The collection of evidence in the store.
const EVIDENCE: u8 = 0;

types! { "cosmos.evidence.v1beta1"
    QueryEvidenceRequest {
        hash: String = (string, tag = "2"),
    }
    QueryEvidenceResponse {
        evidence: Option<Any> = (message, optional, tag = "1"),
    }
    QueryAllEvidenceRequest {
        pagination: Option<PageRequest> = (message, optional, tag = "1"),
    }
    QueryAllEvidenceResponse {
        evidence: Vec<Any> = (message, repeated, tag = "1"),
        pagination: Option<PageResponse> = (message, optional, tag = "2"),
    }
}

/// The answer, if it is a query for this module.
pub(crate) fn answer(
    ctx: &mut Context<'_>,
    path: &str,
    request: &[u8],
) -> Option<QResult<Vec<u8>>> {
    Some(
        match path.strip_prefix("/cosmos.evidence.v1beta1.Query/")? {
            "Evidence" => run(ctx, request, evidence),
            "AllEvidence" => run(ctx, request, all),
            _ => return None,
        },
    )
}

fn evidence(ctx: &mut Context<'_>, query: QueryEvidenceRequest) -> QResult<QueryEvidenceResponse> {
    let hash = &query.hash;
    if hash.is_empty() {
        return Err(invalid_arg("invalid request; hash is empty"));
    }
    let key = go_hex_decode(hash)
        .map_err(|e| QueryError::Plain(format!("invalid evidence hash: {e}")))?;
    let stored = ctx.get(x_evidence::STORE_KEY, &[&[EVIDENCE], &*key].concat())?;
    let stored = stored.ok_or_else(|| not_found(format!("evidence {hash} not found")))?;
    let evidence = Some(decode(&stored)?);
    Ok(QueryEvidenceResponse { evidence })
}

fn all(ctx: &mut Context<'_>, query: QueryAllEvidenceRequest) -> QResult<QueryAllEvidenceResponse> {
    let all = Collection {
        store: x_evidence::STORE_KEY,
        prefix: &[EVIDENCE],
    };
    let page = query.pagination.as_ref();
    let (evidence, page) =
        collection_paginate(ctx, all, page, None, |_, _, stored| decode(stored))?;
    Ok(QueryAllEvidenceResponse {
        evidence,
        pagination: Some(page),
    })
}
