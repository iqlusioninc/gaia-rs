//! Validators that agree on blocks, make and execute them, and restart now and then,
//! while another one signs two votes at once.
#![allow(clippy::unwrap_used, clippy::panic, reason = "tests fail by panicking")]

use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use consensus::wal::{MemWal, MemWalDisk, TimedWalMessage, WalError, WalMessage};
use consensus::{ConsensusMessage, Wal};
use crypto::ed25519;
use ctypes::proto::abci::{
    ExecTxResult, Misbehavior, RequestFinalizeBlock, RequestPrepareProposal,
    RequestProcessProposal, ResponseFinalizeBlock, ValidatorUpdate,
};
use ctypes::{BlockId, PartSetHeader, Time, Tx, Vote};
use gaia_consensus::{Input, Parts, Runner};
use nodestore::GenesisDoc;
use privval::{FilePv, FilePvKey, PrivValidator as _};
use prost::Message as _;

use crate::{Application, Config, Executor, State, Stores, Transactions, at_genesis};

const HONEST: usize = 3;
const HEIGHTS: i64 = 12;
const START: i64 = 1_700_000_000;

/// All blocks are from before this.
fn now() -> Time {
    Time::from_unix(START + 1_000_000, 0)
}

/// What an application saves.
#[derive(Debug, Clone, Default, PartialEq)]
struct Saved {
    height: i64,
    hash: Vec<u8>,
    txs: usize,
    misbehavior: Vec<(i64, Misbehavior)>,
}

#[derive(Clone)]
struct App {
    saved: Arc<Mutex<Saved>>,
    executed: Option<Saved>,
    /// Gets more power after a while.
    promoted: ValidatorUpdate,
}

impl Application for App {
    fn last_block(&mut self) -> Result<(i64, Vec<u8>), String> {
        let saved = self.saved.lock().unwrap();
        Ok((saved.height, saved.hash.clone()))
    }

    fn prepare_proposal(&mut self, r: RequestPrepareProposal) -> Result<Vec<Vec<u8>>, String> {
        Ok(r.txs)
    }

    fn process_proposal(&mut self, _: RequestProcessProposal) -> Result<bool, String> {
        Ok(true)
    }

    fn finalize_block(
        &mut self,
        request: RequestFinalizeBlock,
    ) -> Result<ResponseFinalizeBlock, String> {
        let mut next = self.saved.lock().unwrap().clone();
        assert_eq!(request.height, next.height + 1);
        next.height = request.height;
        next.txs += request.txs.len();
        next.hash = hash::sha256(&[&next.hash[..], &request.encode_to_vec()].concat()).to_vec();
        for misbehavior in &request.misbehavior {
            next.misbehavior.push((request.height, misbehavior.clone()));
        }
        let hash = next.hash.clone();
        self.executed = Some(next);
        Ok(ResponseFinalizeBlock {
            tx_results: vec![ExecTxResult::default(); request.txs.len()],
            validator_updates: (request.height == 4)
                .then(|| self.promoted.clone())
                .into_iter()
                .collect(),
            app_hash: hash,
            ..ResponseFinalizeBlock::default()
        })
    }

    fn commit(&mut self) -> Result<i64, String> {
        *self.saved.lock().unwrap() = self.executed.take().unwrap();
        Ok(0)
    }
}

struct OneEach;

impl Transactions for OneEach {
    fn next(&mut self, _: i64, _: i64) -> Vec<Vec<u8>> {
        vec![b"tx".to_vec()]
    }

    fn committed(
        &mut self,
        _: &mut dyn Application,
        _: &State,
        _: &[Tx],
        _: &[ExecTxResult],
    ) -> Result<(), String> {
        Ok(())
    }
}

/// Peers may get a message once it is synced to the log.
struct SharedLog(MemWal, Arc<Mutex<Vec<Input>>>);

