#![allow(clippy::unwrap_used, clippy::panic, reason = "tests fail by panicking")]

use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use consensus::ConsensusMessage as M;
use consensus::peer_state::PeerState;
use consensus::vote_set::BitArray;
use crypto::ed25519;
use ctypes::vote::{PRECOMMIT_TYPE, PREVOTE_TYPE};
use ctypes::{BlockId, DuplicateVoteEvidence, Evidence, PartSet, PartSetHeader, Proposal, Vote};
use gaia_consensus::{Event, Input, RoundState, RoundStep, Timeouts};
use gaia_execution::Stores;
use p2p::{NetAddress, NodeKey};
use privval::{FilePv, FilePvKey};

use crate::rounds::{
    Consensus, DATA_CHANNEL, Next, STATE_CHANNEL, VOTE_CHANNEL, VOTE_SET_BITS_CHANNEL, sent,
};
use crate::{Mempool, NotTaken, View, toy};

const MS: i64 = 1_000_000;

/// Enough for this computer to keep up, and otherwise short.
const TIMEOUTS: Timeouts = Timeouts {
    propose: 600 * MS,
    propose_delta: 500 * MS,
    prevote: 200 * MS,
    prevote_delta: 100 * MS,
    precommit: 200 * MS,
    precommit_delta: 100 * MS,
    commit: 100 * MS,
    skip_commit: false,
    create_empty_blocks: true,
    create_empty_blocks_interval: 0,
};

/// A node in its own thread.
struct Running {
    address: String,
    mempool: Mempool,
    stores: Stores,
    view: View,
    /// The app hash after each block.
    blocks: Receiver<(i64, Vec<u8>)>,
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Running {
    fn start(home: &Path, faulty: bool, peers: Vec<String>) -> Self {
        Self::with(home, faulty, TIMEOUTS, peers)
    }

    fn with(home: &Path, faulty: bool, timeouts: Timeouts, peers: Vec<String>) -> Self {
        Self::run(home, faulty, timeouts, peers, None)
    }

    /// Finds other nodes through these.
    fn discovers(home: &Path, seeds: Vec<String>) -> Self {
        Self::run(home, false, TIMEOUTS, vec![], Some(seeds))
    }

    fn run(
        home: &Path,
        faulty: bool,
        timeouts: Timeouts,
        peers: Vec<String>,
        seeds: Option<Vec<String>>,
    ) -> Self {
        let listen = Some("tcp://127.0.0.1:0".into());
        let mut node = toy::start(home, faulty, timeouts, listen, peers, seeds);
        let address = node.network().address().unwrap();
        let mempool = node.mempool().clone();
        let stores = node.executor().unwrap().stores().clone();
        let view = node.view();
        let (send, blocks) = channel();
        let (stop, stopped) = channel::<()>();
        let thread = std::thread::spawn(move || {
            while matches!(
                stopped.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ) {
                if node.step(Duration::from_millis(50)).unwrap() {
                    let state = node.executor().unwrap().state();
                    let block = (state.last_block_height, state.app_hash.clone());
                    let _ = send.send(block);
                }
            }
        });
        Self {
            address,
            mempool,
            stores,
            view,
            blocks,
            stop: Some(stop),
            thread: Some(thread),
        }
    }

    /// Waits until exactly these are connected.
    #[track_caller]
    fn wait_for_peers(&self, others: &[&Self]) {
        let mut others: Vec<_> = others.iter().map(|other| other.view.info().id).collect();
        others.sort();
        wait(|| {
            let peers = self.view.peers();
            let mut ids: Vec<_> = peers
                .iter()
                .map(|(peer, _)| peer.id().to_string())
                .collect();
            ids.sort();
            ids == others
        });
    }

    fn send(&self, tx: &str) {
        assert_eq!(self.mempool.check(tx.as_bytes()).unwrap().code, 0);
    }

    /// Waits until a block has this transaction, and returns its height.
    fn height_with(&self, tx: &str) -> i64 {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            let (first, last) = self.stores.heights();
            for height in first.max(1)..=last {
                let block = self.stores.block(height).unwrap().unwrap().0;
                if block.block().data.txs.iter().any(|t| t.0 == tx.as_bytes()) {
                    return height;
                }
            }
            assert!(Instant::now() < until, "{tx} is in no block");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits until it executed this block, and returns the app hash.
    fn hash_after(&self, height: i64) -> Vec<u8> {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let (at, hash) = self.blocks.recv_timeout(left).unwrap();
            if at == height {
                return hash;
            }
            assert!(at < height, "already at {at}, not {height}");
        }
    }
}

#[track_caller]
fn wait(mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < until, "it did not happen");
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop = None;
        let result = self.thread.take().unwrap().join();
        assert!(result.is_ok() || std::thread::panicking());
    }
}

