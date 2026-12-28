// Writes contract_clients.json, which src/wasm/light_client.rs reads: what
// Gaia does with light clients in CosmWasm that answer in unusual JSON or break
// what they store. In a checkout of Gaia v29.2.1, put this file,
// recorder_test.go, limits_test.go, client_code_test.go, contract_queries_test.go
// and contract_responses_test.go into a directory of their own below app/ and run
//
//	OUT=<path of contract_clients.json> go test -run OddClients ./app/<directory>/
package clientcode

import (
	"bytes"
	"encoding/base64"
	"fmt"
	"testing"
	"time"

	"github.com/cosmos/gogoproto/proto"
	"github.com/stretchr/testify/require"

	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"

	ibcwasm "github.com/cosmos/ibc-go/modules/light-clients/08-wasm/v10/types"
	clientv1 "github.com/cosmos/ibc-go/v10/modules/core/02-client/types"
	connection "github.com/cosmos/ibc-go/v10/modules/core/03-connection/types"
	channel "github.com/cosmos/ibc-go/v10/modules/core/04-channel/types"
	commitment "github.com/cosmos/ibc-go/v10/modules/core/23-commitment/types"
	clientexported "github.com/cosmos/ibc-go/v10/modules/core/exported"
	tm "github.com/cosmos/ibc-go/v10/modules/light-clients/07-tendermint"
)

// storedClient assembles a light client that finds its answers to queries under
// "answer" in its store, and its other responses under "response". If there is a
// "state", the client's becomes that.
func storedClient() []byte {
	const i = 0x7f
	kind := func(parameters int, results int) []byte {
		return join([]byte{0x60}, sized(bytes.Repeat([]byte{i}, parameters)), sized(bytes.Repeat([]byte{i}, results)))
	}
	body := func(code ...[]byte) []byte {
		return sized(join([]byte{1, 1, i}, join(code...), []byte{0x0b}))
	}
	// As in Contract
	allocate := sized(join([]byte{1, 1, i, 0x23, 0, 0x21, 1},
		[]byte{0x20, 1, 0x20, 1}, i32(12), []byte{0x6a, 0x36, 2, 0},
		[]byte{0x20, 1, 0x20, 0, 0x36, 2, 4},
		[]byte{0x20, 1, 0x20, 0, 0x6a}, i32(12), []byte{0x6a, 0x24, 0},
		[]byte{0x20, 1, 0x0b}))
	texts := new(Code)
	answer, response, state, client := texts.region("answer"), texts.region("response"), texts.region("state"), texts.region("clientState")
	respond := func(local byte) []byte {
		return join(state, []byte{0x10, 1, 0x22, local, 0x04, 0x40}, client, []byte{0x20, local, 0x10, 0, 0x0b}, response, []byte{0x10, 1})
	}
	host := func(name string, kind byte) []byte {
		return join(sized([]byte("env")), sized([]byte(name)), []byte{0, kind})
	}
	export := func(name string, function byte) []byte { return append(sized([]byte(name)), 0, function) }
	return join([]byte("\x00asm\x01\x00\x00\x00"),
		section(1, kind(0, 0), kind(1, 0), kind(1, 1), kind(2, 1), kind(3, 1), kind(2, 0)),
		section(2, host("db_write", 5), host("db_read", 2)),
		section(3, []byte{0}, []byte{1}, []byte{2}, []byte{4}, []byte{3}, []byte{3}),
		section(5, []byte{0, 6}),
		section(6, join([]byte{i, 1}, i32(65536), []byte{0x0b})),
		section(7, append(sized([]byte("memory")), 2, 0), export("interface_version_8", 2), export("deallocate", 3),
			export("allocate", 4), export("instantiate", 5), export("sudo", 6), export("migrate", 6), export("query", 7)),
		section(10, body(), body(), allocate, body(respond(3)), body(respond(2)), body(answer, []byte{0x10, 1})),
		section(11, texts.data...))
}