impl Wal for SharedLog {
    fn write(&mut self, entry: &TimedWalMessage) -> Result<(), WalError> {
        self.0.write(entry)
    }

    fn write_sync(&mut self, entry: &TimedWalMessage) -> Result<(), WalError> {
        self.0.write_sync(entry)?;
        if let WalMessage::MsgInfo { msg, .. } = &entry.msg {
            let message = match msg.clone() {
                ConsensusMessage::Proposal(proposal) => Input::Proposal(proposal),
                ConsensusMessage::BlockPart {
                    height,
                    round,
                    part,
                } => Input::Part {
                    height,
                    round,
                    part,
                },
                ConsensusMessage::Vote(vote) => Input::Vote(vote),
                other => panic!("{other:?}"),
            };
            self.1.lock().unwrap().push(message);
        }
        Ok(())
    }

    fn flush_and_sync(&mut self) -> Result<(), WalError> {
        self.0.flush_and_sync()
    }

    fn search_for_end_height(
        &mut self,
        height: i64,
    ) -> Result<Option<Vec<TimedWalMessage>>, WalError> {
        self.0.search_for_end_height(height)
    }

    fn repair(&mut self) -> Result<(), WalError> {
        self.0.repair()
    }
}

struct Node {
    app: App,
    stores: tempfile::TempDir,
    log: MemWalDisk,
    signer: tempfile::TempDir,
}

type Clock = Arc<Mutex<Time>>;

impl Node {
    fn start(
        &self,
        clock: &Clock,
        sent: &Arc<Mutex<Vec<Input>>>,
    ) -> Runner<Executor<App, OneEach>> {
        let stores = Stores::open(self.stores.path()).unwrap();
        let blocks = Executor::open(self.app.clone(), OneEach, stores, Config::new(now)).unwrap();
        let log = MemWal::open(self.log.clone(), *clock.lock().unwrap()).unwrap();
        let dir = self.signer.path();
        let signer = FilePv::load(dir.join("key.json"), dir.join("state.json")).unwrap();
        let clock = clock.clone();
        let chain = blocks.chain();
        let parts = Parts {
            log: Box::new(SharedLog(log, sent.clone())),
            signer: Some(Box::new(signer)),
            clock: Box::new(move || *clock.lock().unwrap()),
            events: Box::new(|_, _| {}),
            blocks,
        };
        Runner::start(gaia_consensus::Config::default(), chain, parts).unwrap()
    }
}

