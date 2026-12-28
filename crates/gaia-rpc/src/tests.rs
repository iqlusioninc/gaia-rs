#![allow(clippy::unwrap_used, clippy::panic, reason = "tests fail by panicking")]

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use celestia_core_proto::tendermint::types as pb;
use crypto::ed25519;
use ctypes::proto::abci::{
    Event, EventAttribute, RequestFinalizeBlock, RequestPrepareProposal, RequestProcessProposal,
    RequestQuery, ResponseCheckTx, ResponseFinalizeBlock, ResponseInfo, ResponseQuery,
};
use ctypes::{Block, Commit, PubKey, Time};
use gaia_consensus::{Blocks as _, Proposed, Timeouts};
use gaia_execution::{Application, CheckTx, Executor, Queries, Stores, at_genesis};
use gaia_network::{Mempool, Node, NodeKey, Role};
use nodestore::GenesisDoc;
use privval::{FilePv, FilePvKey};
use prost::Message as _;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Config, Index, Server};

/// The application of `testdata/record.go`, which gives the recorded results. Without
/// any, transactions just succeed.
struct App {
    height: i64,
    next: i64,
    recorded: BTreeMap<i64, ResponseFinalizeBlock>,
}

fn app_hash(height: i64) -> Vec<u8> {
    if height == 0 {
        return vec![];
    }
    format!("the app hash of block {height:07}....").into()
}

struct Answers(i64);

impl Queries for Answers {
    fn info(&self) -> Result<ResponseInfo, String> {
        Ok(ResponseInfo {
            data: "App".into(),
            version: "1<2".into(),
            app_version: 7,
            last_block_height: self.0,
            last_block_app_hash: app_hash(self.0),
            ..ResponseInfo::default()
        })
    }

    fn query(&self, r: RequestQuery) -> Result<ResponseQuery, String> {
        if r.path == "/echo" {
            return Ok(ResponseQuery {
                key: r.data.clone(),
                value: r.data,
                height: r.height,
                info: r.prove.to_string(),
                ..ResponseQuery::default()
            });
        }
        Ok(ResponseQuery {
            code: 3,
            log: format!("no <path> {}", r.path),
            codespace: "test".into(),
            index: 4,
            ..ResponseQuery::default()
        })
    }
}

fn event(kind: &str, key: &str, value: &str) -> Event {
    Event {
        r#type: kind.into(),
        attributes: vec![EventAttribute {
            key: key.into(),
            value: value.into(),
            index: true,
        }],
    }
}

struct Checks;

impl CheckTx for Checks {
    fn check_tx(&self, tx: &[u8], _: bool) -> Result<ResponseCheckTx, String> {
        if tx.starts_with(b"bad") {
            return Ok(ResponseCheckTx {
                code: 5,
                log: "a \"bad\" one".into(),
                codespace: "test".into(),
                gas_used: 2,
                ..ResponseCheckTx::default()
            });
        }
        Ok(ResponseCheckTx {
            data: b"fine".to_vec(),
            gas_wanted: 7,
            gas_used: 3,
            info: "ok".into(),
            events: vec![event("check", "a", "1")],
            ..ResponseCheckTx::default()
        })
    }
}

impl Application for App {
    fn last_block(&mut self) -> Result<(i64, Vec<u8>), String> {
        Ok((self.height, app_hash(self.height)))
    }

    fn prepare_proposal(&mut self, r: RequestPrepareProposal) -> Result<Vec<Vec<u8>>, String> {
        Ok(r.txs)
    }

    fn process_proposal(&mut self, _: RequestProcessProposal) -> Result<bool, String> {
        Ok(true)
    }

    fn finalize_block(&mut self, r: RequestFinalizeBlock) -> Result<ResponseFinalizeBlock, String> {
        self.next = r.height;
        if let Some(recorded) = self.recorded.remove(&r.height) {
            return Ok(recorded);
        }
        let result = ctypes::proto::abci::ExecTxResult {
            events: vec![event("transfer", "sender", "alice")],
            ..Default::default()
        };
        Ok(ResponseFinalizeBlock {
            tx_results: vec![result; r.txs.len()],
            app_hash: app_hash(r.height),
            ..ResponseFinalizeBlock::default()
        })
    }

