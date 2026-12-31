//! Compares everything with what CometBFT did with the same chains.
//! `testdata/record_test.go` writes the file. `CHAINS` names another one.
#![allow(clippy::unwrap_used, clippy::panic, reason = "tests fail by panicking")]

use std::collections::{BTreeMap, HashMap};
use std::io::Read as _;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ctypes::proto::abci::{
    ExecTxResult, RequestFinalizeBlock, RequestPrepareProposal, RequestProcessProposal,
    ResponseFinalizeBlock,
};
use ctypes::proto::{state as pbs, types as pb};
use ctypes::{BLOCK_PART_SIZE_BYTES, Commit, Evidence, PartSet, Time, Tx, Vote};
use gaia_consensus::{Blocks, Proposed};
use kvdb::{KvBackend, KvIter, MemBackend, WriteBatch};
use nodestore::GenesisDoc;
use prost::Message;
use serde::Deserialize;
use serde_json::Value;

use crate::{Application, Config, Executor, OpenError, State, Stores, Transactions, at_genesis};

#[derive(Deserialize)]
struct RecordedCheck {
    what: String,
    block: String,
    #[serde(default)]
    error: String,
}

#[derive(Deserialize)]
struct RecordedEvidence {
    evidence: String,
    #[serde(default)]
    error: String,
}

#[derive(Deserialize)]
struct RecordedBlock {
    #[serde(default)]
    conflicts: Vec<[String; 2]>,
    #[serde(default)]
    peers: Vec<RecordedEvidence>,
    commit: String,
    proposer: String,
    txs: Option<Vec<String>>,
    reaped: [i64; 2],
    prepare: String,
    prepared: Option<Vec<String>>,
    #[serde(default)]
    created: String,
    #[serde(default)]
    panic: String,
    checks: Vec<RecordedCheck>,
    block: String,
    process: String,
    seen: String,
    finalize: String,
    response: String,
    retain: i64,
    #[serde(default)]
    error: String,
    #[serde(default)]
    state: String,
    pending: u32,
    changes: BTreeMap<String, BTreeMap<String, String>>,
}

#[derive(Deserialize)]
struct RecordedChain {
    genesis: Value,
    state: String,
    blocks: Vec<RecordedBlock>,
}

fn recordings() -> Vec<RecordedChain> {
    let stored = include_bytes!("../testdata/chains.json.gz").to_vec();
    let bytes = std::env::var("CHAINS").map_or(stored, |path| std::fs::read(path).unwrap());
    let mut json = String::new();
    flate2::read::GzDecoder::new(&bytes[..])
        .read_to_string(&mut json)
        .unwrap();
    serde_json::from_str(&json).unwrap()
}

fn bytes(base64: &str) -> Vec<u8> {
    STANDARD.decode(base64).unwrap()
}

fn proto<M: Message + Default>(base64: &str) -> M {
    ctypes::gogo_decode(&bytes(base64)).unwrap()
}

fn commit(base64: &str) -> Commit {
    Commit::from_proto(&proto(base64)).unwrap()
}

fn list(txs: Option<&Vec<String>>) -> Vec<Vec<u8>> {
    txs.into_iter().flatten().map(|tx| bytes(tx)).collect()
}

fn state(base64: &str) -> State {
    State::from_proto(&proto(base64)).unwrap()
}

/// Celestia's state also has timeouts.
fn state_bytes(state: &State) -> Vec<u8> {
    let mut state = state.to_proto().unwrap();
    state.timeout_info = None;
    state.encode_to_vec()
}

fn parts(bytes: &[u8]) -> PartSet {
    PartSet::from_data(bytes, BLOCK_PART_SIZE_BYTES).unwrap()
}

/// CometBFT compares with the clock of the computer. No block is near this time.
fn now() -> Time {
    Time::from_unix(1_750_000_000, 0)
}

/// Fails for good at some point.
#[derive(Clone, Default)]
struct Power(Arc<Mutex<Option<usize>>>);

