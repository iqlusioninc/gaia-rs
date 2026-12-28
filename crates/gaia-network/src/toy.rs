//! A chain with an application that is easy to write again in Go:
//! `testdata/validator.go`. The hash of its state depends on all that it gets with a
//! block.
#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use crypto::ed25519;
use ctypes::proto::abci::{
    ExecTxResult, RequestFinalizeBlock, RequestPrepareProposal, RequestProcessProposal,
    ResponseCheckTx, ResponseFinalizeBlock, ValidatorUpdate,
};
use gaia_execution::{Application, CheckTx, Config, Executor, Stores, at_genesis};
use nodestore::GenesisDoc;
use privval::{FilePv, FilePvKey};

use gaia_network::{Config as Connections, Discovery, Mempool, Node, NodeKey, Role};

pub(crate) struct App {
    validators: Vec<ctypes::PubKey>,
    /// Proposes some blocks that all others refuse.
    pub(crate) faulty: bool,
    /// Blocks only have transactions of users, and others change nothing.
    quiet: bool,
    saved: (i64, Vec<u8>),
    next: (i64, Vec<u8>),
    /// The transactions of users that were in blocks.
    done: Arc<BTreeSet<Vec<u8>>>,
}

/// The state after a block.
struct Checks {
    height: i64,
    done: Arc<BTreeSet<Vec<u8>>>,
}

impl CheckTx for Checks {
    /// Users send `user <last height> <anything>`, each only once.
    fn check_tx(&self, tx: &[u8], _: bool) -> Result<ResponseCheckTx, String> {
        let text = String::from_utf8_lossy(tx);
        let mut words = text.split(' ');
        let good = words.next() == Some("user")
            && (words.next().and_then(|word| word.parse::<i64>().ok()))
                .is_some_and(|last| last > self.height)
            && !self.done.contains(tx);
        Ok(ResponseCheckTx {
            code: u32::from(!good),
            gas_wanted: 1,
            ..ResponseCheckTx::default()
        })
    }
}

const REFUSED: &[u8] = b"refuse this";

impl Application for App {
    fn last_block(&mut self) -> Result<(i64, Vec<u8>), String> {
        Ok(self.saved.clone())
    }

    /// Every fifth block has several parts.
    fn prepare_proposal(&mut self, r: RequestPrepareProposal) -> Result<Vec<Vec<u8>>, String> {
        if self.faulty && r.height % 3 == 0 {
            return Ok(vec![REFUSED.to_vec()]);
        }
        if self.quiet {
            return Ok(r.txs);
        }
        let mut txs = vec![format!("tx {}", r.height).into_bytes()];
        if r.height % 5 == 0 {
            txs.push(vec![u8::try_from(r.height % 251).unwrap(); 100_000]);
        }
        txs.extend(r.txs);
        Ok(txs)
    }

    fn process_proposal(&mut self, r: RequestProcessProposal) -> Result<bool, String> {
        Ok(r.txs.iter().all(|tx| tx != REFUSED))
    }

    fn finalize_block(&mut self, r: RequestFinalizeBlock) -> Result<ResponseFinalizeBlock, String> {
        let time = r.time.unwrap();
        let mut bytes = self.saved.1.clone();
        let number = |bytes: &mut Vec<u8>, n: i64| bytes.extend(n.to_be_bytes());
        for n in [r.height, time.seconds, time.nanos.into()] {
            number(&mut bytes, n);
        }
        bytes.extend(&r.hash);
        bytes.extend(&r.proposer_address);
        bytes.extend(&r.next_validators_hash);
        for tx in &r.txs {
            number(&mut bytes, i64::try_from(tx.len()).unwrap());
            bytes.extend(tx);
            if tx.starts_with(b"user") {
                Arc::make_mut(&mut self.done).insert(tx.clone());
            }
        }
        let commit = r.decided_last_commit.unwrap_or_default();
        number(&mut bytes, commit.round.into());
        for vote in commit.votes {
            let validator = vote.validator.unwrap();
            bytes.extend(validator.address);
            number(&mut bytes, validator.power);
            number(&mut bytes, vote.block_id_flag.into());
        }
        number(&mut bytes, i64::try_from(r.misbehavior.len()).unwrap());
        for evidence in r.misbehavior {
            let (validator, time) = (evidence.validator.unwrap(), evidence.time.unwrap());
            bytes.extend(validator.address);
            for n in [
                evidence.r#type.into(),
                validator.power,
                evidence.height,
                time.seconds,
                time.nanos.into(),
                evidence.total_voting_power,
            ] {
                number(&mut bytes, n);
            }
        }
        let hash = if self.quiet && r.txs.is_empty() {
            self.saved.1.clone()
        } else {
            hash::sha256(&bytes).to_vec()
        };
        self.next = (r.height, hash.clone());

        // The powers of the validators change.
        let count = i64::try_from(self.validators.len()).unwrap();
        let updates = (r.height % 4 == 0).then(|| ValidatorUpdate {
            pub_key: Some(
                self.validators[usize::try_from(r.height / 4 % count).unwrap()].to_proto(),
            ),
            power: 10 + r.height % 3,
        });
        Ok(ResponseFinalizeBlock {
            tx_results: vec![ExecTxResult::default(); r.txs.len()],
            validator_updates: updates.into_iter().collect(),
            app_hash: hash,
            ..ResponseFinalizeBlock::default()
        })
    }

