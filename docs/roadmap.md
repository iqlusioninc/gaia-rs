# Roadmap

The method comes from celestia-rs: the Go binary is the reference. Each stage
is done when Rust and Go agree on real blocks, not when the code is written.

The target is Gaia v29 state onward: cosmos-sdk v0.53, CometBFT v0.38, ibc-go
v10. Replaying older history would need every earlier version of each module,
including the removed provider module, and is not planned.

## 1. Verifying follower (done)

Blocks, commits and state proofs checked against mainnet over RPC.

## 2. State machine

Runs behind Go CometBFT over the ABCI socket, and replays mainnet blocks from
a v29 snapshot. **Done when** app hashes and transaction results match over a
long range of blocks. This decides whether the later stages are worth doing.

It can run behind CometBFT (`gaia-rs serve`), but only to follow the chain. A
CometBFT v0.38.27 node gave it blocks 34394001 to 34394300, which it had from
another node, and accepted every app hash. It also checks transactions for the
mempool and simulates them, and answers the queries of all modules. A node can
get its state from the snapshot of another one, and make snapshots of its own.
It selects the transactions of a proposal as Gaia does, but no validator has run
with it.

1. Restore a Gaia state-sync snapshot and match the app hash. **Done**
   (`gaia-state`).
2. Execute empty blocks: `BeginBlock` and `EndBlock` of mint, distribution,
   slashing, staking, ratelimit, authz, liquid, gov, feegrant and feemarket.
   **Done** (`gaia-app`): blocks 34394001 to 34394007 give mainnet's app hashes
   and events. No quota reset, slash, passed proposal or validator set change
   occurs in them.
