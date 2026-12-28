//! The JSON of CometBFT, where Celestia's differs or has none.

use consensus::peer_state::PeerState;
use consensus::vote_set::BitArray;
use ctypes::proto::abci::{
    ExecTxResult, ResponseCheckTx, ResponseFinalizeBlock, ResponseInfo, ResponseQuery,
};
use ctypes::{Block, PartSet, Proof, Proposal, ValidatorSet};
use gaia_consensus::{Proposed, RoundState, VoteSet};
use p2p::flowrate::MonitorStatus;
use p2p::mconnection::ConnectionStatus;
use p2p::{NodeInfo, Peer};
use rpc::encode;
use rpc::events::{EventData, Message};
use rpc::json::J;

fn without(mut value: J, names: &[&str]) -> J {
    if let J::Obj(fields) = &mut value {
        fields.retain(|(name, _)| !names.contains(&name.as_str()));
    }
    value
}

/// The object, with another value for one of its fields.
fn with(mut value: J, name: &str, new: J) -> J {
    if let J::Obj(fields) = &mut value
        && let Some((_, old)) = fields.iter_mut().find(|(field, _)| field == name)
    {
        *old = new;
    }
    value
}

fn list<T>(items: impl IntoIterator<Item = T>, encode: impl FnMut(T) -> J) -> J {
    J::Arr(items.into_iter().map(encode).collect())
}

/// A number of something. Go's `int` is a text, as `int64` is.
pub(crate) fn count(n: usize) -> J {
    J::str(n.to_string())
}

pub(crate) fn block(block: &Block) -> J {
    let data = J::obj([("txs", list(&block.data.txs, |tx| J::b64(&tx.0)))]);
    with(encode::block(block), "data", data)
}

pub(crate) fn tx_result(result: &ExecTxResult) -> J {
    without(encode::exec_tx_result(result), &["signers"])
}

pub(crate) fn check_tx(response: &ResponseCheckTx) -> J {
    let fields = encode::response_check_tx(response);
    let fields = without(fields, &["address", "priority", "sequence"]);
    // The SDK has no data at all for a transaction that it refuses.
    if response.code != 0 && response.data.is_empty() {
        return with(fields, "data", J::Null);
    }
    fields
}

pub(crate) fn info(info: &ResponseInfo) -> J {
    without(encode::response_info(info), &["timeout_info"])
}

pub(crate) fn query(path: &str, response: &ResponseQuery) -> J {
    encode::response_query_for_path(path, response)
}

pub(crate) fn block_results(height: i64, response: &ResponseFinalizeBlock) -> J {
    let results = encode::block_results(height, response);
    if response.tx_results.is_empty() {
        return results;
    }
    with(
        results,
        "txs_results",
        list(&response.tx_results, tx_result),
    )
}

pub(crate) fn tx_proof(root: &[u8], tx: &[u8], proof: &Proof) -> J {
    let Proof {
        total,
        index,
        leaf_hash,
        aunts,
    } = proof;
    J::obj([
        ("root_hash", J::hex(root)),
        ("data", J::b64(tx)),
        (
            "proof",
            J::obj([
                ("total", J::i64s(*total)),
                ("index", J::i64s(*index)),
                ("leaf_hash", J::b64(leaf_hash)),
                ("aunts", list(aunts, |hash| J::b64(hash))),
            ]),
        ),
    ])
}

/// What subscribers get (`ResultEvent`).
pub(crate) fn event(query: &str, message: &Message) -> J {
    let data = match &*message.data {
        EventData::NewBlock {
            block: new,
            block_id,
            result,
        } => {
            let response = encode::response_finalize_block(result);
            let response = without(response, &["timeout_info"]);
            let results = list(&result.tx_results, tx_result);
            let value = J::obj([
                ("block", block(new)),
                ("block_id", encode::block_id(block_id)),
                (
                    "result_finalize_block",
                    with(response, "tx_results", results),
                ),
            ]);
            let kind = J::str(message.data.type_name());
            J::obj([("type", kind), ("value", value)])
        }
        // The same as Celestia's.
        _ => J::Raw(message.data_json().to_owned()),
    };
    let events = message.events.iter();
    let events = events.map(|(name, values)| (name.clone(), list(values, J::str)));
    J::obj([
        ("query", J::str(query)),
        ("data", data),
        ("events", J::Obj(events.collect())),
    ])
}