    fn commit(&mut self) -> Result<i64, String> {
        self.saved = self.next.clone();
        Ok(0)
    }

    fn checks(&mut self) -> Result<Arc<dyn CheckTx>, String> {
        Ok(Arc::new(Checks {
            height: self.saved.0,
            done: Arc::clone(&self.done),
        }))
    }
}

/// Makes the files of nodes, of which some are validators.
pub(crate) fn homes(dir: &Path, validators: u8, others: u8) -> Vec<PathBuf> {
    let key = |i| FilePvKey::from_priv_key(ed25519::private_key_from_seed(&[i; 32])).unwrap();
    let listed: Vec<_> = (0..validators)
        .map(|i| {
            let key = STANDARD.encode(key(i).pub_key().bytes());
            serde_json::json!({
                "pub_key": {"type": "tendermint/PubKeyEd25519", "value": key},
                "power": "10",
            })
        })
        .collect();
    let genesis = serde_json::json!({
        "genesis_time": "2023-11-14T22:13:20Z",
        "chain_id": "toy",
        "initial_height": "3",
        "validators": listed,
    });
    (0..validators + others)
        .map(|i| {
            let home = dir.join(i.to_string());
            std::fs::create_dir(&home).unwrap();
            std::fs::write(home.join("genesis.json"), genesis.to_string()).unwrap();
            NodeKey::generate()
                .save(&home.join("node_key.json"))
                .unwrap();
            if i < validators {
                let files = ["priv_validator_key.json", "priv_validator_state.json"];
                let [key_file, state] = files.map(|file| Some(home.join(file)));
                FilePv::new(key(i), key_file, state).save().unwrap();
            }
            home
        })
        .collect()
}

/// Starts a node, or starts it again. The directory has the files of CometBFT:
/// `genesis.json`, `node_key.json`, and for a validator `priv_validator_key.json` and
/// `priv_validator_state.json`. With `seeds`, it finds other nodes by itself.
pub(crate) fn start(
    home: &Path,
    faulty: bool,
    timeouts: gaia_consensus::Timeouts,
    listen: Option<String>,
    peers: Vec<String>,
    seeds: Option<Vec<String>>,
) -> Node<App> {
    let now = consensus::ticker::system_now;
    let genesis = std::fs::read(home.join("genesis.json")).unwrap();
    let genesis = at_genesis(&GenesisDoc::from_json(&genesis, now()).unwrap()).unwrap();
    let app = App {
        validators: (genesis.validators.validators.iter())
            .map(|v| v.pub_key.clone())
            .collect(),
        faulty,
        quiet: timeouts.waits_for_txs(),
        saved: Default::default(),
        next: Default::default(),
        done: Arc::default(),
    };
    let stores = Stores::open(&home.join("data")).unwrap();
    if stores.state().unwrap().is_none() {
        stores.start(&genesis, None).unwrap();
    }
    let executor = Executor::open(app, Mempool::default(), stores, Config::new(now)).unwrap();
    let key = home.join("priv_validator_key.json");
    let signer = key
        .exists()
        .then(|| FilePv::load(key, home.join("priv_validator_state.json")).unwrap());
    let role = Role {
        config: gaia_consensus::Config {
            timeouts,
            ..Default::default()
        },
        log: Box::new(consensus::FileWal::open(home.join("wal"), now()).unwrap()),
        signer: signer.map(|signer| Box::new(signer) as _),
    };
    let discovery = seeds.map(|seeds| Discovery {
        seeds,
        file: Some(home.join("addrbook.json")),
        private_addresses: true,
    });
    let config = Connections {
        chain_id: genesis.chain_id.clone(),
        app_version: 0,
        moniker: "toy".into(),
        key: NodeKey::load(&home.join("node_key.json")).unwrap(),
        listen,
        peers,
        allow_duplicate_ip: true,
        external: None,
        discovery,
        rpc: None,
    };
    Node::start(executor, role, config).unwrap()
}