3. Execute transactions, one module at a time. **Started** (`gaia-app`): the
   ante and post handlers, and the messages listed in `router.rs`. Blocks
   34394008 to 34531390 give mainnet's app hashes, gas, results and events.
   Among their transactions are sends, delegations, reward withdrawals, authz,
   fee grants, IBC client updates (two of them of a client in CosmWasm),
   transfers received, sent, forwarded and acknowledged, contracts stored,
   instantiated and called, a packet that a contract receives, tokenfactory
   mints and burns by contracts, a denom that a contract creates, describes
   and gives to another admin, a contract that is migrated, a grant for calls
   of contracts, a validator that is edited, a contract that is called back
   about its transfer, a transfer over IBC v2 and its refund after a timeout,
   a transfer that is refunded after a timeout, an interchain account that is
   registered, an inscription, governance votes, a delegation that becomes
   tokenized shares and shares that become one again, and a withdrawal and
   transfers of such shares' rewards. Validators are slashed in two, one is
   unjailed, contracts are created at predictable addresses, and a proposal
   passes that changes x/wasm's parameters.
   No IBC handshake is in these blocks. The tests repeat nine messages of
   earlier handshakes, with mainnet's proofs, and compare their events. Those
   are of light clients, connections, and the channels of transfers and
   interchain accounts. Asking for a connection, closing a channel first
   and `MsgTimeoutOnClose` have only unit tests.
   Nor is a packet of an interchain account in these blocks. The tests repeat
   one that mainnet received over an ordered channel, and one that it sent and
   its acknowledgement. Timeouts on ordered channels have only unit tests.
   No client is upgraded, recovered or frozen in them either. The tests compare
   257 messages for clients of a made-up chain with what Gaia v29.2.1 did.
   A proof that fails gives Go's error code, but describes the error in other
   words. A failed proposal would store them.
   Nor do these blocks have many packets that cannot be forwarded. The tests
   compare the answers to 698 with those of Gaia v29.2.1.
   They do the same with 368 messages that name accounts of modules, or have
   rewards that cannot go where their owner wants.
   And with 432 that create accounts whose tokens are released over time, or
   use such accounts. Celestia changed one of the three messages for these, and
   disabled the others.
   And with 496 messages of the Cosmos SDK that the shared crates handle: those
   of bank, staking, slashing, distribution, mint, gov, authz, feegrant, upgrade
   and evidence.
   And with 242 messages that connect clients for IBC v2, schedule upgrades of
   this chain with its IBC clients, or set the parameters of the fee market.
   And with 1,314 messages that send, receive, acknowledge or time out packets of
   IBC v2, or transfer tokens over it, with their data in each of its three
   encodings. Their proofs are for a Tendermint client of a made-up chain.
   Contracts that are called back about these transfers have only unit tests,
   other than the transfer and the timeout above.
   And with 299 messages that store or remove the code of light clients in
   CosmWasm, create clients, or move one to other code. They have the Hub's
   light client for Ethereum, and contracts that do what they may not.
   And with 896 messages about connections, channels and packets through light
   clients in CosmWasm and through the chain's connection to itself. Contracts
   that accept every proof stand in for real light clients there, and record what
   they are asked. Most cases are states or messages that do not fit.
   And with 455 messages about upgrading such clients, and about replacing one
   that is frozen or expired. The contracts there are also stand-ins.
   And with 3,782 messages with a query by an interchain account, of all 49 that
   Gaia allows. For these the test also compares the answers, and the gas of those
   that fail without a panic.
   And with about 1,600 queries that a contract makes, of every kind that Gaia
   answers or refuses, also with wrong types or names or in broken JSON, and with
   388 queries of a light client.
   And with 2,451 queries from outside, of the modules that Celestia does not have
   or has in other versions.
   And with about 1,700 responses of contracts, most of them with JSON that
   cosmwasm-std would not write, and every registered message sent by a contract.
   One contract opens more iterators than wasmvm lets it.
   And with 600 updates of the fee market at the end of a block, some of which
   make Gaia halt.
   And with 200 states before an upgrade or after one. Another test repeats
   mainnet's last upgrade, to v29.1.0 in block 33935300, and compares all that
   x/upgrade stored.
   About 110 of the responses are for channels and packets.
   And with about 400 messages for light clients in CosmWasm that answer in
   unusual JSON or break what they store.
   And with grants for storing code and with contract messages among others in a
   `MsgExec`.
   And with contracts that are called back about packets of their interchain
   accounts.
   And with packets for this chain's interchain accounts, also ones that cannot be
   read.
   And with transfers that have unusual data or run out of gas on arrival.
   And with contracts that have unusual labels, or whose address already has an
   account.
   And with edits of validators whose fields are empty or there twice.
   And with evidence against validators that signed two blocks. No block that was
   replayed has any.
   And with messages in JSON for this chain's interchain accounts. No channel on
   mainnet used JSON at height 34394000.
   And with the names, fields and interfaces of all 330 types that Gaia
   registers.
   And with 3,073 transactions, of every type and also changed at random: whether
   they can be read, what their messages are then, `ValidateBasic`, who has to
   sign them, and what amino JSON and `SIGN_MODE_TEXTUAL` signatures are for.
   And with 950 signed transactions, with their fees, sequences, timeouts, memos,
   and keys of each kind, also several in one: their results and gas, and the
   accounts afterwards. Among them are 300 with the fee market off, or with
   random settings of it.
   And with messages inside others that Celestia does not know, among them those of
   the removed interchain security module and old kinds of proposals.
   And with 10,053 URLs and names of Docker images, which can say how a contract was
   built: whether they are valid, and the error if not.
   Most messages that succeed there are also tried with less gas than they take.
   The other listed messages are not checked against mainnet's app hashes yet.
   Nor are x/wasm's messages other than those above, the other messages that
   only governance can send, calls that a grant with a limit on funds allows,
   transfers that return a token to its chain, packets that contracts send or
   acknowledge later, coins that they burn, and tokenfactory's JSON messages
   other than minting and burning.
   Anything else stops the block:
   - Upgrades to versions after v29. As with Gaia, a new release has to take over
     at that height. So far, gaia-rs has no code to migrate a module or add one.
   - A window of the fee market of more than 2^32 blocks. Go then needs over
     32 GiB of memory, and crashes without it.
   - Transactions for which Go panics while it reads them. None is known.

| Modules | Starting point |
|---|---|
| auth, bank, staking, distribution, slashing, mint, gov, evidence, authz, feegrant, params, upgrade, consensus | Shared keepers with SDK v0.53.9 rules from cosmos-sdk-rs and Gaia's own module wiring |
| ibc, transfer, icahost, packet forwarding | Gaia's IBC-Go v10.7.0 host with shared light client and commitment checks, plus packet forwarding v10.6.0 |
| icacontroller, ratelimit, 08-wasm | New, started |
| feemarket, liquid, tokenfactory, Gaia's own ante, gov and bank changes | New |
| wasm | New, around the CosmWasm VM, which is already Rust. wasmd's gas accounting and keeper must match Go exactly |

