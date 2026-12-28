//! Four validators that crash again and again, in the middle of what they do, and
//! must neither sign conflicting votes nor disagree on a block.
#![allow(clippy::unwrap_used, clippy::panic, reason = "tests fail by panicking")]

use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use consensus::wal::{MemWal, MemWalDisk, TimedWalMessage, WalError, WalMessage, encode};
use consensus::{ConsensusMessage, Wal};
use crypto::ed25519;
use ctypes::proto::types as pb;
use ctypes::{
    BLOCK_PART_SIZE_BYTES, BlockId, Commit, ConsensusParams, PartSet, PubKey, Time, Validator,
    ValidatorSet, Vote,
};
use privval::{FilePv, FilePvKey, PrivValidator};
use prost::Message;

use crate::{Blocks, Chain, Config, Halt, Input, Parts, Proposed, Runner};

const NODES: usize = 4;
const HEIGHTS: i64 = 6;
const CRASHES: usize = 30;

/// Marks a panic as a crash of the node.
struct Crash;

/// Repeatable random numbers (SplitMix64).
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        usize::try_from((z ^ (z >> 31)) % n as u64).unwrap()
    }
}

/// What the nodes and the test share.
struct World {
    random: Random,
    /// Milliseconds.
    now: i64,
    /// What nodes synced to their logs, which is when peers may get it.
    sent: Vec<Input>,
    /// What was signed, by validator, height, round and type (0 is a proposal).
    signed: HashMap<(usize, i64, i32, i32), BlockId>,
    /// Whether signers refuse conflicts. If not, only the log prevents them.
    signers_refuse: bool,
    /// Whether the same block is made again after a crash.
    same_blocks: bool,
    crashes: usize,
}

type Shared = Arc<Mutex<World>>;

fn time(shared: &Shared) -> Time {
    let now = shared.lock().unwrap().now;
    let nanos = i32::try_from(now % 1000 * 1_000_000).unwrap();
    Time::from_unix(1_700_000_000 + now / 1000, nanos)
}

/// What a node has on disk.
struct Disk {
    log: MemWalDisk,
    dir: tempfile::TempDir,
    /// The blocks with their parts, and the commits that the node saw.
    blocks: Vec<(Arc<Proposed>, PartSet, Commit)>,
    chain: Chain,
    /// Moments until the next crash.
    crash_in: usize,
    /// Written to the log, but not synced.
    unsynced: Vec<u8>,
}

impl Disk {
    fn file(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
}

/// A node as its log, signer and blocks see it.
#[derive(Clone)]
struct Node {
    index: usize,
    disk: Arc<Mutex<Disk>>,
    shared: Shared,
}

impl Node {
    /// The node may crash here.
    fn point(&self) {
        let mut disk = self.disk.lock().unwrap();
        disk.crash_in -= 1;
        if disk.crash_in > 0 {
            return;
        }
        let mut world = self.shared.lock().unwrap();
        // Then the network must get on.
        if world.crashes == CRASHES {
            disk.crash_in = usize::MAX;
            return;
        }
        world.crashes += 1;
        disk.crash_in = 5 + world.random.below(100);
        // Some of what was not synced may be on disk, up to the middle of an entry.
        let some = world.random.below(disk.unsynced.len() * 2 + 1);
        let some = if some > disk.unsynced.len() { 0 } else { some };
        let unsynced = std::mem::take(&mut disk.unsynced);
        let mut log = disk.log.lock().unwrap();
        log.extend_from_slice(&unsynced[..some]);
        drop(log);
        drop((disk, world));
        resume_unwind(Box::new(Crash));
    }

    fn note_signed(&self, height: i64, round: i32, kind: i32, block: BlockId) {
        let key = (self.index, height, round, kind);
        let mut world = self.shared.lock().unwrap();
        let first = world.signed.entry(key).or_insert_with(|| block.clone());
        assert_eq!(*first, block, "conflicting signatures of {key:?}");
    }
}

struct CrashingLog(MemWal, Node);

impl Wal for CrashingLog {
    fn write(&mut self, entry: &TimedWalMessage) -> Result<(), WalError> {
        self.0.write(entry)?;
        let bytes = encode(entry)?;
        self.1.disk.lock().unwrap().unsynced.extend(bytes);
        self.1.point();
        Ok(())
    }

