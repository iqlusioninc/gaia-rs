//! Repeats what the consensus state of CometBFT v0.38.27 did with random messages
//! and timeouts, and compares every state and all that it did on the way.
//! `testdata/record_test.go` recorded it.
#![allow(clippy::unwrap_used, clippy::panic, reason = "tests fail by panicking")]

use std::collections::HashSet;
use std::io::Read;
use std::sync::Arc;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use consensus::{ConsensusMessage, RoundStep, TimeoutInfo, VoteSet};
use crypto::ed25519;
use ctypes::proto::types as pb;
use ctypes::{
    BLOCK_PART_SIZE_BYTES, BlockId, Commit, ConsensusParams, PartSet, Proposal, PubKey, Time,
    ValidatorSet, Vote,
};
use prost::Message;
use serde::Deserialize;

use crate::{
    Chain, Event, Halt, Handled, Host, Input, Machine, Proposed, Refusal, RoundState, Timeouts,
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

#[derive(Deserialize)]
struct Config {
    skip_commit: bool,
    create_empty_blocks: bool,
    interval: i64,
}

#[derive(Deserialize)]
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
    trace: Vec<String>,
    events: Vec<String>,
    sent: Vec<Input>,
    saved: Option<i64>,
    seen: Option<Commit>,
}

impl Recorded<'_> {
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
                self.trace.push("step".into());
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
        self.trace
            .push(format!("schedule {duration} {height} {round} {step}"));
    }

    fn send(&mut self, message: Input) {
        self.sent.push(message);
    }

    fn sync_log(&mut self) -> Result<(), String> {
        self.trace.push("sync".into());
        Ok(())
    }

    fn log_end_of_height(&mut self, height: i64) -> Result<(), String> {
        self.trace.push(format!("end {height}"));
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

    fn create_block(
        &mut self,
        chain: &Chain,
        height: i64,
        last_commit: Commit,
        proposer: &[u8],
    ) -> Result<(Proposed, PartSet), Halt> {
        self.trace.push("create".into());
        if self.step.created.is_empty() {
            assert!(self.step.refuse, "CometBFT made no block");
            // Nobody sees it, as it is not signed.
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
        let bytes = bytes(&self.step.created);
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
        self.trace.push("process".into());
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
        self.trace.push(format!(
            "save {} {}",
            hex::encode_upper(block.hash()),
            hex::encode_upper(commit)
        ));
        self.seen = Some(seen);
        Ok(())
    }

    fn apply_block(&mut self, _: &Chain, _: &Arc<Proposed>, _: &PartSet) -> Result<Chain, Halt> {
        self.trace.push("apply".into());
        Ok(self.step.chain.as_ref().unwrap().chain(self.run.initial))
    }

    fn report_conflict(&mut self, a: Vote, b: Vote) {
        self.trace.push(format!(
            "conflict {} {}",
            hex::encode_upper(a.signature),
            hex::encode_upper(b.signature)
        ));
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
    let seed = hex::decode(&run.key).unwrap().try_into().unwrap();
    let mut host = Recorded {
        run,
        step: &first,
        key: ed25519::private_key_from_seed(&seed),
        trace: vec![],
        events: vec![],
        sent: vec![],
        saved: None,
        seen: None,
    };
    let timeouts = Timeouts {
        skip_commit: run.config.skip_commit,
        create_empty_blocks: run.config.create_empty_blocks,
        create_empty_blocks_interval: run.config.interval,
        ..Timeouts::default()
    };
    let chain = run.chain.chain(run.initial);
    let mut machine = Machine::new(timeouts, chain, None, &mut host).unwrap();
    for (i, step) in run.steps.iter().enumerate() {
        let what = format!("{}, step {i}", run.name);
        host.step = step;
        (host.trace, host.events, host.sent) = (vec![], vec![], vec![]);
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
        assert_eq!(host.trace, step.trace, "{what}");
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
    let (chain, seen) = (machine.chain(), host.seen.take());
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

#[test]
fn does_what_cometbft_does() {
    // Another recording can be tried with this.
    let file = match std::env::var_os("ROUNDS") {
        Some(path) => std::fs::read(path).unwrap(),
        None => include_bytes!("../testdata/rounds.json.gz").to_vec(),
    };
    let mut json = String::new();
    flate2::read::GzDecoder::new(file.as_slice())
        .read_to_string(&mut json)
        .unwrap();
    let runs: Vec<Run> = serde_json::from_str(&json).unwrap();
    assert!(!runs.is_empty());
    std::thread::scope(|scope| {
        for runs in runs.chunks(runs.len().div_ceil(4)) {
            scope.spawn(|| runs.iter().for_each(repeat));
        }
    });
}