impl Power {
    fn point(&self) -> Result<(), String> {
        match &mut *self.0.lock().unwrap() {
            Some(0) => Err("crash".into()),
            Some(left) => {
                *left -= 1;
                Ok(())
            }
            None => Ok(()),
        }
    }
}

struct Database(Arc<MemBackend>, Power);

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a database")
    }
}

impl KvBackend for Database {
    fn get(&self, key: &[u8]) -> kvdb::Result<Option<Vec<u8>>> {
        self.0.get(key)
    }

    fn range(&self, start: Option<&[u8]>, end: Option<&[u8]>, back: bool) -> kvdb::Result<KvIter> {
        self.0.range(start, end, back)
    }

    fn write(&self, batch: WriteBatch) -> kvdb::Result<()> {
        self.1.point().map_err(kvdb::Error)?;
        self.0.write(batch)
    }

    fn sync(&self) -> kvdb::Result<()> {
        Ok(())
    }
}

/// What survives a crash.
#[derive(Clone, Default)]
struct Disk {
    blocks: Arc<MemBackend>,
    states: Arc<MemBackend>,
    evidence: Arc<MemBackend>,
    /// The height and app hash of the application.
    app: Arc<Mutex<(i64, Vec<u8>)>>,
}

type Contents = BTreeMap<String, Vec<u8>>;

fn contents(database: &MemBackend) -> Contents {
    let all = database.range(None, None, false).unwrap();
    all.map(|entry| {
        let (key, mut value) = entry.unwrap();
        if key == b"stateKey" {
            let state: pbs::State = ctypes::gogo_decode(&value).unwrap();
            value = state_bytes(&State::from_proto(&state).unwrap());
        }
        if key.starts_with(b"consensusParamsKey:") {
            // Go writes an empty message if they are those of an earlier height.
            let mut info: pbs::ConsensusParamsInfo = ctypes::gogo_decode(&value).unwrap();
            info.consensus_params.get_or_insert_default();
            value = info.encode_to_vec();
        }
        (hex::encode(key), value)
    })
    .collect()
}

impl Disk {
    fn stores(&self, power: &Power) -> Stores {
        let on = |database: &Arc<MemBackend>| Arc::new(Database(database.clone(), power.clone()));
        Stores::with(on(&self.blocks), on(&self.states), on(&self.evidence)).unwrap()
    }

    fn copy(&self) -> Self {
        let copy = |database: &MemBackend| {
            let mut batch = WriteBatch::new();
            for entry in database.range(None, None, false).unwrap() {
                let (key, value) = entry.unwrap();
                batch.put(key, value);
            }
            let copy = MemBackend::default();
            copy.write(batch).unwrap();
            Arc::new(copy)
        };
        Self {
            blocks: copy(&self.blocks),
            states: copy(&self.states),
            evidence: copy(&self.evidence),
            app: Arc::new(Mutex::new(self.app.lock().unwrap().clone())),
        }
    }

    fn databases(&self) -> [(&'static str, Contents); 3] {
        [
            ("blocks", contents(&self.blocks)),
            ("states", contents(&self.states)),
            ("evidence", contents(&self.evidence)),
        ]
    }
}

/// Answers as in the recording, and remembers the requests.
struct App {
    disk: Disk,
    power: Power,
    responses: HashMap<i64, (ResponseFinalizeBlock, i64)>,
    prepared: Vec<Vec<u8>>,
    prepare: Option<RequestPrepareProposal>,
    process: Option<RequestProcessProposal>,
    finalize: Vec<RequestFinalizeBlock>,
    executed: Option<(i64, Vec<u8>)>,
}

impl Application for App {
    fn last_block(&mut self) -> Result<(i64, Vec<u8>), String> {
        Ok(self.disk.app.lock().unwrap().clone())
    }

    fn prepare_proposal(
        &mut self,
        request: RequestPrepareProposal,
    ) -> Result<Vec<Vec<u8>>, String> {
        self.prepare = Some(request);
        Ok(self.prepared.clone())
    }

