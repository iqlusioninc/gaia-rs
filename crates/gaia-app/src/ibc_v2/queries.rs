use celestia_proto::cosmos::base::query::v1beta1::{PageRequest, PageResponse};
use celestia_proto::ibc::core::client::v1::Height;
use grpc_query::error::{invalid_arg, not_found};
use grpc_query::pagination::paginate;
use grpc_query::{QResult, QueryError};
use prost::Message;
use sdk::error::go_panic;
use sdk::{Context, SdkError};
use x_ibc::client::get_self_height;

use super::{
    ACKNOWLEDGEMENT, COMMITMENT, CounterpartyInfo, RECEIPT, STORE, error, next_sequence_key,
    packet_key,
};
use crate::ibc::{Config, client_identifier};
use crate::query::{run, types};

types! { "ibc.core.client.v2"
    QueryCounterpartyInfoRequest {
        client_id: String = (string, tag = "1"),
    }
    QueryCounterpartyInfoResponse {
        counterparty_info: Option<CounterpartyInfo> = (message, optional, tag = "1"),
    }
    QueryConfigRequest {
        client_id: String = (string, tag = "1"),
    }
    QueryConfigResponse {
        config: Option<Config> = (message, optional, tag = "1"),
    }
}

types! { "ibc.core.channel.v2"
    QueryNextSequenceSendRequest {
        client_id: String = (string, tag = "1"),
    }
    QueryNextSequenceSendResponse {
        next_sequence_send: u64 = (uint64, tag = "1"),
        proof_height: Option<Height> = (message, optional, tag = "3"),
    }
    QueryPacketCommitmentRequest {
        client_id: String = (string, tag = "1"),
        sequence: u64 = (uint64, tag = "2"),
    }
    QueryPacketCommitmentResponse {
        commitment: Vec<u8> = (bytes = "vec", tag = "1"),
        proof_height: Option<Height> = (message, optional, tag = "3"),
    }
    PacketState {
        client_id: String = (string, tag = "1"),
        sequence: u64 = (uint64, tag = "2"),
        data: Vec<u8> = (bytes = "vec", tag = "3"),
    }
    QueryPacketCommitmentsRequest {
        client_id: String = (string, tag = "1"),
        pagination: Option<PageRequest> = (message, optional, tag = "2"),
    }
    QueryPacketCommitmentsResponse {
        commitments: Vec<PacketState> = (message, repeated, tag = "1"),
        pagination: Option<PageResponse> = (message, optional, tag = "2"),
        height: Option<Height> = (message, optional, tag = "3"),
    }
    QueryPacketAcknowledgementRequest {
        client_id: String = (string, tag = "1"),
        sequence: u64 = (uint64, tag = "2"),
    }
    QueryPacketAcknowledgementResponse {
        acknowledgement: Vec<u8> = (bytes = "vec", tag = "1"),
        proof_height: Option<Height> = (message, optional, tag = "3"),
    }
    QueryPacketAcknowledgementsRequest {
        client_id: String = (string, tag = "1"),
        pagination: Option<PageRequest> = (message, optional, tag = "2"),
        packet_commitment_sequences: Vec<u64> = (uint64, repeated, tag = "3"),
    }
    QueryPacketAcknowledgementsResponse {
        acknowledgements: Vec<PacketState> = (message, repeated, tag = "1"),
        pagination: Option<PageResponse> = (message, optional, tag = "2"),
        height: Option<Height> = (message, optional, tag = "3"),
    }
    QueryPacketReceiptRequest {
        client_id: String = (string, tag = "1"),
        sequence: u64 = (uint64, tag = "2"),
    }
    QueryPacketReceiptResponse {
        received: bool = (bool, tag = "2"),
        proof_height: Option<Height> = (message, optional, tag = "4"),
    }
    QueryUnreceivedPacketsRequest {
        client_id: String = (string, tag = "1"),
        sequences: Vec<u64> = (uint64, repeated, tag = "2"),
    }
    QueryUnreceivedPacketsResponse {
        sequences: Vec<u64> = (uint64, repeated, tag = "1"),
        height: Option<Height> = (message, optional, tag = "2"),
    }
    QueryUnreceivedAcksRequest {
        client_id: String = (string, tag = "1"),
        packet_ack_sequences: Vec<u64> = (uint64, repeated, tag = "2"),
    }
    QueryUnreceivedAcksResponse {
        sequences: Vec<u64> = (uint64, repeated, tag = "1"),
        height: Option<Height> = (message, optional, tag = "2"),
    }
}