    fn commit(&mut self) -> Result<i64, String> {
        self.height = self.next;
        Ok(0)
    }

    fn checks(&mut self) -> Result<Arc<dyn CheckTx>, String> {
        Ok(Arc::new(Checks))
    }

    fn queries(&mut self) -> Arc<dyn Queries> {
        Arc::new(Answers(self.height))
    }
}

fn now() -> Time {
    consensus::ticker::system_now()
}

/// A node with its server. The server is dropped first.
struct Running {
    server: Server,
    node: Node<App>,
    _dir: tempfile::TempDir,
}

/// A chain that begins with this genesis document.
fn executor(
    genesis: &Value,
    recorded: BTreeMap<i64, ResponseFinalizeBlock>,
) -> Executor<App, Mempool> {
    let genesis = GenesisDoc::from_json(genesis.to_string().as_bytes(), now()).unwrap();
    let stores = Stores::in_memory().unwrap();
    stores.start(&at_genesis(&genesis).unwrap(), None).unwrap();
    let app = App {
        height: 0,
        next: 0,
        recorded,
    };
    let config = gaia_execution::Config::new(now);
    Executor::open(app, Mempool::default(), stores, config).unwrap()
}

/// Answers clients of a node, with changes to the configuration.
fn run(
    mut executor: Executor<App, Mempool>,
    index: Index,
    signer: Option<FilePvKey>,
    change: impl FnOnce(&mut Config),
) -> Running {
    let dir = tempfile::tempdir().unwrap();
    let queries = executor.app().queries();
    let ms = 1_000_000;
    let key = signer.as_ref().map(FilePvKey::pub_key);
    let role = Role {
        config: gaia_consensus::Config {
            timeouts: Timeouts {
                commit: 20 * ms,
                ..Timeouts::default()
            },
            ..gaia_consensus::Config::default()
        },
        log: Box::new(consensus::FileWal::open(dir.path().join("wal"), now()).unwrap()),
        signer: signer.map(|key| Box::new(FilePv::new(key, None, None)) as _),
    };
    let network = gaia_network::Config {
        chain_id: executor.state().chain_id.clone(),
        app_version: executor.state().version.app,
        moniker: "test".into(),
        key: NodeKey::generate(),
        listen: None,
        peers: vec![],
        allow_duplicate_ip: true,
        external: None,
        discovery: None,
        rpc: Some("tcp://127.0.0.1:0".into()),
    };
    let node = Node::start(executor, role, network).unwrap();
    let mut config = Config::new("127.0.0.1:0".parse().unwrap());
    change(&mut config);
    let key = key.unwrap_or(PubKey::Ed25519([1; 32]));
    let server = Server::start(config, node.view(), queries, key, index).unwrap();
    node.listen(server.listener());
    Running {
        server,
        node,
        _dir: dir,
    }
}

struct Response {
    status: u16,
    headers: BTreeMap<String, String>,
    body: String,
}

/// Sends a request on its own connection.
fn send(server: &Server, method: &str, path: &str, form: bool, body: &str) -> Response {
    let mut stream = TcpStream::connect(server.address()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let form = if form {
        "Content-Type: application/x-www-form-urlencoded\r\n"
    } else {
        ""
    };
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: node\r\nConnection: close\r\n{form}Content-Length: \
         {}\r\n\r\n",
        body.len()
    );
    stream
        .write_all(&[head.as_bytes(), body.as_bytes()].concat())
        .unwrap();
    let mut answer = vec![];
    stream.read_to_end(&mut answer).unwrap();
    let answer = String::from_utf8(answer).unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    let mut lines = head.lines();
    let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse();
    let headers = lines.map(|line| line.split_once(": ").unwrap());
    let ours = ["date", "x-server-time", "content-length", "connection"];
    Response {
        status: status.unwrap(),
        headers: (headers.map(|(name, value)| (name.to_lowercase(), value.to_owned())))
            .filter(|(name, _)| !ours.contains(&name.as_str()))
            .collect(),
        body: body.to_owned(),
    }
}

