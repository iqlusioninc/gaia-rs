//! Repeats what the consensus state of CometBFT v0.38.27 did with random messages
//! and timeouts, and compares every state and all that it did on the way.
//! `testdata/record_test.go` recorded it.
#![allow(clippy::unwrap_used, clippy::panic, reason = "tests fail by panicking")]

use std::collections::{HashSet, VecDeque};
use std::io::Read;
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use consensus::ticker::TimeoutTicker;
use consensus::wal::{GroupOptions, TimedWalMessage, WalError, WalMessage, decode_all, encode};
use consensus::{ConsensusMessage, FileWal, RoundStep, TimeoutInfo, VoteSet, Wal};
use crypto::ed25519;
use ctypes::proto::types as pb;
use ctypes::{
    BLOCK_PART_SIZE_BYTES, BlockId, Commit, ConsensusParams, PartSet, Proposal, PubKey, Time,
    ValidatorSet, Vote,
};
use privval::FilePv;
use prost::Message;
use serde::Deserialize;

use crate::runner::RESTART;
use crate::{
    Blocks, Chain, Event, Halt, Handled, Host, Input, Machine, Parts, Proposed, Refusal,
    RoundState, Runner, StartError, Timeouts,
};

#[derive(Deserialize)]
struct Run {
    name: String,
    config: Config,
    key: String,
    initial: i64,
    chain: ChainData,
    now: (i64, i32),
    messages: Vec<String>,
    invalid: HashSet<String>,
    steps: Vec<Step>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Config {
    skip_commit: bool,
    create_empty_blocks: bool,
    interval: i64,
    double_sign_check_height: i64,
}

impl Config {
    fn timeouts(&self) -> Timeouts {
        Timeouts {
            skip_commit: self.skip_commit,
            create_empty_blocks: self.create_empty_blocks,
            create_empty_blocks_interval: self.interval,
            ..Timeouts::default()
        }
    }
}

#[derive(Deserialize, Default)]
struct ChainData {
    height: i64,
    validators: String,
    last_validators: String,
    params: String,
}

#[derive(Deserialize)]
#[serde(default)]
#[derive(Default)]
struct Step {
    now: (i64, i32),
    refuse: bool,
    message: Option<usize>,
    peer: String,
    timeout: Option<TimeoutData>,
    majority: Option<Majority>,
    txs: bool,
    proof: bool,
    added: bool,
    error: String,
    panic: String,
    trace: Vec<String>,
    events: Vec<String>,
    sent: Vec<usize>,
    created: String,
    chain: Option<ChainData>,
    state: String,
}

#[derive(Deserialize)]
struct TimeoutData {
    duration: i64,
    height: i64,
    round: i32,
    step: u32,
}

#[derive(Deserialize)]
struct Majority {
    round: i32,
    r#type: i32,
    block: String,
}

fn bytes(base64: &str) -> Vec<u8> {
    BASE64_STANDARD.decode(base64).unwrap()
}

impl ChainData {
    fn chain(&self, initial_height: i64) -> Chain {
        let validators = |data: &str| match data {
            "" => ValidatorSet::default(),
            data => {
                let set = pb::ValidatorSet::decode(bytes(data).as_slice()).unwrap();
                ValidatorSet::from_proto(&set).unwrap()
            }
        };
        let params = pb::ConsensusParams::decode(bytes(&self.params).as_slice()).unwrap();
        Chain {
            chain_id: "gaia-test".into(),
            initial_height,
            last_block_height: self.height,
            validators: validators(&self.validators),
            last_validators: validators(&self.last_validators),
            params: ConsensusParams::from_proto(&params).unwrap(),
        }
    }
}

fn message(run: &Run, index: usize) -> Input {
    match ConsensusMessage::decode(&bytes(&run.messages[index])).unwrap() {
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
    }
}

/// Gives the answers of the recorded run, and records in the same form.
struct Recorded<'a> {
    run: &'a Run,
    step: &'a Step,
    key: ed25519::PrivateKeyBytes,
    trace: Notes,
    events: Vec<String>,
    sent: Vec<Input>,
    saved: Option<i64>,
    /// The commits that it saw.
    commits: Vec<Commit>,
    /// The blocks that a restarted node made.
    created: Option<VecDeque<String>>,
}

/// What happened, in order.
#[derive(Clone, Default)]
struct Notes(Arc<Mutex<Vec<String>>>);