pub(crate) fn node_info(info: &NodeInfo) -> J {
    let version = &info.protocol_version;
    J::obj([
        (
            "protocol_version",
            J::obj([
                ("p2p", J::u64s(version.p2p)),
                ("block", J::u64s(version.block)),
                ("app", J::u64s(version.app)),
            ]),
        ),
        ("id", J::str(&info.id)),
        ("listen_addr", J::str(&info.listen_addr)),
        ("network", J::str(&info.network)),
        ("version", J::str(&info.version)),
        ("channels", J::hex(&info.channels)),
        ("moniker", J::str(&info.moniker)),
        (
            "other",
            J::obj([
                ("tx_index", J::str(&info.other.tx_index)),
                ("rpc_address", J::str(&info.other.rpc_address)),
            ]),
        ),
    ])
}

/// `flowrate.Status`. What this node does not measure is 0.
fn flow(status: &MonitorStatus) -> J {
    let zero = || J::i64s(0);
    #[allow(
        clippy::cast_possible_truncation,
        reason = "bytes per second are far below the limits of the type"
    )]
    let rate = status.avg_rate.round() as i64;
    J::obj([
        ("Start", J::time(&ctypes::Time::ZERO)),
        ("Bytes", J::u64s(status.bytes)),
        ("Samples", zero()),
        ("InstRate", zero()),
        ("CurRate", zero()),
        ("AvgRate", J::i64s(rate)),
        ("PeakRate", zero()),
        ("BytesRem", zero()),
        ("Duration", J::str(status.duration.as_nanos().to_string())),
        ("Idle", zero()),
        ("TimeRem", zero()),
        ("Progress", J::num(0)),
        ("Active", J::Bool(true)),
    ])
}

pub(crate) fn peer(peer: &Peer) -> J {
    let ConnectionStatus {
        duration,
        send_monitor,
        recv_monitor,
        channels,
        ..
    } = peer.status();
    let channels = list(channels, |channel| {
        J::obj([
            ("ID", J::num(channel.id)),
            ("SendQueueCapacity", count(channel.send_queue_capacity)),
            ("SendQueueSize", J::i64s(channel.send_queue_size.into())),
            ("Priority", J::i64s(channel.priority.into())),
            ("RecentlySent", J::i64s(channel.recently_sent)),
        ])
    });
    J::obj([
        ("node_info", node_info(peer.node_info())),
        ("is_outbound", J::Bool(peer.is_outbound())),
        (
            "connection_status",
            J::obj([
                ("Duration", J::str(duration.as_nanos().to_string())),
                ("SendMonitor", flow(&send_monitor)),
                ("RecvMonitor", flow(&recv_monitor)),
                ("Channels", channels),
            ]),
        ),
        ("remote_ip", J::str(peer.remote_ip().to_string())),
    ])
}

fn bits(bits: &BitArray) -> J {
    if bits.is_nil() {
        return J::Null;
    }
    let bits = bits.0.iter().map(|bit| if *bit { 'x' } else { '_' });
    J::Str(bits.collect())
}

fn votes(rs: &RoundState) -> J {
    let strings = |votes: Option<&VoteSet>| match votes {
        Some(votes) => (
            list(votes.vote_strings(), J::Str),
            J::Str(votes.bit_array_string()),
        ),
        None => (J::Null, J::str("nil-BitArray")),
    };
    list(0..=rs.votes.round(), |round| {
        let (prevotes, prevote_bits) = strings(rs.votes.prevotes(round));
        let (precommits, precommit_bits) = strings(rs.votes.precommits(round));
        J::obj([
            ("round", J::num(round)),
            ("prevotes", prevotes),
            ("prevotes_bit_array", prevote_bits),
            ("precommits", precommits),
            ("precommits_bit_array", precommit_bits),
        ])
    })
}

/// The validator who proposes, as `ValidatorInfo`.
pub(crate) fn proposer(validators: &ValidatorSet) -> (Vec<u8>, i32) {
    let address = validators.proposer().map(|v| v.address.clone());
    let address = address.unwrap_or_default();
    let index = validators.get_by_address(&address).map_or(-1, |(i, _)| i);
    (address, index)
}

/// `RoundStateSimple`
pub(crate) fn round_state_summary(rs: &RoundState) -> J {
    let hash = |block: &Option<std::sync::Arc<Proposed>>| {
        J::hex(block.as_ref().map_or(&[], |block| block.hash()))
    };
    let (address, index) = proposer(&rs.validators);
    let place = format!("{}/{}/{}", rs.height, rs.round, rs.step.as_u32());
    J::obj([
        ("height/round/step", J::Str(place)),
        ("start_time", J::time(&rs.start_time)),
        ("proposal_block_hash", hash(&rs.proposal_block)),
        ("locked_block_hash", hash(&rs.locked_block)),
        ("valid_block_hash", hash(&rs.valid_block)),
        ("height_vote_set", votes(rs)),
        (
            "proposer",
            J::obj([("address", J::hex(&address)), ("index", J::num(index))]),
        ),
    ])
}