## 3. Full node, then validator

celestia-rs ports Celestia's CometBFT fork. Known differences to handle:

- Block parts: Celestia uses its own propagation reactor and has the standard
  gossip off by default.
- `Data` has an extra `hash` and `square_size`. Validating a block with
  celestia-rs's `ctypes` sets `Data.hash`, which then changes the block's
  encoding. `gaia-verify` works around this.
- Celestia's mempool protocol and app-driven timeouts are not CometBFT's.

`cosmos-sdk-comet-consensus` replaces the Go process in these steps:

1. The round state machine of CometBFT v0.38.27, without I/O. **Done**: with
   random messages, many of them wrong, it gets the states, votes, timeouts, log
   entries and halts of Go's. Vote extensions, which the Hub does not enable, are
   refused.
2. The write-ahead log, recovery after a crash, and a signer that never signs
   conflicting votes. **Done**: the log and the signer's file have CometBFT's
   formats, and recovery is compared with what CometBFT does after 71 recorded
   crashes. In a second test, four validators crash at random points of what they
   do.
3. Validating, making, storing and executing blocks with `gaia-app`, and evidence.
   **Done** (`cosmos-sdk-comet-execution`): on recorded random chains it accepts and refuses
   the blocks that CometBFT v0.38.27 does, and makes the same ones, with the same
   requests to the application, states and databases. A crash at any write leaves
   nothing that it cannot continue from. `gaia-rs sync` executed the Hub's blocks
   34394001 to 34394321 this way, and was killed 12 times meanwhile. From the
   transactions of the Hub's blocks 34394001 to 34394300, it makes blocks with the
   same hashes.
4. The reactors for consensus, the mempool, evidence, block sync and state sync,
   on the network stack of celestia-rs. All but state sync are
   there (`cosmos-sdk-comet-network`). On one machine, a CometBFT v0.38.27 node
   gave `gaia-rs sync` 200 of the Hub's blocks, and another one got them from
   it. Two CometBFT nodes and two of `cosmos-sdk-comet-network`, with a small application,
   agree on blocks while any one of them is killed and restarted, and
   transactions that users send to one of them get into one block each, except the
   last ones that a killed node had. In such a network, nodes that only know one
   other find the rest, evidence passes from each kind to the other, and blocks get
   it when a validator's key is used twice. With 400 recorded series of random
   transactions and blocks, the mempool does what CometBFT's does. The RPC server
   (`cosmos-sdk-comet-rpc`) answers 964 recorded requests and 38 WebSocket messages as CometBFT
   does, byte for byte. With 200 of the Hub's blocks, it also sent the same events to
   subscribers. It has no TLS, CORS, gRPC or unsafe routes.
5. A node that follows mainnet, and test networks together with Go nodes.
   **Started**: a network of two `gaiad` validators and two of gaia-rs goes on from the
   Hub's state at 34394000 (`crates/gaia-rs/testdata/network.sh`). All got the same
   blocks and results, with transactions of 14 kinds, while one of each kind was killed.
   This found two differences that the Hub's blocks do not show: what happens to fees
   in a block without votes, and to more than 200 grants that expire at once.

A validator comes last, with small stake, after long mixed Go and Rust test
networks.

## Shared SDK and keeper dependencies

`gaia-state::MODULES` selects the effective Go releases for state import
and execution. The [shared SDK](https://github.com/iqlusioninc/cosmos-sdk-rs)
implements their common rules, including governance, store keys, signing,
vesting, and classic IBC. For example, light client and upgrade checks
pass the IBC host selected by this profile to each proof call.

The workspace pins the keeper crates to the
[Gaia integration branch](https://github.com/zmanian/celestia-rs/pull/56).
Upstream supports configurable address prefixes in
[celestia-rs#1135](https://github.com/celestiaorg/celestia-rs/pull/1135)
and message registration and legacy bank records in
[celestia-rs#1161](https://github.com/celestiaorg/celestia-rs/pull/1161).

The integration branch still provides Gaia's registry replacement,
module accounts, authorization dispatch and SDK-specific query behavior.
`configure_shared_crates` installs the registry and account settings and
selects the fixed SDK release through `sdk::version::set_sdk_source`.
These settings apply to the whole process. The Hub supplies its own
staking hooks, message router and IBC store reads.