impl Notes {
    fn push(&self, note: String) {
        self.0.lock().unwrap().push(note);
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

impl<'a> Recorded<'a> {
    fn new(run: &'a Run, step: &'a Step) -> Self {
        let seed = hex::decode(&run.key).unwrap().try_into().unwrap();
        Self {
            run,
            step,
            key: ed25519::private_key_from_seed(&seed),
            trace: Notes::default(),
            events: vec![],
            sent: vec![],
            saved: None,
            commits: vec![],
            created: None,
        }
    }

    fn note(&self, note: impl Into<String>) {
        self.trace.push(note.into());
    }

    fn sign(&self, bytes: &[u8]) -> Result<Vec<u8>, String> {
        if self.step.refuse {
            return Err("refused".into());
        }
        Ok(ed25519::sign(&self.key, bytes).unwrap().to_vec())
    }
}

impl Host for Recorded<'_> {
    fn now(&mut self) -> Time {
        Time::from_unix(self.step.now.0, self.step.now.1)
    }

    fn event(&mut self, _: &RoundState, event: Event) {
        self.events.push(match event {
            Event::NewRoundStep => {
                self.note("step");
                "NewRoundStep".into()
            }
            Event::Vote(vote) => format!("Vote {}", hex::encode_upper(vote.signature)),
            event => format!("{event:?}"),
        });
    }

    fn schedule(&mut self, timeout: TimeoutInfo) {
        let TimeoutInfo {
            duration,
            height,
            round,
            step,
        } = timeout;
        let step = step.as_u32();
        self.note(format!("schedule {duration} {height} {round} {step}"));
    }

    fn send(&mut self, message: Input) {
        self.sent.push(message);
    }

    fn sync_log(&mut self) -> Result<(), String> {
        self.note("sync");
        Ok(())
    }

    fn log_end_of_height(&mut self, height: i64) -> Result<(), String> {
        self.note(format!("end {height}"));
        Ok(())
    }

    fn key(&mut self) -> Result<Option<PubKey>, String> {
        Ok(Some(PubKey::Ed25519(
            ed25519::public_key_from_private_key(&self.key).unwrap(),
        )))
    }

    fn sign_vote(&mut self, chain_id: &str, vote: &mut Vote) -> Result<(), String> {
        let bytes = ctypes::canonical::vote_sign_bytes(chain_id, &vote.to_proto()).unwrap();
        vote.signature = self.sign(&bytes)?;
        Ok(())
    }

    fn sign_proposal(&mut self, chain_id: &str, proposal: &mut Proposal) -> Result<(), String> {
        proposal.signature = self.sign(&proposal.sign_bytes(chain_id).unwrap())?;
        Ok(())
    }
}

impl Blocks for Recorded<'_> {
    fn create_block(
        &mut self,
        chain: &Chain,
        height: i64,
        last_commit: Commit,
        proposer: &[u8],
    ) -> Result<(Proposed, PartSet), Halt> {
        self.note("create");
        let created = match &mut self.created {
            Some(created) => created.pop_front().unwrap(),
            None => self.step.created.clone(),
        };
        if created.is_empty() {
            // Nobody saw it, as it was not signed: the signer refused all, or, after a
            // restart, another proposal than it signed before.
            let restarted = self.created.is_some();
            assert!(self.step.refuse || restarted, "CometBFT made no block");
            let mut block = ctypes::Block::make(
                height,
                ctypes::Data::default(),
                Some(last_commit),
                Vec::new(),
            );
            block.header.validators_hash = chain.validators.hash();
            let parts = PartSet::from_data(b"unknown", BLOCK_PART_SIZE_BYTES).unwrap();
            return Ok((Proposed::new(block).unwrap(), parts));
        }
        let bytes = bytes(&created);
        let block = Proposed::decode(&bytes).unwrap();
        assert_eq!(block.block().header.height, height);
        assert_eq!(block.block().header.proposer_address, proposer);
        assert_eq!(block.block().last_commit, Some(last_commit));
        let parts = PartSet::from_data(&bytes, BLOCK_PART_SIZE_BYTES).unwrap();
        Ok((block, parts))
    }

    fn validate_block(&mut self, _: &Chain, block: &Proposed) -> Result<(), String> {
        if self.run.invalid.contains(&hex::encode_upper(block.hash())) {
            return Err("invalid".into());
        }
        Ok(())
    }