fn call(server: &Server, method: &str, params: &Value) -> Value {
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let response = send(server, "POST", "/", false, &request.to_string());
    serde_json::from_str(&response.body).unwrap()
}

/// A WebSocket connection.
struct Socket(TcpStream);

impl Socket {
    fn open(server: &Server) -> Self {
        let mut stream = TcpStream::connect(server.address()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        stream
            .write_all(
                b"GET /websocket HTTP/1.1\r\nHost: node\r\nUpgrade: websocket\r\nConnection: \
                  Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                  Sec-WebSocket-Version: 13\r\n\r\n",
            )
            .unwrap();
        let mut head = vec![];
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        assert!(head.starts_with(b"HTTP/1.1 101 "));
        Self(stream)
    }

    fn send(&mut self, message: &str) {
        let mut frame = vec![0x81];
        match u16::try_from(message.len()).unwrap() {
            n @ ..126 => frame.push(0x80 | u8::try_from(n).unwrap()),
            n => {
                frame.push(0x80 | 126);
                frame.extend(n.to_be_bytes());
            }
        }
        // The mask, which changes nothing.
        frame.extend([0; 4]);
        frame.extend(message.bytes());
        self.0.write_all(&frame).unwrap();
    }

    /// The next message, or nothing if the server closed the connection.
    fn receive(&mut self) -> Option<String> {
        let mut head = [0; 2];
        self.0.read_exact(&mut head).ok()?;
        let mut length = vec![0; [0, 2, 8][usize::from(head[1].saturating_sub(125))]];
        self.0.read_exact(&mut length).unwrap();
        let length = match &length[..] {
            [] => head[1].into(),
            long => long.iter().fold(0, |n, byte| n << 8 | usize::from(*byte)),
        };
        let mut message = vec![0; length];
        self.0.read_exact(&mut message).unwrap();
        (head[0] == 0x81).then(|| String::from_utf8(message).unwrap())
    }

    fn call(&mut self, id: u32, method: &str, params: &Value) -> Value {
        self.send(
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string(),
        );
        self.value()
    }

    fn value(&mut self) -> Value {
        serde_json::from_str(&self.receive().unwrap()).unwrap()
    }
}

#[derive(Deserialize)]
struct Recorded {
    genesis: Value,
    blocks: Vec<RecordedBlock>,
    requests: Vec<Exchange>,
    messages: Vec<(String, String)>,
}

#[derive(Deserialize)]
struct RecordedBlock {
    block: String,
    seen: String,
    response: String,
}

#[derive(Deserialize)]
struct Exchange {
    method: String,
    path: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    form: bool,
    status: u16,
    headers: BTreeMap<String, String>,
    answer: String,
}

/// Go describes the type of its variable when JSON has something else.
fn plain(answer: &str) -> &str {
    match answer.find(" into Go value of type struct") {
        Some(at) => &answer[..at],
        None => answer.trim_end_matches("\"}}"),
    }
}

/// A node with the recorded blocks answers as CometBFT did.
#[test]
fn answers_like_cometbft() {
    let gz = &include_bytes!("../testdata/rpc.json.gz")[..];
    let recorded: Recorded = serde_json::from_reader(flate2::read::GzDecoder::new(gz)).unwrap();
    let blocks: Vec<_> = (recorded.blocks.iter())
        .map(|recorded| {
            let decode = |text| STANDARD.decode(text).unwrap();
            let block = pb::Block::decode(&decode(&recorded.block)[..]).unwrap();
            let seen = pb::Commit::decode(&decode(&recorded.seen)[..]).unwrap();
            let response = ResponseFinalizeBlock::decode(&decode(&recorded.response)[..]);
            (
                Block::from_proto(&block).unwrap(),
                Commit::from_proto(&seen).unwrap(),
                response.unwrap(),
            )
        })
        .collect();
    let responses = blocks
        .iter()
        .map(|(block, _, r)| (block.header.height, r.clone()));
    let mut executor = executor(&recorded.genesis, responses.collect());
    let index = Index::in_memory();
    let bus = rpc::EventBus::default();
    for (block, seen, _) in blocks {
        let block = Arc::new(Proposed::new(block).unwrap());
        let parts = block.parts().unwrap();
        let chain = executor.chain();
        executor.save_block(&block, &parts, seen).unwrap();
        executor.apply_block(&chain, &block, &parts).unwrap();
        let height = chain.last_block_height.max(2) + 1;
        // The server adds the last one, which is not in the index yet.
        if height < 14 {
            crate::index::publish(executor.stores(), &index, &bus, height).unwrap();
        }
    }
    // It starts again without its mempool, as the other one did.
    let app = App {
        height: 14,
        next: 14,
        recorded: BTreeMap::new(),
    };
    let config = gaia_execution::Config::new(now);
    let stores = executor.stores().clone();
    let executor = Executor::open(app, Mempool::default(), stores, config).unwrap();
    let running = run(executor, index, None, |_| {});
    // Both have no peers, and so still wait for the blocks of others.
    let server = &running.server;
    assert!(running.node.view().syncing());

    let mut different = vec![];
    for exchange in &recorded.requests {
        let Exchange {
            method,
            path,
            body,
            form,
            ..
        } = exchange;
        let got = send(server, method, path, *form, body);
        let want = (exchange.status, &exchange.headers, plain(&exchange.answer));
        if (got.status, &got.headers, plain(&got.body)) != want {
            different.push(format!(
                "{method} {path} {body}\n got {} {:?} {}\nwant {} {:?} {}",
                got.status,
                got.headers,
                got.body,
                exchange.status,
                exchange.headers,
                exchange.answer
            ));
        }
    }
    let mut socket = Socket::open(server);
    for (message, answer) in &recorded.messages {
        socket.send(message);
        if answer.is_empty() {
            continue;
        }
        let got = socket.receive().unwrap();
        if plain(&got) != plain(answer) {
            different.push(format!("{message}\n got {got}\nwant {answer}"));
        }
    }
    if let Ok(path) = std::env::var("RPC_DIFFERENCES") {
        std::fs::write(path, different.join("\n\n")).unwrap();
    }
    assert!(
        different.is_empty(),
        "{} are different, first:\n{}",
        different.len(),
        different[0]
    );
}

/// A chain with one validator, which runs until this is dropped.
struct Chain {
    server: Arc<Server>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Chain {
    fn start(index: Index, change: impl FnOnce(&mut Config)) -> Self {
        let seed = ed25519::private_key_from_seed(&[9; 32]);
        let signer = FilePvKey::from_priv_key(seed).unwrap();
        let genesis = json!({
            "genesis_time": "2023-11-14T22:13:20Z",
            "chain_id": "one",
            "validators": [{
                "pub_key": {
                    "type": "tendermint/PubKeyEd25519",
                    "value": STANDARD.encode(signer.pub_key().bytes()),
                },
                "power": "10",
            }],
        });
        let executor = executor(&genesis, BTreeMap::new());
        let running = run(executor, index, Some(signer), change);
        let Running { server, node, _dir } = running;
        let (server, stop) = (Arc::new(server), Arc::new(AtomicBool::new(false)));
        let (publisher, stopped) = (Arc::clone(&server), Arc::clone(&stop));
        let thread = std::thread::spawn(move || {
            let (mut node, _dir) = (node, _dir);
            while !stopped.load(Ordering::SeqCst) {
                if node.step(Duration::from_millis(100)).unwrap() {
                    let height = node.executor().unwrap().state().last_block_height;
                    publisher.publish(height);
                }
            }
        });
        Self {
            server,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Chain {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.take().unwrap().join().unwrap();
    }
}

fn tx(text: &str) -> Value {
    json!({"tx": STANDARD.encode(text)})
}

/// Clients can submit transactions, wait for them, and find them.
#[test]
fn takes_transactions() {
    let chain = Chain::start(Index::in_memory(), |_| {});
    let server = &chain.server;
    let done = &call(server, "broadcast_tx_commit", &tx("one"))["result"];
    assert_eq!(done["check_tx"]["data"], STANDARD.encode("fine"));
    assert_eq!(done["tx_result"]["code"], 0);
    let found = &call(
        server,
        "tx_search",
        &json!({"query": "transfer.sender='alice'", "prove": true}),
    )["result"];
    assert_eq!(found["total_count"], "1");
    assert_eq!(found["txs"][0]["hash"], done["hash"]);
    assert_eq!(found["txs"][0]["height"], done["height"]);
    assert_eq!(found["txs"][0]["proof"]["data"], STANDARD.encode("one"));

    // Waiting for it is over at once if the application refuses it.
    let refused = &call(server, "broadcast_tx_commit", &tx("bad"))["result"];
    assert_eq!(refused["check_tx"]["code"], 5);
    assert_eq!(refused["height"], "0");
    // No subscription is left.
    assert_eq!(server.env.bus.num_clients(), 0);

    let sync = &call(server, "broadcast_tx_sync", &tx("two"))["result"];
    assert_eq!(sync["code"], 0);
    let again = &call(server, "broadcast_tx_sync", &tx("two"))["error"];
    assert_eq!(again["data"], "tx already exists in cache");
    let status = &call(server, "status", &json!({}))["result"];
    assert_eq!(status["validator_info"]["voting_power"], "10");
    assert_eq!(status["sync_info"]["catching_up"], false);
    assert_eq!(status["node_info"]["other"]["tx_index"], "on");
}

/// If no block comes, `broadcast_tx_commit` gives up.
#[test]
fn does_not_wait_forever() {
    let chain = Chain::start(Index::in_memory(), |config| {
        config.commit_timeout = Duration::ZERO;
    });
    let late = &call(&chain.server, "broadcast_tx_commit", &tx("one"))["error"];
    let text = "timed out waiting for tx to be included in a block";
    assert_eq!(late["data"], text);
    assert_eq!(chain.server.env.bus.num_clients(), 0);
}

/// Subscribers get blocks, transactions, and the steps of consensus, in order.
#[test]
fn tells_subscribers() {
    let chain = Chain::start(Index::in_memory(), |config| {
        config.max_subscription_clients = 3;
    });
    let server = &chain.server;
    let mut blocks = Socket::open(server);
    let query = json!({"query": "tm.event='NewBlock'"});
    assert_eq!(blocks.call(7, "subscribe", &query)["result"], json!({}));
    let mut last = None;
    for _ in 0..5 {
        let event = blocks.value();
        assert_eq!(event["id"], 7);
        let result = &event["result"];
        assert_eq!(result["query"], query["query"]);
        assert_eq!(result["events"]["tm.event"], json!(["NewBlock"]));
        let header = &result["data"]["value"]["block"]["header"];
        let height: i64 = header["height"].as_str().unwrap().parse().unwrap();
        assert!(last.is_none_or(|last| height == last + 1));
        last = Some(height);
        // Who hears of a block can ask for it.
        let block = call(server, "block", &json!({"height": height.to_string()}));
        assert_eq!(&block["result"]["block"]["header"], header);
    }

    let mut votes = Socket::open(server);
    votes.call(1, "subscribe", &json!({"query": "tm.event='Vote'"}));
    let vote = votes.value();
    let value = &vote["result"]["data"];
    assert_eq!(value["type"], "tendermint/event/Vote");
    assert_eq!(value["value"]["Vote"]["validator_index"], 0);
    votes.call(2, "unsubscribe_all", &json!({}));
    votes.call(3, "subscribe", &json!({"query": "tm.event='NewRoundStep'"}));
    let mut steps = vec![];
    while steps.len() < 8 {
        let event = votes.value();
        if event["id"] == 3 && event["result"]["data"].is_object() {
            let step = &event["result"]["data"]["value"]["step"];
            steps.push(step.as_str().unwrap().to_owned());
        }
    }
    let one: Vec<_> = steps.iter().filter(|s| *s == "RoundStepCommit").collect();
    assert!(!one.is_empty() && one.len() < 4, "{steps:?}");

    // No others may subscribe, but these can still ask.
    let mut silent = Socket::open(server);
    silent.call(1, "subscribe", &json!({"query": "never.happens=1"}));
    let mut fourth = Socket::open(server);
    let refused = &fourth.call(1, "subscribe", &query)["error"];
    assert_eq!(refused["data"], "max_subscription_clients 3 reached");
    assert_eq!(fourth.call(2, "health", &json!({}))["result"], json!({}));
    drop(silent);
    let deadline = Instant::now() + Duration::from_secs(20);
    while fourth.call(3, "subscribe", &query)["result"] != json!({}) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A client that does not read loses its subscription, and others lose nothing.
#[test]
fn drops_slow_clients() {
    let chain = Chain::start(Index::in_memory(), |config| config.event_buffer = 1);
    let bus = &chain.server.env.bus;
    let mut slow = Socket::open(&chain.server);
    slow.call(1, "subscribe", &json!({"query": "a.b='1'"}));
    // More at once than the buffer has room for.
    let deadline = Instant::now() + Duration::from_secs(20);
    while bus.num_clients() == 1 {
        assert!(Instant::now() < deadline);
        for _ in 0..100 {
            bus.publish_tx(ctypes::proto::abci::TxResult {
                result: Some(ctypes::proto::abci::ExecTxResult {
                    events: vec![event("a", "b", "1")],
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
    }
    let error = loop {
        let message = slow.value();
        if message.get("error").is_some() {
            break message;
        }
    };
    assert_eq!(error["id"], 1);
    assert_eq!(
        error["error"]["data"],
        "subscription was canceled (reason: internal subscription event buffer is out of \
         capacity)"
    );
    assert_eq!(slow.call(2, "health", &json!({}))["result"], json!({}));
}

/// Requests that are too large or incomplete are refused, and connections that are too
/// many wait.
#[test]
fn has_limits() {
    let chain = Chain::start(Index::in_memory(), |config| {
        config.max_body = 1000;
        config.max_connections = 2;
        config.read_timeout = Duration::from_millis(300);
    });
    let server = &chain.server;
    let large = send(server, "POST", "/", false, &"x".repeat(1001));
    assert_eq!(large.status, 400);
    assert!(large.body.contains("http: request body too large"));
    assert_eq!(send(server, "GET", "/health", false, "").status, 200);

    let mut socket = Socket::open(server);
    let mut halted = TcpStream::connect(server.address()).unwrap();
    halted.write_all(b"GET /health HT").unwrap();
    // Waits until the server gives up on the other one.
    let start = Instant::now();
    assert_eq!(send(server, "GET", "/health", false, "").status, 200);
    assert!(start.elapsed() > Duration::from_millis(100));
    // A WebSocket connection has more time, but its messages also have a limit.
    assert_eq!(socket.call(1, "health", &json!({}))["result"], json!({}));
    socket.send(&"x".repeat(1001));
    assert_eq!(socket.receive(), None);
}

/// A browser gets the list of routes.
#[test]
fn lists_routes() {
    let mut names: Vec<_> = crate::routes::ROUTES.iter().map(|r| r.name).collect();
    assert!(names.is_sorted());
    names.dedup();
    assert_eq!(names.len(), crate::routes::ROUTES.len());
}