/// One proposes blocks that the others refuse, one restarts, and one that is no
/// validator comes late. All execute the same blocks.
#[test]
fn validators_agree_over_the_network() {
    let dir = tempfile::tempdir().unwrap();
    let homes = toy::homes(dir.path(), 4, 1);
    let mut nodes: Vec<Running> = vec![];
    for (i, home) in homes[..4].iter().enumerate() {
        let peers = nodes.iter().map(|node| node.address.clone()).collect();
        nodes.push(Running::start(home, i == 0, peers));
    }
    let hash = nodes[0].hash_after(8);
    for node in &nodes[1..] {
        assert_eq!(node.hash_after(8), hash);
    }

    // The others are enough without it, and it catches up.
    drop(nodes.remove(3));
    let hash = nodes[0].hash_after(12);
    let peers: Vec<_> = nodes.iter().map(|node| node.address.clone()).collect();
    let back = Running::start(&homes[3], false, peers.clone());
    assert_eq!(back.hash_after(12), hash);
    // It only knows the one that restarted.
    let late = Running::start(&homes[4], false, vec![back.address.clone()]);
    assert_eq!(late.hash_after(12), hash);

    // Now it is needed.
    drop(nodes.remove(2));
    let hash = nodes[0].hash_after(18);
    for node in [&nodes[1], &back, &late] {
        assert_eq!(node.hash_after(18), hash);
    }
}

/// A transaction gets to the validators through others.
#[test]
fn transactions_get_into_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let homes = toy::homes(dir.path(), 2, 2);
    let a = Running::start(&homes[0], false, vec![]);
    // There is no block yet, as this one alone is not enough.
    a.send("user 1000 early");
    let b = Running::start(&homes[1], false, vec![a.address.clone()]);
    let c = Running::start(&homes[2], false, vec![b.address.clone()]);
    let d = Running::start(&homes[3], false, vec![c.address.clone()]);
    d.hash_after(4);
    let txs = ["one", "two", "three", "early"].map(|name| format!("user 1000 {name}"));
    for (node, tx) in [&d, &c, &a].into_iter().zip(&txs) {
        node.send(tx);
    }
    let heights = txs.each_ref().map(|tx| a.height_with(tx));
    let last = *heights.iter().max().unwrap();
    let hash = a.hash_after(last + 2);
    assert_eq!(d.hash_after(last + 2), hash);
    for node in [&a, &b, &c, &d] {
        assert_eq!(txs.each_ref().map(|tx| node.height_with(tx)), heights);
        // They are gone, and do not come back.
        assert!(node.mempool.is_empty());
        for tx in &txs {
            assert_eq!(node.mempool.check(tx.as_bytes()), Err(NotTaken::Known));
        }
    }
}

/// The nodes only know the first one, and find each other. They remember it.
#[test]
fn nodes_find_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let homes = toy::homes(dir.path(), 3, 0);
    let a = Running::discovers(&homes[0], vec![]);
    let b = Running::discovers(&homes[1], vec![a.address.clone()]);
    a.wait_for_peers(&[&b]);
    let c = Running::discovers(&homes[2], vec![a.address.clone()]);
    c.wait_for_peers(&[&a, &b]);
    b.wait_for_peers(&[&a, &c]);

    // Peers that send much that is new get into the better part of the book.
    let good = |node: &Running, peer: &Running| {
        let book = node.view.address_book().unwrap();
        book.is_good(&NetAddress::parse(&peer.address).unwrap())
    };
    wait(|| good(&c, &b));

    drop(c);
    let c = Running::discovers(&homes[2], vec![]);
    // As with CometBFT, the seeds are not in the book.
    c.wait_for_peers(&[&b]);
    let hash = c.hash_after(c.stores.heights().1 + 5);
    assert!(!hash.is_empty());
    // Only new votes and parts count. A local proposal or a part that
    // arrived first from another peer does not count towards b's total.
    let id = b.view.info().id;
    wait(|| {
        c.view.peers().into_iter().any(|(peer, state)| {
            peer.id().to_string() == id
                && state.is_some_and(|state| {
                    let (_, stats) = state.round_state_and_stats();
                    stats.votes >= 5 && stats.block_parts >= 3
                })
        })
    });
}