    fn write_sync(&mut self, entry: &TimedWalMessage) -> Result<(), WalError> {
        self.write(entry)?;
        self.0.flush_and_sync()?;
        self.1.disk.lock().unwrap().unsynced.clear();
        if let WalMessage::MsgInfo { msg, peer_id } = &entry.msg {
            assert!(peer_id.is_empty());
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
            let mut world = self.1.shared.lock().unwrap();
            if !world.sent.contains(&message) {
                world.sent.push(message);
            }
        }
        self.1.point();
        Ok(())
    }

    fn flush_and_sync(&mut self) -> Result<(), WalError> {
        self.0.flush_and_sync()?;
        self.1.disk.lock().unwrap().unsynced.clear();
        self.1.point();
        Ok(())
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

struct CrashingSigner(FilePv, Node);

impl CrashingSigner {
    /// Forgets what was signed if only the log is tested.
    fn prepare(&mut self) {
        if !self.1.shared.lock().unwrap().signers_refuse {
            self.0.reset().unwrap();
        }
    }
}

impl PrivValidator for CrashingSigner {
    fn pub_key(&self) -> privval::Result<PubKey> {
        self.0.pub_key()
    }

    fn sign_vote(&mut self, chain_id: &str, vote: &mut pb::Vote) -> privval::Result<()> {
        self.prepare();
        self.0.sign_vote(chain_id, vote)?;
        let block = BlockId::from_proto(&vote.block_id.clone().unwrap()).unwrap();
        let node = &self.1;
        node.note_signed(vote.height, vote.round, vote.r#type, block);
        node.point();
        Ok(())
    }

    fn sign_proposal(
        &mut self,
        chain_id: &str,
        proposal: &mut pb::Proposal,
    ) -> privval::Result<()> {
        self.prepare();
        self.0.sign_proposal(chain_id, proposal)?;
        let block = BlockId::from_proto(&proposal.block_id.clone().unwrap()).unwrap();
        let node = &self.1;
        node.note_signed(proposal.height, proposal.round, 0, block);
        node.point();
        Ok(())
    }
}

fn after(chain: &Chain, height: i64) -> Chain {
    assert_eq!(height, chain.last_block_height + 1);
    let validators = &chain.validators;
    Chain {
        last_block_height: height,
        validators: validators.copy_increment_proposer_priority(1).unwrap(),
        last_validators: validators.clone(),
        ..chain.clone()
    }
}

impl Blocks for Node {
    fn create_block(
        &mut self,
        chain: &Chain,
        height: i64,
        last_commit: Commit,
        proposer: &[u8],
    ) -> Result<(Proposed, PartSet), Halt> {
        let same = self.shared.lock().unwrap().same_blocks;
        let mut block = ctypes::Block::make(
            height,
            ctypes::Data::default(),
            Some(last_commit),
            Vec::new(),
        );
        block.header.chain_id.clone_from(&chain.chain_id);
        block.header.time = if same {
            Time::from_unix(1_600_000_000 + height, 0)
        } else {
            time(&self.shared)
        };
        block.header.validators_hash = chain.validators.hash();
        block.header.next_validators_hash = chain.validators.hash();
        block.header.consensus_hash = vec![1; 32];
        block.header.proposer_address = proposer.to_vec();
        let mut encoded = block.to_proto().unwrap();
        encoded.data.as_mut().unwrap().hash = Default::default();
        let bytes = encoded.encode_to_vec();
        let parts = PartSet::from_data(&bytes, BLOCK_PART_SIZE_BYTES).unwrap();
        Ok((Proposed::decode(&bytes).unwrap(), parts))
    }

    fn validate_block(&mut self, chain: &Chain, block: &Proposed) -> Result<(), String> {
        assert_eq!(block.block().header.height, chain.last_block_height + 1);
        Ok(())
    }

    fn accepts(&mut self, _: &Chain, _: &Proposed) -> Result<bool, Halt> {
        Ok(true)
    }

    fn needs_proof_block(&mut self, _: i64) -> bool {
        false
    }

    fn save_block(
        &mut self,
        block: &Proposed,
        parts: &PartSet,
        seen_commit: Commit,
    ) -> Result<(), Halt> {
        let mut disk = self.disk.lock().unwrap();
        let known = i64::try_from(disk.blocks.len()).unwrap();
        if block.block().header.height > known {
            assert_eq!(block.block().header.height, known + 1);
            let saved = (Arc::new(block.clone()), parts.clone(), seen_commit);
            disk.blocks.push(saved);
        }
        drop(disk);
        self.point();
        Ok(())
    }

    fn seen_commit(&mut self, height: i64) -> Option<Commit> {
        let index = usize::try_from(height - 1).unwrap();
        let disk = self.disk.lock().unwrap();
        disk.blocks.get(index).map(|(.., commit)| commit.clone())
    }

    fn apply_block(
        &mut self,
        chain: &Chain,
        block: &Arc<Proposed>,
        _: &PartSet,
    ) -> Result<Chain, Halt> {
        self.point();
        let chain = after(chain, block.block().header.height);
        self.disk.lock().unwrap().chain = chain.clone();
        self.point();
        Ok(chain)
    }

    fn report_conflict(&mut self, first: Vote, second: Vote) {
        panic!("{first} conflicts with {second}");
    }
}

impl Node {
    fn start(&self) -> Runner<Self> {
        let mut disk = self.disk.lock().unwrap();
        disk.unsynced.clear();
        // What the handshake with the application does.
        if disk.blocks.len() > usize::try_from(disk.chain.last_block_height).unwrap() {
            disk.chain = after(&disk.chain, i64::try_from(disk.blocks.len()).unwrap());
        }
        let log = MemWal::open(disk.log.clone(), time(&self.shared)).unwrap();
        let signer = FilePv::load(disk.file("key.json"), disk.file("state.json")).unwrap();
        let chain = disk.chain.clone();
        drop(disk);
        let shared = self.shared.clone();
        let parts = Parts {
            log: Box::new(CrashingLog(log, self.clone())),
            signer: Some(Box::new(CrashingSigner(signer, self.clone()))),
            clock: Box::new(move || time(&shared)),
            events: Box::new(|_, _| {}),
            blocks: self.clone(),
        };
        Runner::start(Config::default(), chain, parts).unwrap()
    }
}

/// Runs something, and returns `None` if the node crashes.
fn unless_crash<T>(f: impl FnOnce() -> T) -> Option<T> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(value) => Some(value),
        Err(e) if e.is::<Crash>() => None,
        Err(e) => resume_unwind(e),
    }
}

/// Returns how often nodes crashed.
fn network(seed: u64, signers_refuse: bool) -> usize {
    let shared = Arc::new(Mutex::new(World {
        random: Random(seed),
        now: 0,
        sent: vec![],
        signed: HashMap::new(),
        signers_refuse,
        same_blocks: !signers_refuse || seed.is_multiple_of(2),
        crashes: 0,
    }));
    let keys: Vec<_> = (1..=NODES)
        .map(|i| ed25519::private_key_from_seed(&[u8::try_from(i).unwrap(); 32]))
        .map(|key| FilePvKey::from_priv_key(key).unwrap())
        .collect();
    let list: Vec<_> = keys
        .iter()
        .map(|k| Validator::new(k.pub_key(), 10))
        .collect();
    let mut params = ConsensusParams::default();
    params.block.max_bytes = 1 << 20;
    let chain = Chain {
        chain_id: "gaia-test".into(),
        initial_height: 1,
        last_block_height: 0,
        validators: ValidatorSet::new(&list).unwrap(),
        last_validators: ValidatorSet::default(),
        params,
    };
    let nodes: Vec<Node> = (0..NODES)
        .map(|index| {
            let disk = Disk {
                log: MemWalDisk::default(),
                dir: tempfile::tempdir().unwrap(),
                blocks: vec![],
                chain: chain.clone(),
                crash_in: 5 + shared.lock().unwrap().random.below(100),
                unsynced: vec![],
            };
            let key = keys[index].clone();
            let files = (Some(disk.file("key.json")), Some(disk.file("state.json")));
            FilePv::new(key, files.0, files.1).save().unwrap();
            Node {
                index,
                disk: Arc::new(Mutex::new(disk)),
                shared: shared.clone(),
            }
        })
        .collect();
    // Which messages each node got since it started.
    let mut got: Vec<HashSet<usize>> = vec![HashSet::new(); NODES];
    let mut runners: Vec<Option<Runner<Node>>> = nodes.iter().map(|_| None).collect();
    for _ in 0..20_000 {
        let done = |node: &Node| node.disk.lock().unwrap().chain.last_block_height >= HEIGHTS;
        if nodes.iter().all(done) {
            break;
        }
        let mut world = shared.lock().unwrap();
        world.now += i64::try_from(world.random.below(20)).unwrap();
        let index = world.random.below(NODES);
        let choice = world.random.below(3);
        let some = world.random.below(1 << 30);
        drop(world);
        let Some(runner) = &mut runners[index] else {
            got[index].clear();
            runners[index] = unless_crash(|| nodes[index].start());
            continue;
        };
        let state = runner.machine().round_state();
        let height = state.height;
        let parts = state.proposal_block_parts.as_ref();
        let wants_parts = parts.is_some_and(|parts| !parts.is_complete());
        let message = {
            let world = shared.lock().unwrap();
            let of_height = |m: &&Input| match m {
                Input::Proposal(p) => p.height == height,
                Input::Part { height: h, .. } => *h == height,
                Input::Vote(v) => v.height == height || v.height + 1 == height,
            };
            let useful = world.sent.iter().enumerate();
            let useful = useful.filter(|(_, m)| of_height(m));
            // Mostly what helps, as peers do, but also what it got or refused before.
            let repeat = some.is_multiple_of(8);
            let helps = |(i, m): &(usize, &Input)| match m {
                Input::Part { .. } => wants_parts,
                _ => !got[index].contains(i),
            };
            let useful: Vec<_> = useful.filter(|m| repeat || helps(m)).collect();
            (choice > 0 && !useful.is_empty()).then(|| {
                let (i, message) = useful[some / 8 % useful.len()];
                got[index].insert(i);
                message.clone()
            })
        };
        let alive = unless_crash(|| match message {
            Some(message) => drop(runner.receive(message, "peer").unwrap()),
            None => while runner.advance().unwrap() {},
        });
        if alive.is_none() {
            runners[index] = None;
        }
    }
    let first = nodes[0].disk.lock().unwrap();
    let count = usize::try_from(HEIGHTS).unwrap();
    assert!(first.blocks.len() >= count, "seed {seed}: no progress");
    for node in &nodes[1..] {
        let disk = node.disk.lock().unwrap();
        assert!(disk.blocks.len() >= count, "seed {seed}: no progress");
        for (a, b) in first.blocks.iter().zip(&disk.blocks) {
            assert_eq!(a.0.hash(), b.0.hash(), "seed {seed}: two blocks");
        }
    }
    drop(first);
    shared.lock().unwrap().crashes
}

fn networks(signers_refuse: bool) {
    let count: u64 = std::env::var("NETWORKS").map_or(8, |n| n.parse().unwrap());
    let crashes: usize = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..4)
            .map(|i| {
                scope.spawn(move || {
                    let seeds = (0..count).filter(|seed| seed % 4 == i);
                    seeds
                        .map(|seed| network(seed, signers_refuse))
                        .sum::<usize>()
                })
            })
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).sum()
    });
    println!("{crashes} crashes");
    assert!(crashes > usize::try_from(count).unwrap());
}

#[test]
fn validators_that_crash_agree() {
    networks(true);
}

/// The log alone is enough to sign the same again, as it has all that led to it.
#[test]
fn the_log_has_the_reason_for_each_signature() {
    networks(false);
}