    fn process_proposal(&mut self, request: RequestProcessProposal) -> Result<bool, String> {
        self.process = Some(request);
        Ok(true)
    }

    fn finalize_with_context(
        &mut self,
        request: RequestFinalizeBlock,
        context: crate::BlockContext<'_>,
    ) -> Result<ResponseFinalizeBlock, String> {
        let header = &context.block.header;
        assert_eq!(request.height, header.height);
        assert_eq!(context.validators.hash(), header.validators_hash);
        let votes = &request.decided_last_commit.as_ref().unwrap().votes;
        assert_eq!(votes.len(), context.last_validators.size());
        for (vote, validator) in votes.iter().zip(&context.last_validators.validators) {
            let signer = vote.validator.as_ref().unwrap();
            assert_eq!(signer.address, validator.address);
            assert_eq!(signer.power, validator.voting_power);
        }
        self.finalize_block(request)
    }

    fn finalize_block(
        &mut self,
        request: RequestFinalizeBlock,
    ) -> Result<ResponseFinalizeBlock, String> {
        self.power.point()?;
        let height = request.height;
        let last = self.disk.app.lock().unwrap().0;
        assert!(last == 0 || height == last + 1, "{height} after {last}");
        let response = self.responses[&height].0.clone();
        self.executed = Some((height, response.app_hash.clone()));
        self.finalize.push(request);
        Ok(response)
    }

    fn commit(&mut self) -> Result<i64, String> {
        self.power.point()?;
        let executed = self.executed.take().unwrap();
        let retain = self.responses[&executed.0].1;
        *self.disk.app.lock().unwrap() = executed;
        Ok(retain)
    }
}

#[derive(Default)]
struct Pending {
    txs: Vec<Vec<u8>>,
    limits: Option<[i64; 2]>,
    committed: Vec<(i64, usize)>,
}

impl Transactions for Pending {
    fn next(&mut self, max_bytes: i64, max_gas: i64) -> Vec<Vec<u8>> {
        self.limits = Some([max_bytes, max_gas]);
        self.txs.clone()
    }