/// Evidence gets from a node that is no validator into a block, through another one.
#[test]
fn evidence_gets_into_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let homes = toy::homes(dir.path(), 2, 2);
    let a = Running::start(&homes[0], false, vec![]);
    let b = Running::start(&homes[1], false, vec![a.address.clone()]);
    let c = Running::start(&homes[2], false, vec![b.address.clone()]);
    let d = Running::start(&homes[3], false, vec![c.address.clone()]);
    d.hash_after(5);

    let block = |n: u8| BlockId {
        hash: vec![n; 32],
        part_set_header: PartSetHeader {
            total: 1,
            hash: vec![n; 32],
        },
    };
    let [one, other] = [1, 2].map(|n| sign(PRECOMMIT_TYPE, 4, 0, block(n)));
    let time = d.stores.meta(4).unwrap().unwrap().header.time;
    let validators = d.stores.validators(4).unwrap();
    let evidence = DuplicateVoteEvidence::new(one, other, time, &validators).unwrap();
    let evidence = Evidence::DuplicateVote(evidence);
    d.view.evidence().add_evidence(evidence.clone()).unwrap();

    let mut found = 0;
    wait(|| {
        let (first, last) = a.stores.heights();
        for height in first.max(found + 1)..=last {
            let block = a.stores.block(height).unwrap().unwrap().0;
            found = height;
            if !block.block().evidence.evidence.is_empty() {
                assert_eq!(
                    block.block().evidence.evidence,
                    std::slice::from_ref(&evidence)
                );
                return true;
            }
        }
        false
    });
    let hash = a.hash_after(found + 2);
    for node in [&b, &c, &d] {
        assert_eq!(node.hash_after(found + 2), hash);
    }
}

/// Two nodes have the key of the same validator. The others notice.
#[test]
fn others_notice_a_validator_that_signs_twice() {
    let dir = tempfile::tempdir().unwrap();
    let homes = toy::homes(dir.path(), 4, 1);
    for file in ["priv_validator_key.json", "priv_validator_state.json"] {
        std::fs::copy(homes[0].join(file), homes[4].join(file)).unwrap();
    }
    let mut nodes: Vec<Running> = vec![];
    for (i, home) in homes.iter().enumerate() {
        let peers = nodes.iter().map(|node| node.address.clone()).collect();
        // The two propose different blocks.
        nodes.push(Running::start(home, i == 4, peers));
    }
    let twice = sign(PREVOTE_TYPE, 3, 0, BlockId::default()).validator_address;
    let mut looked = 2;
    wait(|| {
        let last = nodes[1].stores.heights().1;
        while looked < last {
            looked += 1;
            let block = nodes[1].stores.block(looked).unwrap().unwrap().0;
            if let Some(evidence) = block.block().evidence.evidence.first() {
                let Evidence::DuplicateVote(evidence) = evidence else {
                    panic!("{evidence:?}");
                };
                let vote = evidence.vote_a.as_ref().unwrap();
                assert_eq!(vote.validator_address, twice);
                return true;
            }
        }
        false
    });
    let hash = nodes[1].hash_after(looked + 1);
    assert_eq!(nodes[2].hash_after(looked + 1), hash);
}

#[test]
fn blocks_wait_for_transactions() {
    let dir = tempfile::tempdir().unwrap();
    let homes = toy::homes(dir.path(), 2, 0);
    let timeouts = Timeouts {
        create_empty_blocks: false,
        ..TIMEOUTS
    };
    let a = Running::with(&homes[0], false, timeouts, vec![]);
    let b = Running::with(&homes[1], false, timeouts, vec![a.address.clone()]);
    // The first ones say who the validators are and what the app hash is.
    a.hash_after(3);
    std::thread::sleep(Duration::from_secs(2));
    let before = a.stores.heights().1;
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(a.stores.heights().1, before);

    b.send("user 1000 one");
    assert_eq!(a.height_with("user 1000 one"), before + 1);
    // The next one proves the app hash.
    let hash = a.hash_after(before + 2);
    assert_eq!(b.hash_after(before + 2), hash);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(a.stores.heights().1, before + 2);
}