    fn accepts(&mut self, _: &Chain, block: &Proposed) -> Result<bool, Halt> {
        self.note("process");
        let txs = &block.block().data.txs;
        Ok(!txs.iter().any(|tx| tx.0.starts_with(b"bad")))
    }

    fn needs_proof_block(&mut self, height: i64) -> bool {
        // It was recorded before the step. Later in it, the block after a commit
        // follows one that changes the hash every three heights.
        match self.saved {
            Some(saved) if saved + 1 == height => saved % 3 == 0 || saved == self.run.initial,
            _ => self.step.proof,
        }
    }

    fn save_block(&mut self, block: &Proposed, _: &PartSet, seen: Commit) -> Result<(), Halt> {
        self.saved = Some(block.block().header.height);
        let commit = hash::sha256(&seen.to_proto().encode_to_vec());
        self.note(format!(
            "save {} {}",
            hex::encode_upper(block.hash()),
            hex::encode_upper(commit)
        ));
        self.commits.push(seen);
        Ok(())
    }

    fn apply_block(&mut self, _: &Chain, _: &Arc<Proposed>, _: &PartSet) -> Result<Chain, Halt> {
        self.note("apply");
        Ok(self.step.chain.as_ref().unwrap().chain(self.run.initial))
    }

    fn report_conflict(&mut self, a: Vote, b: Vote) {
        self.note(format!(
            "conflict {} {}",
            hex::encode_upper(a.signature),
            hex::encode_upper(b.signature)
        ));
    }

    fn seen_commit(&mut self, height: i64) -> Option<Commit> {
        self.commits.iter().find(|c| c.height == height).cloned()
    }
}

fn short(hash: &[u8]) -> String {
    hex::encode_upper(&hash[..hash.len().min(6)])
}

fn votes(set: &VoteSet) -> String {
    let bits = set.bit_array();
    let mut text: String = (0..set.size())
        .map(|i| if bits.get(i) { 'x' } else { '_' })
        .collect();
    if let Some(BlockId {
        hash,
        part_set_header: header,
    }) = set.two_thirds_majority()
    {
        text += &format!(":{}/{}.{}", short(&hash), header.total, short(&header.hash));
    }
    text
}

fn describe(rs: &RoundState) -> String {
    let none = || "-".to_owned();
    let hash = |b: &Option<Arc<Proposed>>| b.as_ref().map_or_else(none, |b| short(b.hash()));
    let header = |p: &Option<Arc<PartSet>>| {
        p.as_ref()
            .map_or_else(none, |p| format!("{}.{}", p.total(), short(p.hash())))
    };
    let mut parts = header(&rs.proposal_block_parts);
    if let Some(p) = &rs.proposal_block_parts {
        parts.push(':');
        parts.extend(p.bit_array().iter().map(|has| if *has { 'x' } else { '_' }));
    }
    let proposal = rs.proposal.as_ref();
    let proposal = proposal.map_or_else(none, |p| short(&p.signature));
    let all: String = (0..20)
        .filter_map(|r| Some((r, rs.votes.prevotes(r)?, rs.votes.precommits(r)?)))
        .map(|(r, prevotes, precommits)| format!(" {r}({} {})", votes(prevotes), votes(precommits)))
        .collect();
    let (start, commit) = (rs.start_time, rs.commit_time);
    format!(
        "{}/{}/{} start {}.{} commit {}.{} proposal {proposal} {} {parts} locked {} {} {} valid {} {} {} votes{all} commit {} {} {} proposer {}",
        rs.height,
        rs.round,
        rs.step.as_u32(),
        start.seconds,
        start.nanos,
        commit.seconds,
        commit.nanos,
        hash(&rs.proposal_block),
        rs.locked_round,
        hash(&rs.locked_block),
        header(&rs.locked_block_parts),
        rs.valid_round,
        hash(&rs.valid_block),
        header(&rs.valid_block_parts),
        rs.commit_round,
        rs.last_commit.as_ref().map_or_else(none, votes),
        rs.triggered_timeout_precommit,
        short(&rs.validators.peek_proposer().unwrap().address),
    )
}

/// The texts of errors about parts are not Go's, which are only logged.
fn same_refusal(refusal: Option<&Refusal>, error: &str) -> bool {
    match refusal {
        None => error.is_empty(),
        Some(Refusal::Part(_)) => error.starts_with("error part set "),
        Some(Refusal::Block(_)) => error.starts_with("wrong ") || error.starts_with("proto: "),
        Some(refusal) => refusal.to_string() == error,
    }
}

