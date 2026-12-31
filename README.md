# gaia-rs

A Rust implementation of the Cosmos Hub, built on the crates of
[celestia-rs](https://github.com/celestiaorg/celestia-rs) and
[cosmos-sdk-rs](https://github.com/iqlusioninc/cosmos-sdk-rs). Gaia v29
selects the upstream SDK v0.53.9 for store keys, vote accounting, signatures
and query rules. It also selects IBC-Go v10.7.0, wasmd v0.60.11,
x/evidence v0.2.0 and Cosmos tokenfactory v0.53.5. The shared keepers
register IBC vouchers, validate bank metadata and apply token authority
changes. The app supplies Hub-specific hooks and module wiring.
Gaia uses [go-compat-rs](https://github.com/iqlusioninc/go-compat-rs)
to read protobuf lengths in IBC packets, parse callback gas limits,
validate hexadecimal calldata and check path escapes in Wasm source URLs.

The state importer selects the same SDK version. The shared
`cosmos-sdk-restore` adapter imports format-3 dumps into IAVL. It
uses `cosmos-sdk-snapshots` to stage each restore privately and checks
the mounted stores, Wasm files and persisted roots before publishing
the restored directory on Linux, macOS and Android. The same adapter
pins a committed height during snapshot creation and verifies the Wasm
files before publishing a dump. Its state-sync receiver checks chunk
indices and checksums in a private directory for each offer. Gaia selects
heights, controls database installation and handles retention and peer
discovery. An empty node that stopped between publishing a dump and
installing its database can accept the identical offer again. It checks
the incoming chunks and restores the published files against the trusted
app hash. A different offer at that height cannot displace the dump.

**Experimental.** The node verifies blocks from untrusted RPC servers,
restores Hub snapshots and executes common transactions, including CosmWasm
calls. It can discover peers and participate in isolated Hub test networks.
Do not use it to secure funds.

## What works

- **`follow`** verifies every block after a trusted header: the validator
  signatures, that the block encodes to the part set they signed, and the
  roots of its transactions, last commit, evidence, transaction results and
  consensus params. The [shared verifier](https://github.com/iqlusioninc/cosmos-sdk-rs/tree/32a6cf2df9df931e3c89e5b81888a8eeef292332/crates/comet)
  receives Gaia's chain ID, 21-day unbonding period and local trust
  settings. The Hub default trusts a header for 14 days.
- **`stores`** proves the root of each of Gaia v29's 25 stores and rebuilds the
  app hash from them.
- **`restore`** imports a cosmos-sdk state-sync snapshot, including the
  CosmWasm code, into a local database. It keeps the state only if its app hash
  is the one in a verified header.
- **`replay`** executes the blocks after a restored state and saves each one
  only if the next header has its app hash and transaction results. It stops at
  the first block that needs something not implemented.
- **`sync`** executes new blocks after a restored state as a node does, without
  CometBFT: it checks each one against its own state of the chain, stores it, and
  continues after a crash. The blocks come from an RPC server, or from CometBFT
  v0.38 nodes over their P2P network. It also gives its blocks to other nodes, and
  can answer clients as the RPC server of CometBFT does.
- **`serve`** executes the blocks of a CometBFT v0.38 node, which gets them from
  the P2P network, after a restored state. It checks the transactions that
  the node takes, and answers queries of the state. An
  empty node can get its state from others (state sync). It selects the
  transactions of blocks to propose as Gaia does. Do not validate with it: that
  is not tested.
- **`gaia_verify::state::get`** reads one key with a proof that it is present
  or absent. The [shared query reader](https://github.com/iqlusioninc/cosmos-sdk-rs/tree/32a6cf2df9df931e3c89e5b81888a8eeef292332/crates/query)
  checks the response height and key, the IAVL operation and the multistore
  commitment. Gaia selects the complete store list and verifies the signed header.
  The verifier rebuilds the app hash from those roots without mounting
  IAVL trees or opening an application database.

`follow` checks transaction results against what the validators signed;
`replay` recomputes them. See the [roadmap](docs/roadmap.md) for what is missing.

## Use

Take the trusted hash from a source other than the RPC server you follow.

```sh
cargo build --release
target/release/gaia-rs follow --rpc https://cosmos-rpc.publicnode.com \
  --trust-height <height> --trust-hash <header hash> --blocks 100
target/release/gaia-rs stores --rpc https://cosmos-rpc.publicnode.com \
  --trust-height <recent height> --trust-hash <header hash>
```

Pass a Go node's snapshot archive directly to the restore command.

```sh
gaiad snapshots list
gaiad snapshots dump <height> 3 --output snapshot.tar.gz
target/release/gaia-rs restore --rpc <url> --trust-height <height> \
  --trust-hash <header hash> --snapshot snapshot.tar.gz --state state
```

An unpacked directory also works. For archive input, allow disk space
beside the new state for the numbered chunks. Restore removes the temporary
chunks after checking the snapshot.

Replay the following blocks to advance the database.

```sh
target/release/gaia-rs replay --rpc <url> --trust-height <height> \
  --trust-hash <header hash> --state state --blocks 100
```

`sync` takes the same arguments. It also stores the blocks, in `node` in the directory
of the state, and executes a block before the next header confirms its app hash. To get
the blocks from other nodes, name some with `--peer`, to stay connected with them, or
with `--seed`, to ask them for others. Once it has them all, it follows the validators
as they agree on new ones, and passes on transactions and evidence against validators.
With `--listen`, other nodes can connect and get blocks from it:

```sh
target/release/gaia-rs sync --rpc <url> --trust-height <height> \
  --trust-hash <header hash> --state state \
  --seed <node id>@<host>:26656 --listen tcp://0.0.0.0:26656
```

It remembers the nodes that it found in `node/addrbook.json`. With `--peer` alone, it
does not look for others.

With `--rpc-listen 127.0.0.1:26657`, clients can ask it for blocks, transactions and
the state, submit transactions, and subscribe to events, as with a CometBFT node:

```sh
gaiad query bank total-supply --node tcp://127.0.0.1:26657
curl 'http://127.0.0.1:26657/tx_search?query="tx.height>34394000"'
```

It finds the transactions of the blocks that it executed with this option. There is no
TLS, CORS or gRPC, and no genesis document. Only let clients connect that you trust not
to overload it.

With `--validator-key` and `--validator-state` it signs as a validator. That is only
for test networks so far.

`gaia-rs start --genesis genesis.json --state state` runs a node of another network that
goes on from the Hub's state, with the same options. The genesis file has the app hash
of the state. `crates/gaia-rs/testdata/network.sh` makes such a network of two `gaiad` and
two gaia-rs validators. It restarts one validator of each kind, compares every
block and its results, and checks that all four validators proposed blocks
and each submitted transaction appears exactly once.

Or let a CometBFT node execute new blocks with it. In the home directory of a
Go node that has no blocks, set `rpc_servers`, `trust_height` and `trust_hash`
under `[statesync]` in `config.toml`, but leave it disabled, and set
`type = "nop"` under `[mempool]`. The height is that of the state:

```sh
gaiad comet bootstrap-state --height <height> --home <home>
target/release/gaia-rs serve --state state
cometbft node --home <home> --proxy_app tcp://127.0.0.1:26658
```

A node can also get its state from other nodes. Leave out the restore and
`bootstrap-state`, enable `[statesync]` instead, and start `serve` with
`--state` naming an empty directory. The node then has that snapshot for others.
With `--snapshot-interval 1000`, it also makes one of its own state every 1000
blocks and keeps the latest two (`--snapshot-keep-recent`).

Keep a copy of the state. CometBFT only finds that an app hash is wrong with the
next block, when the state is already saved.

The RPC server must still have the snapshot's height, and the height must be
less than 14 days old. Building needs `libclang` (for RocksDB).

HTTPS requests use the system `curl`. The local clock must be right to within
10 seconds (`--max-clock-drift-secs`).

For rate-limited archives, `--rpc-interval-ms 1500` spaces successive
requests by at least 1.5 seconds, including the transition from checkpoint
verification to block sync. This option applies to `follow`,
`stores`, `restore`, `replay` and `sync`. The default is zero.

## Test

```sh
cargo test
```

The tests replay recorded mainnet answers and restore small generated
snapshots, both intact and tampered with. `scripts/record-fixture.py` makes a
new recording.

Gaia uses the shared `cosmos-sdk-rs` Comet crates for consensus, execution,
networking and RPC. See the SDK's
[instructions for running a CometBFT node](https://github.com/iqlusioninc/cosmos-sdk-rs#running-a-cometbft-node)
for the mixed Go and Rust validator test. Gaia's own
`crates/gaia-rs/testdata/network.sh` test runs the Hub application on
a disposable fork. It restarts both kinds of validator, checks that two
validators cannot advance the chain and that a third restores progress,
then submits a transfer through the last validator to rejoin. It requires
all four to sign blocks after recovery. It compares every block and
result and checks that each submitted transaction appears exactly once.
Add `--soak` to pace 512 bank transfers over several minutes.
Use the test keys from `forkhub` only on this isolated network.

## License

[Apache 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option. The
celestia-rs crates are used as dependencies under the same terms.
