# Protobuf definitions

Unchanged copies, other than `interchain_security`. `build.rs` compiles the messages that Celestia does not
have, or has with other fields. `gaia.binpb` has the descriptors of all of Gaia's messages, for amino JSON
and textual signatures; `testdata/descriptors_test.go` writes it.

| Directory | From | License |
|---|---|---|
| `cosmwasm` | [wasmd](https://github.com/CosmWasm/wasmd) v0.60.11 | Apache-2.0 |
| `gaia` | [Gaia](https://github.com/cosmos/gaia) v29.2.1 | Apache-2.0 |
| `osmosis` | [tokenfactory](https://github.com/cosmos/tokenfactory) v0.53.5 | No license file. It is a fork of [Osmosis](https://github.com/osmosis-labs/osmosis)'s module, which is Apache-2.0 |
| `cosmos`, `amino` | [Cosmos SDK](https://github.com/cosmos/cosmos-sdk) v0.53.9 | Apache-2.0 |
| `cosmos_proto` | [cosmos-proto](https://github.com/cosmos/cosmos-proto) | Apache-2.0 |
| `gogoproto` | [gogoproto](https://github.com/cosmos/gogoproto) | BSD-3-Clause, in the file |
| `tendermint` | [CometBFT](https://github.com/cometbft/cometbft) v0.38.27 | Apache-2.0 |
| `interchain_security` | Written from what [Gaia](https://github.com/cosmos/gaia) v29.2.1 has in `x/legacy/ics` | Apache-2.0 |
| `ibc` | [ibc-go](https://github.com/cosmos/ibc-go) v10.7.0 | MIT |
| `feemarket` | [feemarket](https://github.com/skip-mev/feemarket) 1831f9c724d1 | Apache-2.0 |