fn repeat(run: &Run) {
    let first = Step {
        now: run.now,
        ..Step::default()
    };
    let mut host = Recorded::new(run, &first);
    let timeouts = run.config.timeouts();
    let chain = run.chain.chain(run.initial);
    let mut machine = Machine::new(timeouts, chain, None, &mut host).unwrap();
    for (i, step) in run.steps.iter().enumerate() {
        let what = format!("{}, step {i}", run.name);
        host.step = step;
        (host.events, host.sent) = (vec![], vec![]);
        host.trace.take();
        let nothing = Handled {
            added: false,
            refusal: None,
        };
        let done = if let Some(index) = step.message {
            machine.handle(message(run, index), &step.peer, &mut host)
        } else if let Some(t) = &step.timeout {
            let timeout = TimeoutInfo {
                duration: t.duration,
                height: t.height,
                round: t.round,
                step: RoundStep::from_u32(t.step).unwrap(),
            };
            machine
                .handle_timeout(&timeout, &mut host)
                .map(|()| nothing)
        } else if let Some(m) = &step.majority {
            let block = pb::BlockId::decode(bytes(&m.block).as_slice()).unwrap();
            let block = BlockId::from_proto(&block).unwrap();
            let claim = machine.set_peer_majority(m.round, m.r#type, &step.peer, block);
            assert_eq!(claim.is_err(), step.error == "claim", "{what}");
            Ok(nothing)
        } else {
            assert!(step.txs);
            machine.handle_txs_available(&mut host).map(|()| nothing)
        };
        let handled = match done {
            Ok(handled) => handled,
            Err(Halt(why)) => {
                // The reason that a block is invalid is the host's.
                let known = why.strip_suffix("invalid").unwrap_or(&why);
                assert!(
                    !step.panic.is_empty() && step.panic.starts_with(known),
                    "{what}: {why}, but in Go: {}",
                    step.panic
                );
                assert_eq!(i + 1, run.steps.len());
                return;
            }
        };
        assert_eq!(step.panic, "", "{what}");
        assert_eq!(describe(machine.round_state()), step.state, "{what}");
        assert_eq!(host.trace.take(), step.trace, "{what}");
        assert_eq!(host.events, step.events, "{what}");
        let sent: Vec<_> = step.sent.iter().map(|m| message(run, *m)).collect();
        assert!(host.sent == sent, "{what}: other messages");
        if step.chain.is_some() {
            restart(&machine, timeouts, &mut host, &what);
        }
        if step.majority.is_none() {
            assert!(
                same_refusal(handled.refusal.as_ref(), &step.error),
                "{what}: {:?}, but in Go: {}",
                handled.refusal,
                step.error
            );
            assert_eq!(handled.added, step.added, "{what}");
        }
    }
}

/// After a restart, a node has the votes of the commit it saved.
fn restart(machine: &Machine, timeouts: Timeouts, host: &mut Recorded<'_>, what: &str) {
    let (chain, seen) = (machine.chain(), host.commits.last().cloned());
    let started = Machine::new(timeouts, chain.clone(), seen.as_ref(), host).unwrap();
    let (new, old) = (started.round_state(), machine.round_state());
    assert_eq!(new.height, old.height, "{what}");
    assert_eq!((new.round, new.step), (0, RoundStep::NewHeight), "{what}");
    let commit = |rs: &RoundState| {
        let votes = rs.last_commit.as_ref().unwrap();
        votes.make_extended_commit(&chain.params.abci).unwrap()
    };
    assert_eq!(commit(new), commit(old), "{what}");
    assert!(Machine::new(timeouts, chain.clone(), None, host).is_err());
}

/// Reads a recording, or another one from the file that the variable names.
fn read<T: serde::de::DeserializeOwned>(gzip: &[u8], variable: &str) -> Vec<T> {
    let gzip = match std::env::var_os(variable) {
        Some(path) => std::fs::read(path).unwrap(),
        None => gzip.to_vec(),
    };
    let mut json = String::new();
    flate2::read::GzDecoder::new(gzip.as_slice())
        .read_to_string(&mut json)
        .unwrap();
    let all: Vec<T> = serde_json::from_str(&json).unwrap();
    assert!(!all.is_empty());
    all
}

fn in_parallel<T: Sync>(all: &[T], f: impl Fn(&T) + Sync) {
    std::thread::scope(|scope| {
        for some in all.chunks(all.len().div_ceil(4)) {
            scope.spawn(|| some.iter().for_each(&f));
        }
    });
}

#[test]
fn does_what_cometbft_does() {
    let runs: Vec<Run> = read(include_bytes!("../testdata/rounds.json.gz"), "ROUNDS");
    in_parallel(&runs, repeat);
}

/// A node that crashed, and what CometBFT did when it was started again.
#[derive(Deserialize)]
struct Restart {
    name: String,
    config: Config,
    key: String,
    signer: String,
    log: String,
    initial: i64,
    chain: ChainData,
    seen: Vec<String>,
    invalid: HashSet<String>,
    step: Step,
    created: VecDeque<String>,
    messages: Option<Vec<String>>,
    refused: String,
    no_log: String,
    new_log: String,
    new_signer: String,
}

/// Notes what is done with a log.
struct Noted(FileWal, Notes);

impl Wal for Noted {
    fn write(&mut self, entry: &TimedWalMessage) -> Result<(), WalError> {
        if let WalMessage::RoundState { step, .. } = &entry.msg
            && step != RESTART
        {
            self.1.push("step".into());
        }
        self.0.write(entry)
    }

    fn write_sync(&mut self, entry: &TimedWalMessage) -> Result<(), WalError> {
        if let WalMessage::EndHeight(height) = entry.msg {
            self.1.push(format!("end {height}"));
        }
        self.0.write_sync(entry)
    }

    fn flush_and_sync(&mut self) -> Result<(), WalError> {
        self.1.push("sync".into());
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

/// Removes an entry from a log wherever it is.
fn without(mut log: &[u8], entry: &[u8]) -> Vec<u8> {
    let mut rest = vec![];
    while let Some((first, after)) = log.split_first() {
        if let Some(after) = log.strip_prefix(entry) {
            log = after;
        } else {
            rest.push(*first);
            log = after;
        }
    }
    rest
}

/// The parts of a schedule in a trace.
fn scheduled(note: &str) -> Option<TimeoutInfo> {
    let numbers: Vec<i64> = note
        .strip_prefix("schedule ")?
        .split(' ')
        .map(|n| n.parse().unwrap())
        .collect();
    Some(TimeoutInfo {
        duration: numbers[0],
        height: numbers[1],
        round: numbers[2].try_into().unwrap(),
        step: RoundStep::from_u32(numbers[3].try_into().unwrap()).unwrap(),
    })
}

fn start_again(restart: &Restart) {
    let Restart { name, step, .. } = restart;
    let run = Run {
        name: name.clone(),
        config: Config::default(),
        key: restart.key.clone(),
        initial: restart.initial,
        chain: ChainData::default(),
        now: step.now,
        messages: restart.messages.clone().unwrap_or_default(),
        invalid: restart.invalid.clone(),
        steps: vec![],
    };
    let mut blocks = Recorded::new(&run, step);
    let commit = |c: &String| Commit::from_proto(&pb::Commit::decode(bytes(c).as_slice()).unwrap());
    blocks.created = Some(restart.created.clone());
    blocks.commits = restart.seen.iter().map(|c| commit(c).unwrap()).collect();
    let trace = blocks.trace.clone();

    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str| dir.path().join(name);
    std::fs::write(file("wal"), bytes(&restart.log)).unwrap();
    std::fs::write(file("state.json"), &restart.signer).unwrap();
    let key = privval::FilePvKey::from_priv_key(blocks.key).unwrap();
    std::fs::write(file("key.json"), key.to_json()).unwrap();
    let now = Time::from_unix(step.now.0, step.now.1);
    let options = GroupOptions {
        group_check_duration: std::time::Duration::ZERO,
        flush_interval: std::time::Duration::ZERO,
        ..GroupOptions::default()
    };
    let log = FileWal::open_with(file("wal"), now, options).unwrap();
    let events = Notes::default();
    let seen = events.clone();
    let parts = Parts {
        log: Box::new(Noted(log, trace.clone())),
        signer: Some(Box::new(
            FilePv::load(file("key.json"), file("state.json")).unwrap(),
        )),
        clock: Box::new(move || now),
        events: Box::new(move |_, event| seen.push(format!("{event:?}"))),
        blocks,
    };
    let config = crate::Config {
        timeouts: restart.config.timeouts(),
        double_sign_check_height: restart.config.double_sign_check_height,
    };
    let runner = match Runner::start(config, restart.chain.chain(restart.initial), parts) {
        Ok(runner) => runner,
        Err(StartError::SignedRecently(_)) => {
            let refused = "found signature from the same key";
            return assert_eq!(restart.refused, refused, "{name}");
        }
        Err(StartError::Log(_)) => return assert_eq!(restart.refused, "corrupt", "{name}"),
        Err(StartError::Halt(Halt(why))) => {
            let known = why.strip_suffix("invalid").unwrap_or(&why);
            assert!(step.panic.starts_with(known) && !step.panic.is_empty());
            return;
        }
    };
    assert_eq!((&*restart.refused, &*step.panic), ("", ""), "{name}");
    let state = runner.machine().round_state();
    assert_eq!(describe(state), step.state, "{name}");
    let signer = std::fs::read_to_string(file("state.json")).unwrap();
    let json = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
    assert_eq!(json(&signer), json(&restart.new_signer), "{name}");
    let mut trace = trace.take();
    // CometBFT does not log the end of the last height if it is missing.
    let no_end = restart.no_log.contains("WAL does not contain #ENDHEIGHT");
    let last = restart.chain.height;
    if no_end {
        assert_eq!(trace.remove(0), format!("end {last}"), "{name}");
    }
    assert!(restart.no_log.is_empty() || !trace.contains(&"step".into()));
    let mut timer = TimeoutTicker::default();
    for timeout in step.trace.iter().filter_map(|note| scheduled(note)) {
        timer.schedule(timeout, now);
    }
    assert_eq!(runner.deadline(), timer.deadline(), "{name}");
    trace.retain(|note| !note.starts_with("schedule "));
    let mut expected = step.trace.clone();
    expected.retain(|note| !note.starts_with("schedule "));
    assert_eq!(trace, expected, "{name}");
    let sent: Vec<_> = step.sent.iter().map(|m| message(&run, *m)).collect();
    let queue = runner.queue();
    assert_eq!(queue.len(), sent.len(), "{name}");
    let valid = |p: &Proposal| {
        let bytes = ctypes::canonical::proposal_sign_bytes("gaia-test", &p.to_proto()).unwrap();
        key.pub_key().verify_signature(&bytes, &p.signature)
    };
    for (ours, theirs) in queue.into_iter().zip(sent) {
        let ours = match (ours, &theirs) {
            (Input::Proposal(mut ours), Input::Proposal(theirs)) => {
                assert!(valid(&ours), "{name}: the signature is not valid");
                if !valid(theirs) {
                    // CometBFT signed it again, but did not take over the time of the
                    // first signature.
                    ours.timestamp = theirs.timestamp;
                }
                Input::Proposal(ours)
            }
            (ours, _) => ours,
        };
        assert!(ours == theirs, "{name}: other messages");
    }
    drop(runner);
    // CometBFT does not mark restarts.
    let mark = TimedWalMessage {
        time: now,
        msg: WalMessage::RoundState {
            height: restart.initial.max(restart.chain.height + 1),
            round: 0,
            step: RESTART.into(),
        },
    };
    let log = std::fs::read(file("wal")).unwrap();
    let log = without(&log, &encode(&mark).unwrap());
    let mut expected = bytes(&restart.new_log);
    let old = bytes(&restart.log);
    let (_, good, _) = decode_all(&old);
    if (old.len() - good < 4 || no_end) && expected.starts_with(&old) {
        // CometBFT did not notice that these bytes are not an entry.
        expected.drain(good..old.len());
    }
    if no_end {
        // The end of the last height is new, and that of height 0 if nothing was left.
        let entries = |log: &[u8]| {
            let (mut entries, _, error) = decode_all(log);
            assert_eq!(error, None, "{name}");
            entries.retain(|e| {
                !matches!(e.msg, WalMessage::EndHeight(height) if height == last || height == 0)
            });
            entries
        };
        assert!(entries(&log) == entries(&expected), "{name}: another log");
        return;
    }
    assert!(log == expected, "{name}: another log");
}

#[test]
fn recovers_from_crashes_as_cometbft_does() {
    let restarts: Vec<Restart> = read(include_bytes!("../testdata/restarts.json.gz"), "RESTARTS");
    in_parallel(&restarts, start_again);
}