fn proposal(proposal: &Proposal) -> J {
    J::obj([
        ("Type", J::num(proposal.msg_type)),
        ("height", J::i64s(proposal.height)),
        ("round", J::num(proposal.round)),
        ("pol_round", J::num(proposal.pol_round)),
        ("block_id", encode::block_id(&proposal.block_id)),
        ("timestamp", J::time(&proposal.timestamp)),
        ("signature", J::b64n(&proposal.signature)),
    ])
}

fn last_commit(votes: &VoteSet) -> J {
    let majorities = votes.peer_maj23s().iter();
    let majorities = majorities.map(|(peer, block)| (peer.clone(), encode::block_id(block)));
    J::obj([
        ("votes", list(votes.vote_strings(), J::Str)),
        ("votes_bit_array", J::Str(votes.bit_array_string())),
        ("peer_maj_23s", J::Obj(majorities.collect())),
    ])
}

/// `RoundState`
pub(crate) fn round_state(rs: &RoundState) -> J {
    let full = |proposed: &Option<std::sync::Arc<Proposed>>| {
        proposed.as_ref().map_or(J::Null, |b| block(b.block()))
    };
    let parts = |parts: &Option<std::sync::Arc<PartSet>>| {
        parts.as_ref().map_or(J::Null, |parts| {
            let total = format!("{}/{}", parts.count(), parts.total());
            J::obj([
                ("count/total", J::Str(total)),
                ("parts_bit_array", bits(&BitArray(parts.bit_array()))),
            ])
        })
    };
    J::obj([
        ("height", J::i64s(rs.height)),
        ("round", J::num(rs.round)),
        ("step", J::num(rs.step.as_u32())),
        ("start_time", J::time(&rs.start_time)),
        ("commit_time", J::time(&rs.commit_time)),
        ("validators", encode::validator_set(&rs.validators)),
        ("proposal", rs.proposal.as_ref().map_or(J::Null, proposal)),
        ("proposal_block", full(&rs.proposal_block)),
        ("proposal_block_parts", parts(&rs.proposal_block_parts)),
        ("locked_round", J::num(rs.locked_round)),
        ("locked_block", full(&rs.locked_block)),
        ("locked_block_parts", parts(&rs.locked_block_parts)),
        ("valid_round", J::num(rs.valid_round)),
        ("valid_block", full(&rs.valid_block)),
        ("valid_block_parts", parts(&rs.valid_block_parts)),
        ("votes", votes(rs)),
        ("commit_round", J::num(rs.commit_round)),
        (
            "last_commit",
            rs.last_commit.as_ref().map_or(J::Null, last_commit),
        ),
        (
            "last_validators",
            encode::validator_set(&rs.last_validators),
        ),
        (
            "triggered_timeout_precommit",
            J::Bool(rs.triggered_timeout_precommit),
        ),
    ])
}

/// `PeerState`
pub(crate) fn peer_state(peer: &PeerState) -> J {
    let (rs, stats) = peer.round_state_and_stats();
    J::obj([
        (
            "round_state",
            J::obj([
                ("height", J::i64s(rs.height)),
                ("round", J::num(rs.round)),
                ("step", J::num(rs.step.as_u32())),
                ("start_time", J::time(&rs.start_time)),
                ("proposal", J::Bool(rs.proposal)),
                (
                    "proposal_block_part_set_header",
                    encode::part_set_header(&rs.proposal_block_part_set_header),
                ),
                ("proposal_block_parts", bits(&rs.proposal_block_parts)),
                ("proposal_pol_round", J::num(rs.proposal_pol_round)),
                ("proposal_pol", bits(&rs.proposal_pol)),
                ("prevotes", bits(&rs.prevotes)),
                ("precommits", bits(&rs.precommits)),
                ("last_commit_round", J::num(rs.last_commit_round)),
                ("last_commit", bits(&rs.last_commit)),
                ("catchup_commit_round", J::num(rs.catchup_commit_round)),
                ("catchup_commit", bits(&rs.catchup_commit)),
            ]),
        ),
        (
            "stats",
            J::obj([
                ("votes", J::str(stats.votes.to_string())),
                ("block_parts", J::str(stats.block_parts.to_string())),
            ]),
        ),
    ])
}