fn step(height: i64, round: i32, step: RoundStep) -> M {
    M::NewRoundStep {
        height,
        round,
        step,
        seconds_since_start_time: 0,
        last_commit_round: if height == 3 { -1 } else { 0 },
    }
}

/// A chain with one validator that has executed some blocks, without other nodes. The
/// second value has the last state of its consensus.
fn alone(dir: &Path, to: i64) -> (Stores, RoundState) {
    let home = &toy::homes(dir, 1, 0)[0];
    let timeouts = Timeouts {
        commit: MS,
        ..TIMEOUTS
    };
    let mut node = toy::start(home, false, timeouts, None, vec![], None);
    while node.executor().unwrap().state().last_block_height < to {
        node.step(Duration::from_secs(5)).unwrap();
    }
    let stores = node.executor().unwrap().stores().clone();
    let state = node.consensus.state().unwrap();
    (stores, (*state).clone())
}

fn sign(vote_type: i32, height: i64, round: i32, block_id: BlockId) -> Vote {
    let key = FilePvKey::from_priv_key(ed25519::private_key_from_seed(&[0; 32])).unwrap();
    let vote = Vote {
        vote_type,
        height,
        round,
        block_id,
        timestamp: ctypes::Time::from_unix(1_800_000_000, 0),
        validator_address: key.pub_key().address(),
        ..Vote::default()
    };
    let mut vote = vote.to_proto();
    let mut signer = FilePv::new(key, None, None);
    privval::PrivValidator::sign_vote(&mut signer, "toy", &mut vote).unwrap();
    Vote::from_proto(&vote).unwrap()
}

/// What a peer gets until it lacks nothing.
struct Got {
    data: Vec<M>,
    votes: Vec<Vote>,
}

fn all_for(consensus: &Consensus, peer: &PeerState) -> Got {
    let (mut data, mut votes) = (vec![], vec![]);
    loop {
        assert!(data.len() < 1000);
        let prs = peer.round_state();
        match consensus.next_data(&prs, peer) {
            Next::Send(messages) => {
                for message in messages {
                    sent(&prs, peer, &message);
                    data.push(message);
                }
            }
            Next::Again => {}
            Next::Wait => break,
        }
    }
    while let Some(vote) = consensus.next_vote(&peer.round_state(), peer) {
        assert!(votes.len() < 1000);
        peer.set_has_vote(&vote);
        votes.push(vote);
    }
    Got { data, votes }
}

/// A consensus reactor with this state, and a peer that told its step.
fn reactor(stores: &Stores, rs: &RoundState) -> Arc<Consensus> {
    let consensus = Consensus::new(stores.clone(), 3);
    consensus.publish(rs);
    consensus.begin();
    consensus
}

fn peer_at(consensus: &Consensus, message: &M) -> PeerState {
    let peer = PeerState::new();
    let id = NodeKey::generate().id();
    let result = consensus.handle(id, &peer, STATE_CHANNEL, &message.encode());
    assert_eq!(result, Ok(()));
    peer
}