/// The answer, if it is a query about clients or packets of version 2.
pub(crate) fn answer(
    ctx: &mut Context<'_>,
    path: &str,
    request: &[u8],
) -> Option<QResult<Vec<u8>>> {
    if let Some(method) = path.strip_prefix("/ibc.core.client.v2.Query/") {
        return Some(match method {
            "CounterpartyInfo" => run(ctx, request, counterparty_info),
            "Config" => run(ctx, request, |ctx, query: QueryConfigRequest| {
                check_client(&query.client_id)?;
                let config = Some(Config::load(ctx, &query.client_id)?);
                Ok(QueryConfigResponse { config })
            }),
            _ => return None,
        });
    }
    Some(match path.strip_prefix("/ibc.core.channel.v2.Query/")? {
        "NextSequenceSend" => run(ctx, request, next_sequence_send),
        "PacketCommitment" => run(ctx, request, packet_commitment),
        "PacketCommitments" => run(ctx, request, packet_commitments),
        "PacketAcknowledgement" => run(ctx, request, packet_acknowledgement),
        "PacketAcknowledgements" => run(ctx, request, packet_acknowledgements),
        "PacketReceipt" => run(ctx, request, packet_receipt),
        "UnreceivedPackets" => run(ctx, request, unreceived_packets),
        "UnreceivedAcks" => run(ctx, request, unreceived_acks),
        _ => return None,
    })
}

fn check_client(id: &str) -> QResult<()> {
    client_identifier(id).map_err(|e| invalid_arg(e.log))
}

fn check_sequence(sequence: u64) -> QResult<()> {
    if sequence == 0 {
        return Err(invalid_arg("packet sequence cannot be 0"));
    }
    Ok(())
}

fn counterparty_info(
    ctx: &mut Context<'_>,
    query: QueryCounterpartyInfoRequest,
) -> QResult<QueryCounterpartyInfoResponse> {
    let id = &query.client_id;
    check_client(id)?;
    let stored = ctx.get(STORE, &CounterpartyInfo::key(id))?;
    let stored = stored
        .filter(|stored| !stored.is_empty())
        .ok_or_else(|| not_found(format!("client {id} counterparty not found")))?;
    let info = CounterpartyInfo::decode(stored.as_slice()).map_err(|e| go_panic(e.to_string()))?;
    Ok(QueryCounterpartyInfoResponse {
        counterparty_info: Some(info),
    })
}

fn next_sequence_send(
    ctx: &mut Context<'_>,
    query: QueryNextSequenceSendRequest,
) -> QResult<QueryNextSequenceSendResponse> {
    let id = &query.client_id;
    check_client(id)?;
    let next = ctx.get(STORE, &next_sequence_key(id))?.unwrap_or_default();
    if next.is_empty() {
        return Err(not_found(error(4, &format!("client-id {id}")).log));
    }
    Ok(QueryNextSequenceSendResponse {
        next_sequence_send: number(&next)?,
        proof_height: Some(get_self_height(ctx)?),
    })
}

/// `BigEndianToUint64`.
fn number(bytes: &[u8]) -> sdk::Result<u64> {
    if bytes.is_empty() {
        return Ok(0);
    }
    let bytes = bytes.first_chunk();
    let bytes = bytes.ok_or_else(|| go_panic("runtime error: index out of range"))?;
    Ok(u64::from_be_bytes(*bytes))
}

/// What is stored about a packet, or nothing.
fn stored(ctx: &mut Context<'_>, id: &str, kind: u8, sequence: u64) -> sdk::Result<Vec<u8>> {
    let stored = ctx.get(STORE, &packet_key(id, kind, sequence))?;
    Ok(stored.unwrap_or_default())
}

/// Lists what is stored about a client's packets.
fn list(
    ctx: &mut Context<'_>,
    id: &str,
    kind: u8,
    page: Option<&PageRequest>,
) -> QResult<(Vec<PacketState>, PageResponse)> {
    let mut all = vec![];
    let prefix = [id.as_bytes(), &[kind]].concat();
    let page = paginate(ctx, STORE, &prefix, page, |_, key, value| {
        let sequence = number(key)?;
        if sequence == 0 {
            let invalid = SdkError::new("channelv2", 2, "invalid packet");
            return Err(QueryError::Sdk(invalid));
        }
        all.push(PacketState {
            client_id: id.to_owned(),
            sequence,
            data: value.to_vec(),
        });
        Ok(())
    })?;
    Ok((all, page))
}

