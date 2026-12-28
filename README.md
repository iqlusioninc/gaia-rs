# gaia-rs

A Rust implementation of the Cosmos Hub, built on the crates of
[celestia-rs](https://github.com/celestiaorg/celestia-rs).

**Status: early.** Today this verifies blocks read from an untrusted RPC server,
restores the Hub's state from a snapshot, and executes blocks with the more
common transactions, including calls of CosmWasm contracts. It does **not**
join the P2P network by itself, or validate. Do not use it to secure funds.

## What works

- **`follow`** verifies every block after a trusted header: the validator
  signatures, that the block encodes to the part set they signed, and the
  roots of its transactions, last commit, evidence, transaction results and
  consensus params. The [shared verifier](https://github.com/iqlusioninc/cosmos-sdk-rs/tree/f53d5e24e9901ade4e0f44c5f8cc98c5d9f8c9e8/crates/comet)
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
- **`serve`** executes the blocks of a CometBFT v0.38 node, which gets them from
  the P2P network, after a restored state. It checks the transactions that
  the node takes, and answers queries of the state, other than simulations. An
  empty node can get its state from others (state sync). It selects the
  transactions of blocks to propose as Gaia does. Do not validate with it: that
  is not tested.
- **`gaia_verify::state::get`** reads one key with a proof that it is present
  or absent. The [shared query reader](https://github.com/iqlusioninc/cosmos-sdk-rs/tree/f53d5e24e9901ade4e0f44c5f8cc98c5d9f8c9e8/crates/query)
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

To restore a state, first write a snapshot that a Go node has to a directory:

```sh
gaiad snapshots list
gaiad snapshots dump <height> 3 --output snapshot.tar.gz
mkdir snapshot && tar -xzf snapshot.tar.gz -C snapshot
target/release/gaia-rs restore --rpc <url> --trust-height <height> \
  --trust-hash <header hash> --snapshot snapshot --state state
```

Then execute the blocks after it. This changes the state:

```sh
target/release/gaia-rs replay --rpc <url> --trust-height <height> \
  --trust-hash <header hash> --state state --blocks 100
```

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
gaia-rs does not take snapshots of later states.

Keep a copy of the state. CometBFT only finds that an app hash is wrong with the
next block, when the state is already saved.

The RPC server must still have the snapshot's height, and the height must be
less than 14 days old. Building needs `libclang` (for RocksDB).

HTTPS requests use the system `curl`. The local clock must be right to within
10 seconds (`--max-clock-drift-secs`).

For rate-limited archives, `--rpc-interval-ms 1500` spaces header and
proof requests by at least 1.5 seconds. This option applies to `follow`,
`stores`, `restore` and `replay`. The default is zero.

## Test

```sh
cargo test
```

The tests replay recorded mainnet answers and restore small generated
snapshots, both intact and tampered with. `scripts/record-fixture.py` makes a
new recording.

## License

[Apache 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option. The
celestia-rs crates are used as dependencies under the same terms.
