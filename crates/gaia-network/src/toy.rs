//! A chain with an application that is easy to write again in Go:
//! `testdata/validator.go`. The hash of its state depends on all that it gets with a
//! block.
#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use crypto::ed25519;
use ctypes::proto::abci::{
    ExecTxResult, RequestFinalizeBlock, RequestPrepareProposal, RequestProcessProposal,
    ResponseFinalizeBlock, ValidatorUpdate,
};
use gaia_execution::{Application, Config, Executor, Stores, at_genesis};
use nodestore::GenesisDoc;
use privval::{FilePv, FilePvKey};

use gaia_network::{Config as Connections, Node, NodeKey, Role};

pub(crate) struct App {
    validators: Vec<ctypes::PubKey>,
    /// Proposes some blocks that all others refuse.
    pub(crate) faulty: bool,
    saved: (i64, Vec<u8>),
    next: (i64, Vec<u8>),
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
        let mut txs = vec![format!("tx {}", r.height).into_bytes()];
        if r.height % 5 == 0 {
            txs.push(vec![u8::try_from(r.height % 251).unwrap(); 100_000]);
        }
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
        let hash = hash::sha256(&bytes).to_vec();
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
/// `priv_validator_state.json`.
pub(crate) fn start(
    home: &Path,
    faulty: bool,
    timeouts: gaia_consensus::Timeouts,
    listen: Option<String>,
    peers: Vec<String>,
) -> Node<App> {
    let now = consensus::ticker::system_now;
    let genesis = std::fs::read(home.join("genesis.json")).unwrap();
    let genesis = at_genesis(&GenesisDoc::from_json(&genesis, now()).unwrap()).unwrap();
    let app = App {
        validators: (genesis.validators.validators.iter())
            .map(|v| v.pub_key.clone())
            .collect(),
        faulty,
        saved: Default::default(),
        next: Default::default(),
    };
    let stores = Stores::open(&home.join("data")).unwrap();
    if stores.state().unwrap().is_none() {
        stores.start(&genesis, None).unwrap();
    }
    let executor = Executor::open(app, (), stores, Config::new(now)).unwrap();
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
    let config = Connections {
        chain_id: genesis.chain_id.clone(),
        app_version: 0,
        moniker: "toy".into(),
        key: NodeKey::load(&home.join("node_key.json")).unwrap(),
        listen,
        peers,
        allow_duplicate_ip: true,
    };
    Node::start(executor, role, config).unwrap()
}
