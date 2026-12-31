# gaia-rs

An experimental Rust implementation of [Gaia v29](https://github.com/cosmos/gaia/tree/v29.2.1)
for the Cosmos Hub (`cosmoshub-4`). It can verify blocks from an untrusted
RPC server, restore a Hub snapshot, execute transactions and run a node
with the [CometBFT implementation](https://github.com/iqlusioninc/cosmos-sdk-rs#running-a-cometbft-node)
shared with [osmosis-rs](https://github.com/iqlusioninc/osmosis-rs).

**Use disposable keys on isolated test networks only.** Mainnet replay
covers a specific range of v29 history. Validator testing uses a local
fork of Hub state. Keep production validator keys and funds off these nodes.

## What works

| Mode | What it does |
| --- | --- |
| `follow`, `stores` | Verify consecutive blocks or prove all 25 store roots and rebuild the app hash without a local database. |
| `restore`, `replay` | Import a format-3 snapshot and execute finalized blocks. Save each block only after its signed successor confirms the app hash and transaction results. |
| `sync` | Run the Rust node from restored state. Fetch blocks over RPC or CometBFT P2P, persist them and recover after a restart. |
| `start` | Join a test network whose genesis matches an existing state. Optionally sign with a test validator key. |
| `serve` | Run the Gaia application behind an external CometBFT v0.38 node over ABCI. This mode has been tested as a follower. |

### What we have verified

- **Hub replay.** Rust reproduced the app hashes for **137,390 blocks**
  from 34,394,001 through 34,531,390. The range includes staking, governance,
  IBC, CosmWasm and token factory transactions. [The roadmap](docs/roadmap.md)
  records which paths ran on mainnet data, which have fixture coverage and
  which remain unsupported. Replay stops at an unsupported block or mismatch.
- **Node recovery.** The Rust node executed 321 Hub blocks through 12 forced
  restarts. In a separate ABCI run, CometBFT v0.38.27 accepted the application
  hashes for 300 Hub blocks.
- **Mixed validators.** Two Rust nodes and two Go `gaiad` v29.2.1 nodes
  agreed on **369 blocks and 537 transactions** in one extended local run.
  Each transaction appeared once, including five with expected failure codes.
  All four validators proposed blocks. The network stopped committing with
  two validators offline, resumed when a third returned, and all four signed
  again after recovery. [Run the test](#mixed-validator-test).

## Use

From the repository root, use Rustup with the [pinned toolchain](rust-toolchain.toml).
The recorded verifier tests need no live RPC server, snapshot or signing key.

```sh
cargo test --locked -p gaia-verify --test recorded
```

Building the full CLI requires a C++ compiler and libclang for RocksDB.
HTTPS requests use the system `curl`.

```sh
cargo build --release --locked -p gaia-rs
./target/release/gaia-rs --help
```

### Verify blocks and state

Set `HEIGHT` to a recent Hub height H and `HASH` to its 32-byte header
hash in hex, obtained independently of the RPC server. The default trust
period is 14 days, shorter than the Hub's 21-day unbonding period. The
default clock drift allowance is 10 seconds (`--max-clock-drift-secs`).

```sh
gaia_at_checkpoint() {
  ./target/release/gaia-rs "$@" \
    --rpc "${HUB_RPC:-https://cosmos-rpc.publicnode.com}" \
    --trust-height "${HEIGHT:?set HEIGHT}" --trust-hash "${HASH:?set HASH}"
}

gaia_at_checkpoint follow --blocks 2
gaia_at_checkpoint stores
```

`follow` verifies validator signatures, block parts and the commitments to
transactions, the last commit, evidence, results and consensus parameters.
Omit `--blocks` to keep following the tip. `stores` needs historical proofs
at H and the signed header at H + 1, which commits to the state at H.
For rate-limited archives, add `--rpc-interval-ms 1500` to any
`gaia_at_checkpoint` invocation to space requests by at least 1.5 seconds.

### Restore and replay

Choose a `gaiad` snapshot at H. Use the same `HEIGHT` and `HASH` as above
and a new directory for the restored state.

```sh
gaiad snapshots list
gaiad snapshots dump "$HEIGHT" 3 --output snapshot.tar.gz
gaia_at_checkpoint restore --snapshot snapshot.tar.gz --state hub-state
```

An unpacked dump also works. For an archive, allow temporary space beside
the output for its numbered chunks. Restore stages the import privately on
Linux, macOS and Android. It checks chunk hashes, verifies the Wasm files
against their on-chain checksums and compares the app hash of all 25
stores with the verified header before publishing the database.

Choose either replay or sync for a fresh restore. Both advance the database.
Keep a copy if you want to try both.

```sh
gaia_at_checkpoint replay --state hub-state --blocks 100
```

To replay H + 1 through H + 100, the RPC server must retain blocks through
H + 101. Replay recomputes the results that `follow` verifies. It reports
event differences separately because headers do not commit to events.
Before another run, set `HEIGHT` to the last committed height and `HASH`
to its header hash.

### Run the Rust node

On first startup, `sync` needs a checkpoint at the height of the restored
state. It records blocks and consensus state in `hub-state/node`. On restart
it uses the saved validator set. It executes and saves a block before
the next header confirms its app hash.

```sh
gaia_at_checkpoint sync --state hub-state --blocks 100
```

For P2P sync, set `PEER` to a CometBFT peer address in `id@host:26656`
form. The node uses the RPC source to bootstrap and fetches blocks from
peers. The optional local RPC server requires P2P mode.

```sh
gaia_at_checkpoint sync --state hub-state --peer "${PEER:?set PEER}" --rpc-listen 127.0.0.1:26657
```

Repeat `--peer` for persistent peers. Add `--discover` or use `--seed` to
find more. The node remembers them in `node/addrbook.json`. Use `--listen`
to accept inbound P2P connections and serve blocks. Peers exchange votes,
transactions and evidence.

From another terminal, clients can query state and blocks, submit
transactions and subscribe to events. Transaction search covers blocks
executed with RPC indexing enabled. Keep RPC private. It has no TLS,
CORS, gRPC or genesis document.

```sh
gaiad query bank total-supply --node tcp://127.0.0.1:26657
curl -G http://127.0.0.1:26657/tx_search --data-urlencode 'query="tx.height>34394000"'
```

### Run behind Go CometBFT

`serve` exposes a separate ABCI socket. Keep it on loopback because
anyone who can reach it can change the application state.

For an existing restore, use a CometBFT home without blocks. In
`config.toml` set `rpc_servers`, `trust_height` and `trust_hash` under
`[statesync]`, leave state sync disabled and set `type = "nop"` under
`[mempool]`. Set `HEIGHT` to the restored height and `NODE_HOME` to that
CometBFT home. Bootstrap once, then start the application.

```sh
gaiad comet bootstrap-state --height "${HEIGHT:?set HEIGHT}" --home "${NODE_HOME:?set NODE_HOME}"
./target/release/gaia-rs serve --state hub-state
```

In another terminal with the same `NODE_HOME`, start the follower.

```sh
cometbft node --home "${NODE_HOME:?set NODE_HOME}" --proxy_app tcp://127.0.0.1:26658
```

For peer state sync, skip restore and bootstrap, enable `[statesync]`
and point `serve --state` at an empty directory. Go CometBFT handles
peer state sync. The Rust application checks the incoming snapshot and
can supply it to other nodes. Add `--snapshot-interval 1000` to create
a snapshot every 1,000 blocks and keep the latest two by default
(`--snapshot-keep-recent`). An interrupted installation can reuse a
published dump after rechecking the same offer against the trusted app
hash. A different offer at that height cannot replace the dump.

## Test

```sh
cargo test --locked --workspace
```

The suite uses [recorded Hub responses](crates/gaia-verify/tests/recorded.rs)
and generated snapshots, including tampered inputs.
[record-fixture.py](scripts/record-fixture.py) captures a new recording.

### Mixed validator test

`start` runs the Rust node on a disposable fork. The genesis file must give
the existing state's app hash and the next height as `initial_height`.
Signing requires both `--validator-key` and `--validator-state`. Never
share a signing key between running nodes.

The [network harness](crates/gaia-rs/testdata/network.sh) needs `gaiad`
v29.2.1, [forkhub](crates/gaia-rs/testdata/forkhub.go) on `PATH`, Bash,
Python 3 and the prepared directory described in the script. **Use copies.**
`forkhub` modifies the Go home, and the [change example](crates/gaia-state/examples/change.rs)
applies the corresponding writes to the Rust state. Set `FORK_DIR` to that
directory and `FIRST_HEIGHT` to `initial_height` in `nodes/genesis.json`.

```sh
crates/gaia-rs/testdata/network.sh gaiad ./target/release/gaia-rs \
  "${FORK_DIR:?set FORK_DIR}" "${FIRST_HEIGHT:?set FIRST_HEIGHT}" --soak
```

The harness restarts one node of each implementation, tests loss and
recovery of quorum, then submits a transfer through the last node to
rejoin. It [compares every block and result](crates/gaia-rs/testdata/compare.py).
Omit `--soak` for 40 bank transfers in place of 512 paced transfers.

## Shared components

The [Gaia adapter](crates/gaia-rs/src/gaia.rs) connects the Hub application
to [cosmos-sdk-rs](https://github.com/iqlusioninc/cosmos-sdk-rs), which
supplies CometBFT consensus, execution, networking and RPC. Gaia owns
the module wiring, hooks and transaction handling. The workspace pins
a [celestia-rs integration revision](docs/roadmap.md#shared-sdk-and-keeper-dependencies)
for the keepers and uses [go-compat-rs](https://github.com/iqlusioninc/go-compat-rs)
for Go parsing rules in IBC packets, callback gas limits and Wasm URLs.

[`gaia_state::MODULES`](crates/gaia-state/src/lib.rs) selects Cosmos SDK
v0.53.9, IBC-Go v10.7.0, packet forwarding v10.6.0, x/evidence v0.2.0,
wasmd v0.60.11 and token factory v0.53.5. The shared snapshot importer and
application use the same profile. For a single proven read,
[`gaia_verify::state::get`](crates/gaia-verify/src/state.rs) checks presence
or absence against the supplied app hash without opening a database.

## License

[Apache 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option. The
celestia-rs crates are used as dependencies under the same terms.