    fn committed(
        &mut self,
        _: &mut dyn Application,
        state: &State,
        txs: &[Tx],
        results: &[ExecTxResult],
    ) -> Result<(), String> {
        assert_eq!(txs.len(), results.len());
        self.committed.push((state.last_block_height, txs.len()));
        Ok(())
    }
}

fn open(
    chain: &RecordedChain,
    disk: &Disk,
    power: &Power,
    prune: bool,
) -> Result<Executor<App, Pending>, OpenError> {
    let first = state(&chain.state).initial_height;
    let responses = (first..).zip(&chain.blocks).map(|(height, block)| {
        let retain = if prune { block.retain } else { 0 };
        (height, (proto(&block.response), retain))
    });
    let app = App {
        disk: disk.clone(),
        power: power.clone(),
        responses: responses.collect(),
        prepared: vec![],
        prepare: None,
        process: None,
        finalize: vec![],
        executed: None,
    };
    let stores = disk.stores(power);
    Executor::open(app, Pending::default(), stores, Config::new(now))
}

fn new_disk(chain: &RecordedChain) -> Disk {
    let disk = Disk::default();
    let genesis = state(&chain.state);
    let stores = disk.stores(&Power::default());
    stores.start(&genesis, None).unwrap();
    assert!(stores.start(&genesis, None).is_err());
    *disk.app.lock().unwrap() = (0, genesis.app_hash);
    disk
}

/// The words that say what is wrong, without the values.
fn reason(error: &str) -> String {
    let words = error
        .split_whitespace()
        .take_while(|word| !word.starts_with("Expected"));
    let words = words.filter(|word| !word.contains(|c: char| c.is_ascii_digit()));
    words.take(4).collect::<Vec<_>>().join(" ")
}

fn assert_same(what: &str, ours: Result<(), String>, go: &str) {
    let ours = ours.err().unwrap_or_default();
    assert_eq!(ours.is_empty(), go.is_empty(), "{what}: {ours:?}, {go:?}");
    // The same in other words.
    let same = [
        ("invalid ProposerAddress length;", "invalid header: "),
        ("block protocol is incorrect:", "invalid header: "),
    ];
    let other_words = same
        .iter()
        .any(|(go_, prefix)| go.contains(go_) && ours.starts_with(prefix));
    if !other_words {
        assert_eq!(reason(&ours), reason(go), "{what}: {ours:?}, {go:?}");
    }
}

fn vote(base64: &str) -> Vote {
    Vote::from_proto(&proto(base64)).unwrap()
}

/// One block of a recorded chain, with all that happened before it.
fn step(executor: &mut Executor<App, Pending>, block: &RecordedBlock, at: &str) {
    for [first, second] in &block.conflicts {
        executor.report_conflict(vote(first), vote(second));
    }
    for peer in &block.peers {
        let evidence = Evidence::from_proto(&proto(&peer.evidence)).unwrap();
        let added = executor.evidence().add_evidence(evidence);
        assert_same(at, added.map_err(|e| e.to_string()), &peer.error);
    }

    let chain = executor.chain();
    let height = executor
        .state()
        .last_block_height
        .max(chain.initial_height - 1)
        + 1;
    executor.txs.txs = list(block.txs.as_ref());
    executor.app.prepared = list(block.prepared.as_ref());
    executor.app.prepare = None;
    let proposer = hex::decode(&block.proposer).unwrap();
    let created = executor.create_block(&chain, height, commit(&block.commit), &proposer);
    if block.panic.is_empty() {
        let (created, parts) = created.unwrap();
        assert_eq!(executor.txs.limits.take().unwrap(), block.reaped, "{at}");
        assert_eq!(
            executor.app.prepare.take().unwrap(),
            proto(&block.prepare),
            "{at}"
        );
        let encoded: Vec<u8> = (0..parts.total() as usize)
            .flat_map(|i| parts.get_part(i).unwrap().bytes.clone())
            .collect();
        assert!(encoded == bytes(&block.created), "{at}: another block");
        assert_eq!(created, Proposed::decode(&encoded).unwrap(), "{at}");
    } else {
        assert!(created.is_err(), "{at}: {}", block.panic);
    }

    for check in &block.checks {
        let valid = Proposed::decode(&bytes(&check.block))
            .map_err(|e| e.to_string())
            .and_then(|block| executor.validate_block(&chain, &block));
        assert_same(&format!("{at}, change {}", check.what), valid, &check.error);
    }

    let encoded = bytes(&block.block);
    let proposed = Arc::new(Proposed::decode(&encoded).unwrap());
    assert!(executor.accepts(&chain, &proposed).unwrap());
    let process = executor.app.process.take().unwrap();
    assert_eq!(process, proto(&block.process), "{at}");

    let before = state_bytes(executor.state());
    let proof = height == chain.initial_height || {
        let last = executor.stores().block(height - 1).unwrap().unwrap().0;
        last.block().header.app_hash != executor.state().app_hash
    };
    assert_eq!(executor.needs_proof_block(height), proof, "{at}");
    executor
        .save_block(&proposed, &parts(&encoded), commit(&block.seen))
        .unwrap();
    // It has the block, so this changes nothing.
    executor
        .save_block(&proposed, &parts(&encoded), Commit::default())
        .unwrap();
    assert_eq!(executor.seen_commit(height), Some(commit(&block.seen)));
    let (stored, id) = executor.stores().block(height).unwrap().unwrap();
    assert_eq!((&stored, id), (&*proposed, proposed.id(&parts(&encoded))));

    let applied = executor.apply_block(&chain, &proposed, &parts(&encoded));
    let finalize = executor.app.finalize.pop().unwrap();
    assert_eq!(finalize, proto(&block.finalize), "{at}");
    if block.error.is_empty() {
        let after = applied.unwrap();
        assert_eq!(after.last_block_height, height);
        assert!(
            state_bytes(executor.state()) == bytes(&block.state),
            "{at}: {:#?} is not {:#?}",
            executor.state(),
            state(&block.state)
        );
        assert_eq!(executor.evidence().size(), block.pending, "{at}");
        let committed = (height, proposed.block().data.txs.len());
        assert_eq!(executor.txs.committed.pop(), Some(committed));
        assert!(
            executor
                .apply_block(&chain, &proposed, &parts(&encoded))
                .is_err()
        );
    } else {
        assert!(applied.is_err(), "{at}: {}", block.error);
        // Before the application saves what the node cannot follow.
        let (saved, _) = executor.app.last_block().unwrap();
        assert!(saved < height, "{at}: {}", block.error);
        assert_eq!(state_bytes(executor.state()), before);
    }
}

#[test]
fn does_what_comet_does() {
    for (i, chain) in recordings().iter().enumerate() {
        let disk = new_disk(chain);
        let genesis = GenesisDoc::from_json(chain.genesis.to_string().as_bytes(), now()).unwrap();
        let first = at_genesis(&genesis).unwrap();
        let first: pbs::State = ctypes::gogo_decode(&state_bytes(&first)).unwrap();
        assert_eq!(first, proto(&chain.state), "chain {i}");

        let mut executor = open(chain, &disk, &Power::default(), true).unwrap();
        let mut before = disk.databases();
        for (n, block) in chain.blocks.iter().enumerate() {
            let at = format!("chain {i}, block {n}");
            step(&mut executor, block, &at);
            let after = disk.databases();
            for ((name, before), (_, after)) in before.iter().zip(&after) {
                let keys = before.keys().chain(after.keys());
                let changed: BTreeMap<_, _> = keys
                    .filter(|key| before.get(*key) != after.get(*key))
                    .map(|key| {
                        let hash = after.get(key).map(|value| hash::sha256(value));
                        let hash = hash.map(|hash| hex::encode(&hash[..6]));
                        (key.clone(), hash.unwrap_or_default())
                    })
                    .collect();
                assert_eq!(changed, block.changes[*name], "{at}: {name}");
            }
            before = after;
        }
    }
}

/// Has the blocks saved and executed that come after the last one.
fn run(
    chain: &RecordedChain,
    blocks: &[RecordedBlock],
    disk: &Disk,
    power: &Power,
) -> Result<(), String> {
    let mut executor = open(chain, disk, power, false).map_err(|e| e.to_string())?;
    for block in blocks.iter().filter(|block| block.error.is_empty()) {
        let encoded = bytes(&block.block);
        let proposed = Arc::new(Proposed::decode(&encoded).unwrap());
        let chain = executor.chain();
        if proposed.block().header.height <= chain.last_block_height {
            continue;
        }
        // Not the evidence: it may have expired, which CometBFT only accepts if it
        // knew the evidence before.
        crate::validate(executor.state(), &proposed, now(), 60_000_000_000).unwrap();
        executor
            .save_block(&proposed, &parts(&encoded), commit(&block.seen))
            .map_err(|e| e.0)?;
        executor
            .apply_block(&chain, &proposed, &parts(&encoded))
            .map_err(|e| e.0)?;
    }
    Ok(())
}

#[test]
fn continues_after_a_crash_anywhere() {
    let on = Power::default();
    let mut crashes = 0;
    for chain in &recordings() {
        let mut before = new_disk(chain);
        for (n, block) in chain.blocks.iter().enumerate() {
            let blocks = std::slice::from_ref(block);
            let whole = before.copy();
            run(chain, blocks, &whole, &on).unwrap();
            for at in 0.. {
                let disk = before.copy();
                let power = Power::default();
                *power.0.lock().unwrap() = Some(at);
                if run(chain, blocks, &disk, &power).is_ok() {
                    break;
                }
                crashes += 1;
                // Now and then it crashes again while it catches up.
                *power.0.lock().unwrap() = Some((at + n) % 5);
                let _ = run(chain, blocks, &disk, &power);
                run(chain, blocks, &disk, &on).unwrap();
                assert_eq!(*disk.app.lock().unwrap(), *whole.app.lock().unwrap());
                let after = disk.databases();
                for ((name, after), (_, whole)) in after.iter().zip(&whole.databases()) {
                    assert!(after == whole, "{name} differs after a crash at {at}");
                }
            }
            before = whole;
        }
    }
    assert!(crashes > 400, "{crashes}");
}

/// The genesis file can describe a state that the application already has.
#[test]
fn starts_with_the_state_of_the_application() {
    let mut crashes = 0;
    for chain in &recordings() {
        let genesis = state(&chain.state);
        let before = genesis.initial_height - 1;
        if before == 0 {
            continue;
        }
        let on = Power::default();
        let blocks = &chain.blocks[..1];
        let disk = new_disk(chain);
        *disk.app.lock().unwrap() = (before, genesis.app_hash.clone());
        let whole = disk.copy();
        run(chain, blocks, &whole, &on).unwrap();
        for at in 0.. {
            let disk = disk.copy();
            let power = Power::default();
            *power.0.lock().unwrap() = Some(at);
            if run(chain, blocks, &disk, &power).is_ok() {
                break;
            }
            crashes += 1;
            run(chain, blocks, &disk, &on).unwrap();
            assert_eq!(*disk.app.lock().unwrap(), *whole.app.lock().unwrap());
            assert!(disk.databases() == whole.databases(), "crash at {at}");
        }

        for height in [before - 1, before + 1] {
            *disk.app.lock().unwrap() = (height, genesis.app_hash.clone());
            let other = open(chain, &disk, &on, false);
            // At 0, the application has no state yet.
            assert!(height == 0 || matches!(other, Err(OpenError::Height { .. })));
        }
        *disk.app.lock().unwrap() = (before, vec![7; 32]);
        let other = open(chain, &disk, &on, false);
        assert!(matches!(other, Err(OpenError::AppHash { .. })));
    }
    assert!(crashes > 5, "{crashes}");
}

/// An application may have lost its last blocks, for example if its state is from a
/// copy.
#[test]
fn executes_what_the_application_lacks() {
    for chain in &recordings() {
        let disk = new_disk(chain);
        let genesis = disk.app.lock().unwrap().clone();
        run(chain, &chain.blocks, &disk, &Power::default()).unwrap();
        let newest = disk.app.lock().unwrap().clone();
        if newest.0 == genesis.0 {
            continue;
        }
        let databases = disk.databases();
        *disk.app.lock().unwrap() = genesis;
        run(chain, &chain.blocks, &disk, &Power::default()).unwrap();
        assert_eq!(*disk.app.lock().unwrap(), newest);
        assert_eq!(disk.databases(), databases);

        // It cannot be ahead, or have another state.
        *disk.app.lock().unwrap() = (newest.0 + 1, newest.1.clone());
        let ahead = open(chain, &disk, &Power::default(), false);
        assert!(matches!(ahead, Err(OpenError::Height { .. })));
        *disk.app.lock().unwrap() = (newest.0, vec![7; 32]);
        let other = open(chain, &disk, &Power::default(), false);
        assert!(matches!(other, Err(OpenError::AppHash { .. })));
    }
}

/// Celestia has transactions that contain others, and only hashes the inner ones.
#[test]
fn hashes_whole_transactions() {
    let wrapper = b"\x0a\x01x\x1a\x04INDX".to_vec();
    assert_ne!(Tx(wrapper.clone()).hash(), hash::sha256(&wrapper));
    let leaf = hash::sha256(&wrapper);
    let root = ctypes::merkle_proof::hash_from_byte_slices(&[leaf]);
    assert_eq!(gaia_consensus::data_hash(&[Tx(wrapper)]), root);
    let blocks = recordings();
    let blocks = blocks.iter().flat_map(|chain| &chain.blocks);
    let mut wrappers = blocks
        .flat_map(|block| proto::<pb::Block>(&block.block).data.unwrap().txs)
        .filter(|tx| tx.ends_with(b"INDX") || tx.ends_with(b"BLOB"));
    assert!(wrappers.next().is_some());
}
