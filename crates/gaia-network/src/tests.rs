#![allow(clippy::unwrap_used, clippy::panic, reason = "tests fail by panicking")]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use blocksync::msgs;
use celestia_core_proto::tendermint::blocksync as pb;
use crypto::ed25519;
use ctypes::proto::abci::{
    ExecTxResult, RequestFinalizeBlock, RequestPrepareProposal, RequestProcessProposal,
    ResponseFinalizeBlock,
};
use ctypes::{BlockId, Commit, CommitSig, Time, Vote};
use gaia_consensus::Blocks as _;
use gaia_execution::{Application, Config, Executor, State, Stores, at_genesis};
use nodestore::GenesisDoc;
use p2p::NodeKey;
use privval::{FilePv, FilePvKey, PrivValidator as _};
use prost::Message as _;

use crate::{BlockSync, Network};

const START: i64 = 1_700_000_000;

fn now() -> Time {
    Time::from_unix(START + 1_000_000, 0)
}

/// Its app hash depends on all blocks.
#[derive(Default)]
struct App {
    saved: (i64, Vec<u8>),
    next: (i64, Vec<u8>),
}

impl Application for App {
    fn last_block(&mut self) -> Result<(i64, Vec<u8>), String> {
        Ok(self.saved.clone())
    }

    /// Includes what Celestia takes for a wrapper of a transaction.
    fn prepare_proposal(&mut self, r: RequestPrepareProposal) -> Result<Vec<Vec<u8>>, String> {
        let wrapper = b"\x0a\x05inner\x12\x01\x01\x1a\x04INDX";
        Ok(vec![format!("tx {}", r.height).into(), wrapper.to_vec()])
    }

    fn process_proposal(&mut self, _: RequestProcessProposal) -> Result<bool, String> {
        Ok(true)
    }

    fn finalize_block(
        &mut self,
        request: RequestFinalizeBlock,
    ) -> Result<ResponseFinalizeBlock, String> {
        let hash = hash::sha256(&[&self.saved.1[..], &request.encode_to_vec()].concat()).to_vec();
        self.next = (request.height, hash.clone());
        Ok(ResponseFinalizeBlock {
            tx_results: vec![ExecTxResult::default(); request.txs.len()],
            app_hash: hash,
            ..ResponseFinalizeBlock::default()
        })
    }

    fn commit(&mut self) -> Result<i64, String> {
        self.saved = self.next.clone();
        Ok(0)
    }
}

type Node = Executor<App>;

fn key() -> FilePvKey {
    FilePvKey::from_priv_key(ed25519::private_key_from_seed(&[7; 32])).unwrap()
}

fn genesis() -> State {
    let key = STANDARD.encode(key().pub_key().bytes());
    let genesis = serde_json::json!({
        "genesis_time": "2023-11-14T22:13:20Z",
        "chain_id": "gaia-test",
        "initial_height": "5",
        "validators": [{
            "pub_key": {"type": "tendermint/PubKeyEd25519", "value": key},
            "power": "10",
        }],
    });
    let genesis = GenesisDoc::from_json(genesis.to_string().as_bytes(), now()).unwrap();
    at_genesis(&genesis).unwrap()
}

fn new_node() -> Node {
    let stores = Stores::in_memory().unwrap();
    stores.start(&genesis(), None).unwrap();
    Executor::open(App::default(), (), stores, Config::new(now)).unwrap()
}

fn commit(height: i64, id: BlockId) -> Commit {
    let address = key().pub_key().address();
    let time = Time::from_unix(START + height, 0);
    let mut vote = Vote {
        vote_type: 2,
        height,
        block_id: id.clone(),
        timestamp: time,
        validator_address: address.clone(),
        ..Vote::default()
    }
    .to_proto();
    let mut signer = FilePv::new(key(), None, None);
    signer.sign_vote("gaia-test", &mut vote).unwrap();
    Commit {
        height,
        block_id: id,
        signatures: vec![CommitSig {
            block_id_flag: 2,
            validator_address: address,
            timestamp: time,
            signature: vote.signature,
        }],
        ..Commit::default()
    }
}

/// Makes and executes blocks up to this height.
fn extend(node: &mut Node, to: i64) {
    loop {
        let chain = node.chain();
        let (height, last) = match chain.last_block_height {
            0 => (chain.initial_height, Commit::default()),
            last => (last + 1, node.seen_commit(last).unwrap()),
        };
        if height > to {
            return;
        }
        let proposer = key().pub_key().address();
        let (block, parts) = node.create_block(&chain, height, last, &proposer).unwrap();
        // It can be encoded again from what it was decoded to.
        assert_eq!(block.parts().unwrap().header(), parts.header());
        let commit = commit(height, block.id(&parts));
        node.save_block(&block, &parts, commit).unwrap();
        node.apply_block(&chain, &Arc::new(block), &parts).unwrap();
    }
}