#[test]
fn validators_agree_and_report_who_signs_twice() {
    let keys: Vec<_> = (1..=4)
        .map(|i| ed25519::private_key_from_seed(&[i; 32]))
        .map(|key| FilePvKey::from_priv_key(key).unwrap())
        .collect();
    let validators: Vec<_> = keys
        .iter()
        .map(|key| {
            let key = STANDARD.encode(key.pub_key().bytes());
            serde_json::json!({
                "pub_key": {"type": "tendermint/PubKeyEd25519", "value": key},
                "power": "10",
            })
        })
        .collect();
    let genesis = serde_json::json!({
        "genesis_time": "2023-11-14T22:13:20Z", "chain_id": "gaia-test", "validators": validators,
    });
    let genesis = GenesisDoc::from_json(genesis.to_string().as_bytes(), now()).unwrap();
    let genesis = at_genesis(&genesis).unwrap();
    let nodes: Vec<Node> = keys[..HONEST]
        .iter()
        .map(|key| {
            let node = Node {
                app: App {
                    saved: Arc::default(),
                    executed: None,
                    promoted: ValidatorUpdate {
                        pub_key: Some(keys[0].pub_key().to_proto()),
                        power: 15,
                    },
                },
                stores: tempfile::tempdir().unwrap(),
                log: MemWalDisk::default(),
                signer: tempfile::tempdir().unwrap(),
            };
            let stores = Stores::open(node.stores.path()).unwrap();
            stores.start(&genesis, None).unwrap();
            let dir = node.signer.path();
            let files = [dir.join("key.json"), dir.join("state.json")].map(Some);
            let [key_file, state_file] = files;
            FilePv::new(key.clone(), key_file, state_file)
                .save()
                .unwrap();
            node
        })
        .collect();

    let clock: Clock = Arc::new(Mutex::new(Time::from_unix(START, 0)));
    let sent = Arc::new(Mutex::new(vec![]));
    let mut runners: Vec<_> = nodes.iter().map(|n| Some(n.start(&clock, &sent))).collect();

    // The fourth one votes for two blocks that do not exist.
    let cheater = keys[HONEST].pub_key().address();
    let (index, _) = genesis.validators.get_by_address(&cheater).unwrap();
    for hash in [1, 2] {
        let id = BlockId {
            hash: vec![hash; 32],
            part_set_header: PartSetHeader {
                total: 1,
                hash: vec![hash; 32],
            },
        };
        let mut vote = Vote {
            vote_type: 1,
            height: 2,
            round: 0,
            block_id: id,
            timestamp: Time::from_unix(START + 1, 0),
            validator_address: cheater.clone(),
            validator_index: index,
            ..Vote::default()
        }
        .to_proto();
        // Each signer only knows of one of them.
        let mut signer = FilePv::new(keys[HONEST].clone(), None, None);
        signer.sign_vote("gaia-test", &mut vote).unwrap();
        let vote = Vote::from_proto(&vote).unwrap();
        sent.lock().unwrap().push(Input::Vote(vote));
    }

    let done = |node: &Node| node.app.saved.lock().unwrap().height >= HEIGHTS;
    let mut restarts = 0;
    for turn in 0..5000 {
        if nodes.iter().all(done) {
            break;
        }
        if turn % 50 == 49 {
            // The databases can only be open once.
            let i = turn / 50 % HONEST;
            runners[i] = None;
            runners[i] = Some(nodes[i].start(&clock, &sent));
            restarts += 1;
        }
        let messages = sent.lock().unwrap().clone();
        for runner in runners.iter_mut().flatten() {
            while runner.advance().unwrap() {}
            for message in &messages {
                let height = runner.machine().round_state().height;
                let current = match message {
                    Input::Proposal(p) => p.height == height,
                    Input::Part { height: h, .. } => *h == height,
                    Input::Vote(v) => v.height == height || v.height + 1 == height,
                };
                if current {
                    runner.receive(message.clone(), "peer").unwrap();
                    while runner.advance().unwrap() {}
                }
            }
        }
        let mut now = clock.lock().unwrap();
        let nanos = now.nanos + 200_000_000;
        *now = Time::from_unix(
            now.seconds + i64::from(nanos / 1_000_000_000),
            nanos % 1_000_000_000,
        );
    }

    let first = nodes[0].app.saved.lock().unwrap().clone();
    assert!(first.height >= HEIGHTS, "no progress: {first:?}");
    assert!(first.txs > 0);
    assert!(restarts > 0);
    let [(height, misbehavior)] = &first.misbehavior[..] else {
        panic!("{:?}", first.misbehavior);
    };
    assert!(*height > 2);
    assert_eq!(misbehavior.height, 2);
    assert_eq!(misbehavior.validator.clone().unwrap().address, cheater);
    let mut blocks = vec![];
    for (node, runner) in nodes.iter().zip(&mut runners) {
        assert_eq!(
            node.app.saved.lock().unwrap().misbehavior,
            first.misbehavior
        );
        let executor = runner.as_mut().unwrap().blocks();
        assert_eq!(executor.evidence().size(), 0);
        assert_eq!(executor.state().validators.total_voting_power(), 45);
        blocks.push(executor.stores().block(HEIGHTS).unwrap().unwrap());
    }
    // It has the app hash of all before.
    assert!(blocks.iter().all(|block| *block == blocks[0]));
}