func TestOddClients(t *testing.T) {
	app, start := setup(t)
	module := func(name string) string { return authtypes.NewModuleAddress(name).String() }
	gov, user := module("gov"), module("user")
	clients := app.IBCKeeper.ClientKeeper
	r := newRecorder(t, app, start)
	nothing := func(sdk.Context) {}
	code := storedClient()
	// The same with something at the end that does nothing
	other := append(append([]byte{}, code...), 0, 2, 1, 'a')
	r.after("store", ibcwasm.NewMsgStoreCode(gov, code), nothing)
	r.after("store another", ibcwasm.NewMsgStoreCode(gov, other), nothing)
	pack := func(state proto.Message) *codectypes.Any { return must(codectypes.NewAnyWithValue(state)) }
	height := clientv1.NewHeight(1, 9)
	good := &ibcwasm.ClientState{Data: []byte("data"), Checksum: checksumOf(code), LatestHeight: height}
	consensus := &ibcwasm.ConsensusState{Data: []byte("consensus")}
	const id, substitute, link = "08-wasm-0", "08-wasm-1", "connection-0"
	proof := []byte("proof")
	message := must(clientv1.NewMsgUpdateClient(id, &ibcwasm.ClientMessage{Data: []byte("message")}, user))
	wrong := must(clientv1.NewMsgUpdateClient(id, &tm.Header{}, user))
	upgrade := must(clientv1.NewMsgUpgradeClient(id, &ibcwasm.ClientState{Data: []byte("new"), Checksum: checksumOf(code), LatestHeight: clientv1.NewHeight(2, 1)}, consensus, proof, proof, user))
	packet := channel.NewPacket([]byte("data"), 7, "transfer", "channel-0", "transfer", "channel-9", clientv1.NewHeight(1, 5), 0)
	const fine, active = `{"ok":{"messages":[],"attributes":[],"events":[],"data":null}}`, `{"status":"Active","timestamp":1}`
	ok := func(data string) string { return `{"ok":"` + base64.StdEncoding.EncodeToString([]byte(data)) + `"}` }
	with := func(name, answer, response string, state []byte, all bool) {
		name = fmt.Sprintf(" with %.300q", name)
		change := func(state []byte) func(sdk.Context) {
			return func(ctx sdk.Context) {
				for _, id := range []string{id, substitute} {
					clients.SetClientState(ctx, id, good)
					store := clients.ClientStore(ctx, id)
					store.Set([]byte("answer"), []byte(answer))
					store.Set([]byte("response"), []byte(response))
					store.Delete([]byte("state"))
					if state != nil {
						store.Set([]byte("state"), state)
					}
				}
				app.IBCKeeper.ConnectionKeeper.SetConnection(ctx, link, connection.NewConnectionEnd(connection.OPEN, id, connection.NewCounterparty("07-tendermint-5", "connection-7", commitment.NewMerklePrefix([]byte("ibc"))), connection.GetCompatibleVersions(), 0))
				app.IBCKeeper.ChannelKeeper.SetChannel(ctx, "transfer", "channel-0", channel.NewChannel(channel.OPEN, channel.UNORDERED, channel.NewCounterparty("transfer", "channel-9"), []string{link}, "ics20-1"))
				app.IBCKeeper.ChannelKeeper.SetPacketCommitment(ctx, "transfer", "channel-0", 7, channel.CommitPacket(packet))
				app.IBCKeeper.ChannelKeeper.SetChannel(ctx, "transfer", "channel-1", channel.NewChannel(channel.TRYOPEN, channel.UNORDERED, channel.NewCounterparty("transfer", "channel-8"), []string{link}, "ics20-1"))
			}
		}
		r.after("update"+name, message, change(state))
		r.after("time out"+name, channel.NewMsgTimeout(packet, 1, proof, height, user), change(state))
		if !all {
			return
		}
		r.after("confirm"+name, channel.NewMsgChannelOpenConfirm("transfer", "channel-1", proof, height, user), change(state))
		r.after("upgrade"+name, upgrade, change(state))
		r.after("migrate"+name, ibcwasm.NewMsgMigrateContract(gov, id, checksumOf(other), []byte("{}")), change(state))
		r.after("create"+name, &clientv1.MsgCreateClient{ClientState: pack(good), ConsensusState: pack(consensus), Signer: user}, func(ctx sdk.Context) {
			change(state)(ctx)
			clients.SetNextClientSequence(ctx, 1)
		})
		r.after("update with a header"+name, wrong, change(state))
	}
	with("nothing unusual", ok(active), fine, nil, true)

	// Messages for clients of another type
	const other7 = "07-tendermint-7"
	seven := func(ctx sdk.Context) {
		at := clientv1.NewHeight(1, 50)
		clients.SetClientState(ctx, other7, tm.NewClientState("other-1", tm.DefaultTrustLevel, 14*24*time.Hour, 21*24*time.Hour, time.Minute, at, commitment.GetSDKSpecs(), nil))
		clients.SetClientConsensusState(ctx, other7, at, tm.NewConsensusState(start.BlockTime().Add(-time.Hour), commitment.NewMerkleRoot(bytes.Repeat([]byte{1}, 32)), bytes.Repeat([]byte{2}, 32)))
	}
	for name, message := range []clientexported.ClientMessage{&tm.Header{}, &tm.Misbehaviour{ClientId: id}, &ibcwasm.ClientMessage{Data: []byte("message")}} {
		for _, id := range []string{id, other7, "07-tendermint-8", "08-wasm-8", "09-localhost", "06-solomachine-0"} {
			message := pack(message.(proto.Message))
			r.after(fmt.Sprintf("message %d for %s", name, id), &clientv1.MsgUpdateClient{ClientId: id, ClientMessage: message, Signer: user}, seven)
			r.after(fmt.Sprintf("misbehaviour %d of %s", name, id), &clientv1.MsgSubmitMisbehaviour{ClientId: id, Misbehaviour: message, Signer: user}, nothing) //nolint:staticcheck
		}
	}

	// Answers to queries
	for _, answer := range []string{
		``, `{`, `null`, `{}`, `[]`, `5`, `{"ok":null}`, `{"ok":""}`, `{"ok":5}`, `{"ok":"*"}`, `{"ok":[123,125]}`, `{"ok":[]}`, `{"error":"no"}`, `{"error":""}`, `{"error":5}`, `{"ok":"e30=","error":"no"}`, `{"OK":"e30=","other":1}`, `{"ok":"e30=","ok":null}`,
	} {
		with("answer "+answer, answer, fine, nil, false)
	}
	for _, data := range []string{
		`{`, `null`, `[]`, `5`, `{"status":null}`, `{"status":5}`, `{"status":"Frozen"}`, `{"Status":"Active"}`, `{"\u017ftatu\u017f":"Active","Timestamp":2}`, `{"status":"Frozen","status":"Active","other":[]}`,
		`{"status":"Active"}`, `{"status":"Active","timestamp":null}`, `{"status":"Active","timestamp":"1"}`, `{"status":"Active","timestamp":-1}`, `{"status":"Active","timestamp":1.5}`, `{"status":"Active","timestamp":18446744073709551615}`, `{"status":"Active","timestamp":18446744073709551616}`,
		`{"status":"Active","found_misbehaviour":true}`, `{"status":"Active","found_misbehaviour":false}`, `{"status":"Active","found_misbehaviour":null}`, `{"status":"Active","found_misbehaviour":1}`, `{"status":"Active","found_misbehaviour":"true"}`, `{"status":"Active","Found_Misbehaviour":true}`, `{"status":"Active","found_misbehaviour":true,"found_misbehaviour":1}`,
	} {
		with("data "+data, ok(data), fine, nil, false)
	}
	// Go keeps this status, but only for its logs.
	with("odd", ok(`{"status":"odd"}`), fine, nil, false)

	// Responses to other calls
	for _, response := range []string{
		``, `{`, `null`, `{}`, `[]`, `{"ok":null}`, `{"ok":{}}`, `{"ok":[]}`, `{"ok":5}`, `{"error":"no"}`, `{"error":""}`, `{"error":5}`, `{"ok":{},"error":"no"}`, `{"OK":{}}`,
		`{"ok":{"messages":null,"attributes":null,"events":null}}`, `{"ok":{"messages":[{}]}}`, `{"ok":{"messages":[null]}}`, `{"ok":{"messages":[{"msg":{"gov":{"vote":{}}}}]}}`, `{"ok":{"messages":[{"reply_on":"x"}]}}`, `{"ok":{"events":[{}]}}`, `{"ok":{"attributes":[{}]}}`, `{"ok":{"attributes":[{}],"events":[{}],"messages":[{}]}}`, `{"ok":{"attributes":{}}}`, `{"ok":{"data":5}}`, `{"ok":{"other":5}}`,
	} {
		with("response "+response, ok(active), response, nil, true)
	}
	for _, data := range []string{
		``, `{`, `null`, `{}`, `[]`, `{"heights":null}`, `{"heights":[]}`, `{"heights":{}}`, `{"heights":[null]}`, `{"heights":[{}]}`, `{"heights":[{"revision_number":1,"revision_height":10}]}`, `{"heights":[{"revision_height":10},{"revision_number":2}]}`, `{"heights":[{"Revision_Height":10,"other":1}]}`, `{"heights":[{"revision_height":"10"}]}`, `{"heights":[{"revision_height":-1}]}`, `{"heights":[5]}`,
	} {
		with("update "+data, ok(active), `{"ok":{"data":"`+base64.StdEncoding.EncodeToString([]byte(data))+`"}}`, nil, false)
	}

	// States that a contract stores
	raw := func(url string, value []byte) []byte {
		return must(proto.Marshal(&codectypes.Any{TypeUrl: url, Value: value}))
	}
	const url = "/ibc.lightclients.wasm.v1.ClientState"
	valid := must(proto.Marshal(good))
	require.NotEmpty(t, valid)
	for name, state := range [][]byte{
		{0xff}, {0x0a, 5, 'a'}, {0x08, 1}, {0x0a, 1, 0xff}, raw(url, nil), raw(url, []byte{0xff}), raw(url, []byte{0x08, 1}), raw(url, valid[:len(valid)-1]), raw(url, valid), raw(url[1:], valid), raw("a"+url, valid), raw("/x", valid), raw("/", valid),
		raw(url, append([]byte{0xfa, 0x06, 1, 'a'}, valid...)), append(raw(url, valid), 0xfa, 0x06, 1, 'a'), raw(url, append(append([]byte{}, valid...), 0x0a, 1, 'b')), raw(url, append(append([]byte{}, valid...), 0x1a, 2, 0x08, 3)), raw(url, append(append([]byte{}, valid...), 0x1a, 1, 0x08)),
		raw("/ibc.lightclients.wasm.v1.ConsensusState", valid), raw("/cosmos.bank.v1beta1.MsgSend", nil), raw("/ibc.lightclients.tendermint.v1.ClientState", []byte{0xff}), append(raw(url, valid), raw(url, valid)...),
	} {
		with(fmt.Sprintf("state %d %x", name, state), ok(active), fine, state, true)
	}
	// It may also recover the first client, with the prefix that this needs.
	r.after("recover", clientv1.NewMsgRecoverClient(gov, id, substitute), nothing)
	r.save()
}