fn start(node: &Node, seed: u8, listen: bool, peers: Vec<String>) -> (Arc<BlockSync>, Network) {
    let sync = BlockSync::new(node);
    let config = crate::Config {
        chain_id: "gaia-test".into(),
        app_version: 0,
        moniker: "test".into(),
        key: NodeKey::from_seed(&[seed; 32]),
        listen: listen.then(|| "tcp://127.0.0.1:0".into()),
        peers,
        allow_duplicate_ip: true,
        external: None,
        discovery: None,
        rpc: None,
    };
    let network = Network::start(config, vec![sync.clone()]).unwrap();
    (sync, network)
}

#[test]
fn nodes_get_blocks_from_each_other() {
    let mut source = new_node();
    extend(&mut source, 70);
    let (_, at_source) = start(&source, 1, true, vec![]);
    let mut middle = new_node();
    let (sync, at_middle) = start(&middle, 2, true, vec![at_source.address().unwrap()]);
    // This one is only connected with the one in the middle, which has no blocks yet.
    let mut last = new_node();
    let (last_sync, _at_last) = start(&last, 3, false, vec![at_middle.address().unwrap()]);

    // Without waiting for the next time that all are asked.
    let until = Instant::now() + Duration::from_secs(8);
    while sync.status().peers < 1 || last_sync.status().peers < 1 {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    }
    let until = Instant::now() + Duration::from_secs(40);
    // The last block has to wait for the commit in the next one.
    while middle.state().last_block_height < 69 || last.state().last_block_height < 68 {
        assert!(Instant::now() < until, "{:?} {:?}", sync, last_sync);
        sync.step(&mut middle, Duration::from_millis(5)).unwrap();
        last_sync.step(&mut last, Duration::from_millis(5)).unwrap();
    }
    assert!(sync.status().caught_up);
    // New blocks are noticed.
    extend(&mut source, 75);
    while last.state().last_block_height < 73 {
        assert!(Instant::now() < until, "{:?} {:?}", sync, last_sync);
        sync.step(&mut middle, Duration::from_millis(5)).unwrap();
        last_sync.step(&mut last, Duration::from_millis(5)).unwrap();
    }
    for height in 5..=73 {
        let block = source.stores().encoded_block(height).unwrap();
        assert!(block.is_some());
        assert_eq!(last.stores().encoded_block(height).unwrap(), block);
        assert_eq!(last.stores().commit(height), source.stores().commit(height));
    }
}

type Lie = fn(&mut pb::BlockResponse);

/// Syncs without a network from peers with the same blocks. The first one that is asked
/// for block 12 lies about it. Returns who gave which block first, and the peers that
/// were refused with the reasons.
fn sync_with(
    source: &Node,
    peers: &[&str],
    lie: Lie,
) -> (HashMap<i64, String>, Vec<(String, String)>) {
    let mut node = new_node();
    // It has some already.
    extend(&mut node, 8);
    let sync = BlockSync::new(&node);
    let server = BlockSync::new(source);
    let (requests, _errors) = sync.take_queues();
    let (mut first, mut refused) = (HashMap::new(), vec![]);
    let mut time = Instant::now();
    sync.start_pool(time.checked_sub(Duration::from_secs(9)).unwrap());
    let status = server.handle("node", &msgs::status_request()).unwrap();
    for peer in peers {
        sync.handle(peer, status.as_ref().unwrap()).unwrap();
    }
    for _ in 0..20_000 {
        time += Duration::from_millis(2);
        sync.tick(time);
        for request in requests.try_iter() {
            let peer = &request.peer_id;
            sync.owes(peer);
            let answer = server.handle("node", &msgs::block_request(request.height));
            let mut answer = answer.unwrap().unwrap();
            if request.height == 12 && !first.contains_key(&12) {
                let message = pb::Message::decode(&answer[..]).unwrap();
                let Some(pb::message::Sum::BlockResponse(mut response)) = message.sum else {
                    panic!("{message:?}");
                };
                lie(&mut response);
                answer = msgs::encode(pb::message::Sum::BlockResponse(response));
            }
            first.entry(request.height).or_insert(peer.clone());
            if let Err(error) = sync.handle(peer, &answer) {
                refused.push((peer.clone(), error));
                sync.forget(peer);
            }
        }
        while sync.step(&mut node, Duration::ZERO).unwrap().is_some() {}
        for &peer in peers {
            if sync.is_banned(peer) && !refused.iter().any(|(name, _)| name == peer) {
                refused.push((peer.into(), "banned".into()));
            }
        }
        if node.state().last_block_height == 29 {
            assert_eq!(sync.status().height, 30);
            for height in 5..30 {
                let block = |node: &Node| node.stores().encoded_block(height).unwrap();
                assert_eq!(block(&node), block(source));
            }
            return (first, refused);
        }
    }
    panic!("no progress: {refused:?}");
}

