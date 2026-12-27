// Writes contract_packets.json, which a test in src/wasm/response.rs repeats:
// what Gaia does with the responses of contracts to channels and packets. In a
// checkout of Gaia v29.2.1, put this file, recorder_test.go, limits_test.go,
// client_code_test.go, contract_queries_test.go and contract_responses_test.go
// into a directory of their own below app/ and run
//
//	OUT=<path of contract_packets.json> go test -run Endpoints ./app/<directory>/
package clientcode

import (
	"encoding/base64"
	"fmt"
	"math/rand"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"

	wasm "github.com/CosmWasm/wasmd/x/wasm/types"

	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"

	ibcwasm "github.com/cosmos/ibc-go/modules/light-clients/08-wasm/v10/types"
	clientv1 "github.com/cosmos/ibc-go/v10/modules/core/02-client/types"
	connection "github.com/cosmos/ibc-go/v10/modules/core/03-connection/types"
	channel "github.com/cosmos/ibc-go/v10/modules/core/04-channel/types"
	commitment "github.com/cosmos/ibc-go/v10/modules/core/23-commitment/types"
)

func TestEndpoints(t *testing.T) {
	recorded = append(recorded, "wasm")
	app, start := setup(t)
	module := func(name string) string { return authtypes.NewModuleAddress(name).String() }
	gov, user := module("gov"), module("user")
	coins := sdk.NewCoins(sdk.NewInt64Coin("stake", 1000000))
	require.NoError(t, app.BankKeeper.MintCoins(start, "mint", coins))
	require.NoError(t, app.BankKeeper.SendCoinsFromModuleToAccount(start, "mint", authtypes.NewModuleAddress("user"), coins))
	r := newRecorder(t, app, start)
	nothing := func(sdk.Context) {}
	// A client that believes everything
	client := Contract{response: `{"ok":{"messages":[],"attributes":[],"events":[],"data":null}}`, answer: `{"ok":"` + base64.StdEncoding.EncodeToString([]byte(`{"status":"Active","timestamp":1}`)) + `"}`}
	active := client.code()
	r.after("store the client", ibcwasm.NewMsgStoreCode(gov, active), nothing)
	const link = "connection-0"
	height := clientv1.NewHeight(1, 9)
	set := func(ctx sdk.Context) {
		app.IBCKeeper.ClientKeeper.SetClientState(ctx, "08-wasm-0", &ibcwasm.ClientState{Data: []byte("data"), Checksum: checksumOf(active), LatestHeight: height})
		app.IBCKeeper.ConnectionKeeper.SetConnection(ctx, link, connection.NewConnectionEnd(connection.OPEN, "08-wasm-0", connection.NewCounterparty("07-tendermint-5", "connection-7", commitment.NewMerklePrefix([]byte("ibc"))), connection.GetCompatibleVersions(), 0))
	}
	entries := []string{"ibc_channel_open", "ibc_channel_connect", "ibc_channel_close", "ibc_packet_receive", "ibc_packet_ack", "ibc_packet_timeout"}
	send := `{"bank":{"send":{"to_address":"` + gov + `","amount":[{"denom":"stake","amount":"1"}]}}}`
	message := func(msg, reply string) string { return `{"id":1,"msg":` + msg + `,"reply_on":"` + reply + `"}` }
	responses := []string{
		`{}`, `null`, `[]`, `{"ok":null}`, `{"ok":{}}`, `{"ok":[]}`, `{"ok":5}`, `{"error":""}`, `{"error":"no"}`, `{"error":"\u0000<é>"}`, `{"error":5}`, `{"ok":{},"error":"no"}`, `{"OK":{}}`,
		`{"ok":{"version":"v"}}`, `{"ok":{"version":""}}`, `{"ok":{"version":null}}`, `{"ok":{"version":1}}`, `{"ok":{"Version":"\u0000 "}}`, `{"ok":{"version":"a","VERSION":"b"}}`,
		`{"ok":{"acknowledgement":""}}`, `{"ok":{"acknowledgement":null}}`, `{"ok":{"acknowledgement":"YQ=="}}`, `{"ok":{"acknowledgement":[]}}`, `{"ok":{"acknowledgement":[1,2]}}`, `{"ok":{"acknowledgement":"Y"}}`, `{"ok":{"acknowledgement":1}}`, `{"ok":{"acknowledgement":"YQ==","acknowledgement":null}}`, `{"ok":{"data":"YQ=="}}`,
		`{"ok":{"acknowledgement":"YQ==","attributes":[{"key":"a","value":"b"}],"events":[{"type":"abc","attributes":[{"key":"c"}]}]}}`, `{"ok":{"acknowledgement":"YQ==","attributes":[{}]}}`, `{"ok":{"acknowledgement":"YQ==","attributes":[{"key":"a"}]}}`, `{"ok":{"acknowledgement":"YQ==","events":[{"type":"a"}]}}`, `{"ok":{"attributes":{}}}`, `{"ok":{"events":[null]}}`,
		`{"ok":{"acknowledgement":"YQ==","messages":[{}]}}`, `{"ok":{"acknowledgement":"YQ==","messages":[null]}}`, `{"ok":{"messages":null}}`,
	}
	for _, reply := range []string{"always", "success", "error", "never", "", "x"} {
		responses = append(responses, `{"ok":{"acknowledgement":"YQ==","messages":[`+message(send, reply)+`]}}`, `{"ok":{"messages":[`+message(`{}`, reply)+`]}}`)
	}
	for _, msg := range []string{
		`{"gov":{"vote":{}}}`, `{"gov":{"vote":{"option":"yes"}}}`, `{"any":{}}`, `{"any":{"type_url":"/x"}}`, `{"custom":{}}`, `{"ibc":{"close_channel":{"channel_id":"channel-9999"}}}`, `{"ibc":{"close_channel":{"channel_id":"OWN"}}}`,
		`{"ibc":{"send_packet":{"channel_id":"OWN","data":"YQ==","timeout":{"timestamp":"1800000000000000000"}}}}`, `{"ibc":{"send_packet":{"channel_id":"OWN","data":"YQ==","timeout":{}}}}`, `{"ibc":{"send_packet":{"channel_id":"OWN","timeout":{"block":{"revision":7,"height":7}}}}}`,
		`{"ibc":{"write_acknowledgement":{"ack":{"data":"YQ=="},"channel_id":"OWN","packet_sequence":1}}}`, `{"ibc":{"write_acknowledgement":{"channel_id":"OWN","packet_sequence":2}}}`,
	} {
		responses = append(responses, `{"ok":{"acknowledgement":"YQ==","messages":[`+message(msg, "never")+`]}}`, `{"ok":{"messages":[`+message(msg, "always")+`]}}`)
	}
	random := rand.New(rand.NewSource(int64(number("SEED", 1))))
	valid := []string{send, `{"gov":{"vote":{"proposal_id":1,"option":"yes"}}}`, `{"ibc":{"send_packet":{"channel_id":"OWN","data":"YQ==","timeout":{"timestamp":"1800000000000000000"}}}}`, `{"ibc":{"write_acknowledgement":{"ack":{"data":"YQ=="},"channel_id":"OWN","packet_sequence":1}}}`, `{"bank":{"burn":{"amount":[{"denom":"stake","amount":"1"}]}}}`}
	for range number("CASES", 40) {
		responses = append(responses, randomResponse(t, random, valid, func(msg, more string) string {
			return `{"ok":{"acknowledgement":"YQ==","version":"v","messages":[{"id":1,"msg":` + msg + `,"reply_on":"always"` + more + `}],"attributes":[{"key":"a","value":"b"}],"events":[]}}`
		}))
	}
	proof := []byte("proof")
	r.after("store", &wasm.MsgStoreCode{Sender: user, WASMByteCode: responder(entries)}, nothing)
	r.after("instantiate", &wasm.MsgInstantiateContract{Sender: user, CodeID: 1, Label: "a", Msg: []byte("{}"), Funds: sdk.NewCoins(sdk.NewInt64Coin("stake", 100000))}, nothing)
	contract := ""
	app.WasmKeeper.IterateContractInfo(r.ctx, func(address sdk.AccAddress, _ wasm.ContractInfo) bool {
		contract = address.String()
		return true
	})
	require.NotEmpty(t, contract)
	for i, response := range responses {
		id := fmt.Sprintf("channel-%d", 1000+i)
		response = strings.ReplaceAll(response, "OWN", id)
		name := fmt.Sprintf("%d %.300q", i, response)
		r.after("respond with "+name, &wasm.MsgExecuteContract{Sender: user, Contract: contract, Msg: []byte(response)}, nothing)
		port := "wasm." + contract
		in := func(state channel.State) func(sdk.Context) {
			return func(ctx sdk.Context) {
				set(ctx)
				app.IBCKeeper.ChannelKeeper.SetChannel(ctx, port, id, channel.NewChannel(state, channel.UNORDERED, channel.NewCounterparty("theirs", "channel-9"), []string{link}, "v1"))
				app.IBCKeeper.ChannelKeeper.SetNextSequenceSend(ctx, port, id, 1)
			}
		}
		ours := channel.NewPacket([]byte("data"), 7, port, id, "theirs", "channel-9", clientv1.NewHeight(1, 5), 0)
		commit := func(ctx sdk.Context) {
			in(channel.OPEN)(ctx)
			app.IBCKeeper.ChannelKeeper.SetPacketCommitment(ctx, port, id, 7, channel.CommitPacket(ours))
		}
		r.after("acknowledge "+name, channel.NewMsgAcknowledgement(ours, []byte("ack"), proof, height, user), commit)
		if strings.Contains(response, `"close_channel":{"channel_id":"`+id) {
			// The contract closes its channel whenever that is closed, as often as
			// it may, which takes long.
			continue
		}
		for _, version := range []string{"v1", ""} {
			r.after("open "+version+name, channel.NewMsgChannelOpenInit(port, version, channel.UNORDERED, []string{link}, "theirs", user), in(channel.OPEN))
			r.after("try "+version+name, channel.NewMsgChannelOpenTry(port, version, channel.UNORDERED, []string{link}, "theirs", "channel-9", version, proof, height, user), in(channel.OPEN))
		}
		r.after("connect "+name, channel.NewMsgChannelOpenAck(port, id, "channel-9", "v1", proof, height, user), in(channel.INIT))
		r.after("confirm "+name, channel.NewMsgChannelOpenConfirm(port, id, proof, height, user), in(channel.TRYOPEN))
		r.after("close "+name, channel.NewMsgChannelCloseConfirm(port, id, proof, height, user), in(channel.OPEN))
		theirs := channel.NewPacket([]byte("data"), 1, "theirs", "channel-9", port, id, clientv1.ZeroHeight(), uint64(now)*1e9+100)
		r.after("receive "+name, channel.NewMsgRecvPacket(theirs, proof, height, user), in(channel.OPEN))
		theirs.Sequence = 2
		r.after("receive again "+name, channel.NewMsgRecvPacket(theirs, proof, height, user), nothing)
		r.after("time out "+name, channel.NewMsgTimeout(ours, 1, proof, height, user), commit)
	}
	r.save()
}