#[test]
fn peers_get_what_they_lack() {
    let dir = tempfile::tempdir().unwrap();
    // Block 10 has several parts.
    let (stores, mut rs) = alone(dir.path(), 12);
    assert_eq!(rs.height, 13);

    // One that is far behind gets the block and the commit for it.
    let consensus = reactor(&stores, &rs);
    let peer = peer_at(&consensus, &step(10, 2, RoundStep::Prevote));
    let got = all_for(&consensus, &peer);
    let id = stores.block_id(10).unwrap().unwrap();
    let mut parts = PartSet::from_header(&id.part_set_header, 65536);
    for message in &got.data {
        let M::BlockPart {
            height: 10,
            round: 2,
            part,
        } = message
        else {
            panic!("{message:?}");
        };
        assert!(parts.add_part(part).unwrap());
    }
    assert!(parts.total() > 1);
    let bytes = stores.encoded_block(10).unwrap().unwrap().0;
    assert_eq!(parts.get_bytes().unwrap(), bytes);
    let commit = stores.commit_in_next_block(10).unwrap().unwrap();
    let votes: Vec<_> = got.votes.iter().map(|v| (v.height, &v.signature)).collect();
    assert_eq!(votes, [(10, &commit.signatures[0].signature)]);
    // It is asked for the votes that it has.
    let prs = peer.round_state();
    let Some(M::VoteSetMaj23 {
        height: 10,
        round: 0,
        vote_type: PRECOMMIT_TYPE,
        block_id,
    }) = consensus.majority(&prs, 3)
    else {
        panic!("{:?}", consensus.majority(&prs, 3));
    };
    assert_eq!(block_id, id);
    assert!((0..3).all(|which| consensus.majority(&prs, which).is_none()));

    // It has other parts than those of the committed block.
    let peer = peer_at(&consensus, &step(10, 2, RoundStep::Prevote));
    let other = M::NewValidBlock {
        height: 10,
        round: 2,
        block_part_set_header: PartSetHeader {
            total: 2,
            hash: vec![1; 32],
        },
        block_parts: BitArray::new(2),
        is_commit: false,
    };
    let id = NodeKey::generate().id();
    consensus
        .handle(id, &peer, STATE_CHANNEL, &other.encode())
        .unwrap();
    assert!(all_for(&consensus, &peer).data.is_empty());

    // One that only lacks the last block gets the precommits that this node has.
    let peer = peer_at(&consensus, &step(12, 0, RoundStep::Prevote));
    let got = all_for(&consensus, &peer);
    assert_eq!(got.data.len(), 1);
    let votes: Vec<_> = got.votes.iter().map(|v| (v.height, v.vote_type)).collect();
    assert_eq!(votes, [(12, PRECOMMIT_TYPE)]);

    // One at this height. In round 1, a block is proposed again that more than 2/3
    // prevoted in round 0.
    let (_, id) = stores.block(12).unwrap().unwrap();
    let bytes = stores.encoded_block(12).unwrap().unwrap().0;
    let parts = PartSet::from_data(&bytes, 65536).unwrap();
    rs.votes.set_round(1);
    for vote in [
        sign(PREVOTE_TYPE, 13, 0, id.clone()),
        sign(PRECOMMIT_TYPE, 13, 0, BlockId::default()),
        sign(PREVOTE_TYPE, 13, 1, id.clone()),
    ] {
        assert_eq!(rs.votes.add_vote(&vote, ""), Ok(true));
    }
    (rs.round, rs.step) = (1, RoundStep::Prevote);
    let proposal = Proposal {
        height: 13,
        round: 1,
        pol_round: 0,
        block_id: id.clone(),
        ..Proposal::default()
    };
    rs.proposal = Some(proposal.clone());
    rs.proposal_block_parts = Some(Arc::new(parts.clone()));
    let consensus = reactor(&stores, &rs);
    let peer = peer_at(&consensus, &step(13, 1, RoundStep::Propose));
    let got = all_for(&consensus, &peer);
    let pol = M::ProposalPol {
        height: 13,
        proposal_pol_round: 0,
        proposal_pol: BitArray(vec![true]),
    };
    let part = M::BlockPart {
        height: 13,
        round: 1,
        part: parts.get_part(0).unwrap(),
    };
    assert_eq!(got.data, [M::Proposal(proposal), pol, part]);
    let votes: Vec<_> = got.votes.iter().map(|v| (v.round, v.vote_type)).collect();
    assert_eq!(votes, [(0, PREVOTE_TYPE), (1, PREVOTE_TYPE)]);
    let prs = peer.round_state();
    let majority = |round| {
        Some(M::VoteSetMaj23 {
            height: 13,
            round,
            vote_type: PREVOTE_TYPE,
            block_id: id.clone(),
        })
    };
    let majorities: Vec<_> = (0..4).map(|i| consensus.majority(&prs, i)).collect();
    assert_eq!(majorities, [majority(1), None, majority(0), None]);

    // One in an earlier round gets the votes of that round, and no proposal.
    let peer = peer_at(&consensus, &step(13, 0, RoundStep::PrevoteWait));
    let got = all_for(&consensus, &peer);
    assert!(got.data.is_empty());
    let votes: Vec<_> = got.votes.iter().map(|v| (v.round, v.vote_type)).collect();
    assert_eq!(votes, [(0, PREVOTE_TYPE), (0, PRECOMMIT_TYPE)]);
    // This node has nothing for others that are ahead, or of whom it knows nothing.
    for peer in [
        peer_at(&consensus, &step(13, 2, RoundStep::Propose)),
        peer_at(&consensus, &step(14, 0, RoundStep::Propose)),
        PeerState::new(),
    ] {
        let got = all_for(&consensus, &peer);
        assert!(got.data.is_empty() && got.votes.is_empty());
    }
    // A peer waits for the start of the height, and may lack a late precommit.
    let peer = peer_at(&consensus, &step(13, 0, RoundStep::NewHeight));
    let first = consensus.next_vote(&peer.round_state(), &peer).unwrap();
    assert_eq!((first.height, first.vote_type), (12, PRECOMMIT_TYPE));
}