fn packet_commitment(
    ctx: &mut Context<'_>,
    query: QueryPacketCommitmentRequest,
) -> QResult<QueryPacketCommitmentResponse> {
    check_client(&query.client_id)?;
    check_sequence(query.sequence)?;
    let commitment = stored(ctx, &query.client_id, COMMITMENT, query.sequence)?;
    if commitment.is_empty() {
        return Err(not_found("packet commitment hash not found"));
    }
    Ok(QueryPacketCommitmentResponse {
        commitment,
        proof_height: Some(get_self_height(ctx)?),
    })
}

fn packet_commitments(
    ctx: &mut Context<'_>,
    query: QueryPacketCommitmentsRequest,
) -> QResult<QueryPacketCommitmentsResponse> {
    let id = &query.client_id;
    check_client(id)?;
    let (commitments, page) = list(ctx, id, COMMITMENT, query.pagination.as_ref())?;
    Ok(QueryPacketCommitmentsResponse {
        commitments,
        pagination: Some(page),
        height: Some(get_self_height(ctx)?),
    })
}

fn packet_acknowledgement(
    ctx: &mut Context<'_>,
    query: QueryPacketAcknowledgementRequest,
) -> QResult<QueryPacketAcknowledgementResponse> {
    check_client(&query.client_id)?;
    check_sequence(query.sequence)?;
    let acknowledgement = stored(ctx, &query.client_id, ACKNOWLEDGEMENT, query.sequence)?;
    if acknowledgement.is_empty() {
        return Err(not_found("packet acknowledgement hash not found"));
    }
    Ok(QueryPacketAcknowledgementResponse {
        acknowledgement,
        proof_height: Some(get_self_height(ctx)?),
    })
}

fn packet_acknowledgements(
    ctx: &mut Context<'_>,
    query: QueryPacketAcknowledgementsRequest,
) -> QResult<QueryPacketAcknowledgementsResponse> {
    let id = &query.client_id;
    check_client(id)?;
    let (acknowledgements, pagination) = if query.packet_commitment_sequences.is_empty() {
        let (all, page) = list(ctx, id, ACKNOWLEDGEMENT, query.pagination.as_ref())?;
        (all, Some(page))
    } else {
        let mut some = vec![];
        for sequence in query.packet_commitment_sequences {
            let data = stored(ctx, id, ACKNOWLEDGEMENT, sequence)?;
            if !data.is_empty() {
                some.push(PacketState {
                    client_id: id.clone(),
                    sequence,
                    data,
                });
            }
        }
        (some, None)
    };
    Ok(QueryPacketAcknowledgementsResponse {
        acknowledgements,
        pagination,
        height: Some(get_self_height(ctx)?),
    })
}

fn packet_receipt(
    ctx: &mut Context<'_>,
    query: QueryPacketReceiptRequest,
) -> QResult<QueryPacketReceiptResponse> {
    check_client(&query.client_id)?;
    check_sequence(query.sequence)?;
    let key = packet_key(&query.client_id, RECEIPT, query.sequence);
    Ok(QueryPacketReceiptResponse {
        received: ctx.has(STORE, &key)?,
        proof_height: Some(get_self_height(ctx)?),
    })
}

fn unreceived_packets(
    ctx: &mut Context<'_>,
    query: QueryUnreceivedPacketsRequest,
) -> QResult<QueryUnreceivedPacketsResponse> {
    let id = &query.client_id;
    check_client(id)?;
    let mut sequences = vec![];
    for (i, sequence) in query.sequences.into_iter().enumerate() {
        if sequence == 0 {
            return Err(invalid_arg(format!("packet sequence {i} cannot be 0")));
        }
        if !ctx.has(STORE, &packet_key(id, RECEIPT, sequence))? {
            sequences.push(sequence);
        }
    }
    let height = Some(get_self_height(ctx)?);
    Ok(QueryUnreceivedPacketsResponse { sequences, height })
}

fn unreceived_acks(
    ctx: &mut Context<'_>,
    query: QueryUnreceivedAcksRequest,
) -> QResult<QueryUnreceivedAcksResponse> {
    let id = &query.client_id;
    check_client(id)?;
    let mut sequences = vec![];
    for sequence in query.packet_ack_sequences {
        check_sequence(sequence)?;
        if !stored(ctx, id, COMMITMENT, sequence)?.is_empty() {
            sequences.push(sequence);
        }
    }
    let height = Some(get_self_height(ctx)?);
    Ok(QueryUnreceivedAcksResponse { sequences, height })
}