#[test]
fn refuses_wrong_blocks() {
    let mut source = new_node();
    extend(&mut source, 30);
    assert!(sync_with(&source, &["a"], |_| {}).1.is_empty());

    // What the block itself shows, when it arrives.
    let lies: [(Lie, &str); 4] = [
        (
            |r| r.block.as_mut().unwrap().data.as_mut().unwrap().txs[0][0] ^= 1,
            "invalid block: wrong Header.DataHash",
        ),
        (
            |r| r.block.as_mut().unwrap().last_commit = None,
            "invalid block: nil LastCommit",
        ),
        (|r| r.block = None, "a response without a block"),
        (
            |r| r.ext_commit = Some(Default::default()),
            "a block with an extended commit",
        ),
    ];
    for (lie, reason) in lies {
        let (gave, refused) = sync_with(&source, &["a", "b"], lie);
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert_eq!(refused[0].0, gave[&12]);
        assert!(refused[0].1.starts_with(reason), "{refused:?}");
    }

    // What only the commit shows. The peers that gave the block and the commit for it
    // both go.
    let lies: [(Lie, i64); 3] = [
        (
            |r| {
                let block = r.block.as_mut().unwrap();
                block.header.as_mut().unwrap().app_hash[0] ^= 1;
            },
            12,
        ),
        // Nothing else is wrong with this one.
        (
            |r| {
                let block = r.block.as_mut().unwrap();
                let txs = &mut block.data.as_mut().unwrap().txs;
                txs[0][0] ^= 1;
                let txs: Vec<_> = txs.iter().cloned().map(ctypes::Tx).collect();
                block.header.as_mut().unwrap().data_hash = gaia_consensus::data_hash(&txs);
            },
            12,
        ),
        (
            |r| {
                let block = r.block.as_mut().unwrap();
                let commit = block.last_commit.as_mut().unwrap();
                commit.signatures[0].signature[0] ^= 1;
                let commit = Commit::from_proto(commit).unwrap();
                block.header.as_mut().unwrap().last_commit_hash = commit.hash();
            },
            11,
        ),
    ];
    for (lie, height) in lies {
        let (gave, refused) = sync_with(&source, &["a", "b", "c", "d"], lie);
        let mut wrong = vec![gave[&height].clone(), gave[&(height + 1)].clone()];
        wrong.sort();
        wrong.dedup();
        let wrong: Vec<_> = wrong
            .into_iter()
            .map(|peer| (peer, "banned".into()))
            .collect();
        assert_eq!(refused, wrong);
    }
}

/// Even if the validators signed it.
#[test]
fn refuses_blocks_that_break_the_rules() {
    let mut node = new_node();
    extend(&mut node, 9);
    let chain = node.chain();
    let last = node.seen_commit(9).unwrap();
    let proposer = key().pub_key().address();
    let (good, _) = node.create_block(&chain, 10, last, &proposer).unwrap();
    let mut check = |block: ctypes::Block| {
        let block = gaia_consensus::Proposed::new(block).unwrap();
        let parts = block.parts().unwrap();
        let commit = commit(10, block.id(&parts));
        crate::blocksync::check(&mut node, &chain, &block, &parts, &commit)
    };
    assert_eq!(check(good.block().clone()), Ok(()));
    let mut wrong = good.block().clone();
    wrong.header.app_hash[0] ^= 1;
    // Its hash is not computed again if it is known.
    let wrong = ctypes::Block::new(wrong.header, wrong.data, wrong.evidence, wrong.last_commit);
    let error = check(wrong).unwrap_err();
    assert!(error.contains("AppHash"), "{error}");
}

#[test]
fn answers_as_comet_does() {
    use pb::message::Sum;

    let mut node = new_node();
    extend(&mut node, 9);
    let sync = BlockSync::new(&node);
    let ask = |sum: Sum| sync.handle("peer", &msgs::encode(sum));

    // The same bytes as if the whole message was encoded at once.
    let block = node.stores().encoded_block(8).unwrap().unwrap().0;
    let block = ctypes::proto::types::Block::decode(&block[..]).unwrap();
    let whole = msgs::encode(Sum::BlockResponse(pb::BlockResponse {
        block: Some(block),
        ext_commit: None,
    }));
    let request = |height| Sum::BlockRequest(pb::BlockRequest { height });
    assert_eq!(ask(request(8)), Ok(Some(whole.clone())));
    assert_eq!(ask(request(10)), Ok(Some(msgs::no_block_response(10))));
    assert_eq!(ask(request(4)), Ok(Some(msgs::no_block_response(4))));
    assert!(ask(request(-1)).is_err());
    let status = ask(Sum::StatusRequest(pb::StatusRequest {}));
    assert_eq!(status, Ok(Some(msgs::status_response(5, 9))));

    for (base, height) in [(-1, 5), (0, -1), (6, 5)] {
        let status = pb::StatusResponse { height, base };
        assert!(ask(Sum::StatusResponse(status)).is_err());
    }
    // Neither decoded nor kept if this node did not ask.
    let unasked = Err("a block that this node did not ask for".into());
    assert_eq!(sync.handle("peer", &whole), unasked);
    sync.owes("peer");
    assert_eq!(sync.handle("other", &whole), unasked);
    assert_eq!(sync.handle("peer", &whole), Ok(None));
    assert_eq!(sync.handle("peer", &whole), unasked);
    assert!(sync.handle("peer", &[0xff]).is_err());
}