#[test]
fn refuses_wrong_messages() {
    let dir = tempfile::tempdir().unwrap();
    let (stores, rs) = alone(dir.path(), 5);
    let consensus = Consensus::new(stores, 3);
    let peer = PeerState::new();
    let id = NodeKey::generate().id();
    let give = |channel, message: &M| consensus.handle(id, &peer, channel, &message.encode());

    let vote = sign(PREVOTE_TYPE, 6, 0, BlockId::default());
    let header = PartSetHeader {
        total: 1,
        hash: vec![1; 32],
    };
    let proposal = |total| {
        M::Proposal(Proposal {
            height: 6,
            pol_round: -1,
            block_id: BlockId {
                hash: vec![1; 32],
                part_set_header: PartSetHeader {
                    total,
                    ..header.clone()
                },
            },
            msg_type: 32,
            signature: vec![1; 64],
            ..Proposal::default()
        })
    };
    // Block sync still runs, or consensus recovers. Nobody hears of its state.
    consensus.events()(&rs, &Event::NewRoundStep);
    assert!(consensus.state().is_none());
    consensus.publish(&rs);
    give(STATE_CHANNEL, &step(6, 0, RoundStep::Propose)).unwrap();
    give(VOTE_CHANNEL, &M::Vote(vote.clone())).unwrap();
    give(DATA_CHANNEL, &proposal(1)).unwrap();
    assert_eq!(peer.height(), 6);
    assert!(consensus.take_inputs().is_empty());

    consensus.begin();
    let next = RoundState {
        round: 1,
        ..rs.clone()
    };
    consensus.events()(&next, &Event::NewRoundStep);
    assert_eq!(consensus.state().unwrap().round, 1);
    consensus.publish(&rs);
    give(VOTE_CHANNEL, &M::Vote(vote.clone())).unwrap();
    give(DATA_CHANNEL, &proposal(1)).unwrap();
    let inputs = consensus.take_inputs();
    assert_eq!(inputs[0], Input::Vote(vote.clone()));
    assert!(matches!(&inputs[1..], [Input::Proposal(_)]));
    // The peer has what it sent.
    let prs = peer.round_state();
    assert!(prs.proposal);
    assert!(prs.prevotes.get(0));

    let wrong_step = |height, last_commit_round| M::NewRoundStep {
        height,
        round: 0,
        step: RoundStep::Propose,
        seconds_since_start_time: 0,
        last_commit_round,
    };
    let bits = |votes| M::VoteSetBits {
        height: 6,
        round: 0,
        vote_type: PREVOTE_TYPE,
        block_id: BlockId::default(),
        votes: BitArray::new(votes),
    };
    let has_vote = |vote_type, index| M::HasVote {
        height: 6,
        round: 0,
        vote_type,
        index,
    };
    for (channel, message) in [
        (STATE_CHANNEL, wrong_step(2, 0)),
        (STATE_CHANNEL, wrong_step(3, 0)),
        (STATE_CHANNEL, wrong_step(4, -1)),
        (STATE_CHANNEL, step(6, -1, RoundStep::Propose)),
        (STATE_CHANNEL, has_vote(3, 0)),
        (STATE_CHANNEL, has_vote(PREVOTE_TYPE, -1)),
        (DATA_CHANNEL, proposal(0)),
        (DATA_CHANNEL, proposal(1 << 20)),
        (VOTE_SET_BITS_CHANNEL, bits(10_001)),
    ] {
        assert!(give(channel, &message).is_err(), "{message:?}");
    }
    assert!(consensus.handle(id, &peer, STATE_CHANNEL, &[0xff]).is_err());
    assert!(consensus.handle(id, &peer, STATE_CHANNEL, &[]).is_err());
    // Not where they belong. CometBFT leaves room for later versions.
    for (channel, message) in [
        (STATE_CHANNEL, M::Vote(vote.clone())),
        (DATA_CHANNEL, M::Vote(vote)),
        (VOTE_CHANNEL, has_vote(PREVOTE_TYPE, 0)),
    ] {
        assert_eq!(give(channel, &message), Ok(()));
    }
    assert!(consensus.take_inputs().is_empty());
}
