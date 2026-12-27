// Writes callbacks.json, which src/interchain.rs reads: how Gaia calls contracts
// that control an interchain account back. In a checkout of Gaia v29.2.1, put
// this file, limits_test.go, recorder_test.go, client_code_test.go and contract_queries_test.go
// into a directory of their own below app/ and run
//
//	OUT=<path of callbacks.json> go test -run Callbacks ./app/<directory>/
package clientcode

import (
	"encoding/base64"
	"fmt"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"

	wasm "github.com/CosmWasm/wasmd/x/wasm/types"

	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"

	ibcwasm "github.com/cosmos/ibc-go/modules/light-clients/08-wasm/v10/types"
	controller "github.com/cosmos/ibc-go/v10/modules/apps/27-interchain-accounts/controller/types"
	icatypes "github.com/cosmos/ibc-go/v10/modules/apps/27-interchain-accounts/types"
	clientv1 "github.com/cosmos/ibc-go/v10/modules/core/02-client/types"
	connection "github.com/cosmos/ibc-go/v10/modules/core/03-connection/types"
	channel "github.com/cosmos/ibc-go/v10/modules/core/04-channel/types"
	commitment "github.com/cosmos/ibc-go/v10/modules/core/23-commitment/types"
)

var oddCallbacks = []string{
	`{"ok":{"messages":[{"id":1,"msg":{"gov":{"vote":{}}},"reply_on":"never"}]}}`,
	`{"ok":{"messages":[{"id":1,"msg":{"gov":{"vote":null}},"reply_on":"never"}]}}`,
	`{"ok":null}`, `{}`, `{"ok":{}}`, `{"error":""}`, `[]`,
}

func TestCallbacks(t *testing.T) {
	recorded = append(recorded, "wasm")
	app, start := setup(t)
	gov, user := authtypes.NewModuleAddress("gov").String(), authtypes.NewModuleAddress("user").String()
	r := newRecorder(t, app, start)
	nothing := func(sdk.Context) {}
	const fine = `{"ok":{"messages":[],"attributes":[],"events":[],"data":null}}`
	base := base64.StdEncoding.EncodeToString
	// A client that believes everything
	client := Contract{response: fine, answer: `{"ok":"` + base([]byte(`{"status":"Active","timestamp":1}`)) + `"}`}
	active := client.code()
	r.after("store the client", ibcwasm.NewMsgStoreCode(gov, active), nothing)
	refuses := Contract{response: `{"error":"no"}`, migrate: "ibc_source_callback"}.code()
	crashes := Contract{response: fine, migrate: "ibc_source_callback", crashes: true}.code()
	replies := Contract{response: `{"ok":{"messages":[],"attributes":[{"key":"a","value":"b"}],"events":[{"type":"c","attributes":[{"key":"d","value":"e"}]}]}}`, migrate: "ibc_source_callback"}.code()
	codes := [][]byte{asker("ibc_source_callback"), refuses, crashes, replies, asker("execute")}
	// Go panics when it reads some of these, or misses a response.
	for _, response := range oddCallbacks {
		codes = append(codes, Contract{response: response, migrate: "ibc_source_callback"}.code())
	}
	names := []string{"records", "refuses", "crashes", "replies", "has no callback"}
	for i := range oddCallbacks {
		names = append(names, fmt.Sprintf("answers oddly, %d", i))
	}
	contracts := []string{}
	for i, code := range codes {
		r.after("store what "+names[i], &wasm.MsgStoreCode{Sender: user, WASMByteCode: code}, nothing)
		known := map[string]bool{}
		all := func(add func(string)) {
			app.WasmKeeper.IterateContractInfo(r.ctx, func(address sdk.AccAddress, _ wasm.ContractInfo) bool {
				add(address.String())
				return false
			})
		}
		all(func(address string) { known[address] = true })
		r.after("instantiate what "+names[i], &wasm.MsgInstantiateContract{Sender: user, CodeID: 1, Label: "a", Msg: []byte("{}")}, nothing)
		all(func(address string) {
			if !known[address] {
				contracts = append(contracts, address)
			}
		})
	}
	require.Len(t, contracts, len(codes))

	const link = "connection-0"
	metadata := icatypes.NewDefaultMetadataString(link, "connection-7")
	height := clientv1.NewHeight(1, 9)
	owners := append([]string{user}, contracts...)
	set := func(ctx sdk.Context, code []byte) {
		app.IBCKeeper.ClientKeeper.SetClientState(ctx, "08-wasm-0", &ibcwasm.ClientState{Data: []byte("data"), Checksum: checksumOf(code), LatestHeight: height})
	}
	connect := func(ctx sdk.Context) {
		for i, contract := range contracts {
			// Not all have a constructor that works.
			address, info := sdk.MustAccAddressFromBech32(contract), wasm.ContractInfo{}
			key, store := wasm.GetContractAddressKey(address), ctx.KVStore(app.GetKey("wasm"))
			require.NoError(t, info.Unmarshal(store.Get(key)))
			info.CodeID = uint64(i + 1)
			bz, err := info.Marshal()
			require.NoError(t, err)
			store.Set(key, bz)
		}
		set(ctx, active)
		app.IBCKeeper.ConnectionKeeper.SetConnection(ctx, link, connection.NewConnectionEnd(connection.OPEN, "08-wasm-0", connection.NewCounterparty("07-tendermint-5", "connection-7", commitment.NewMerklePrefix([]byte("ibc"))), connection.GetCompatibleVersions(), 0))
		for i, owner := range owners {
			port, id := "icacontroller-"+owner, fmt.Sprintf("channel-%d", i)
			app.IBCKeeper.ChannelKeeper.SetChannel(ctx, port, id, channel.NewChannel(channel.OPEN, channel.UNORDERED, channel.NewCounterparty("icahost", "channel-9"), []string{link}, metadata))
			app.IBCKeeper.ChannelKeeper.SetNextSequenceSend(ctx, port, id, 1)
			app.ICAControllerKeeper.SetActiveChannelID(ctx, link, port, id)
		}
	}
	connected := false
	proof := []byte("proof")
	kind := icatypes.EXECUTE_TX
	try := func(name string, owner int, memo string) {
		by, data := owners[owner], icatypes.InterchainAccountPacketData{Type: kind, Data: []byte("data"), Memo: memo}
		port, id := "icacontroller-"+by, fmt.Sprintf("channel-%d", owner)
		name = fmt.Sprintf("%s by %d with %s", name, owner, memo)
		if len(name) > 300 {
			name = name[:300]
		}
		before, _ := app.IBCKeeper.ChannelKeeper.GetNextSequenceSend(r.ctx, port, id)
		r.after("send "+name, controller.NewMsgSendTx(by, link, 100, data), func(ctx sdk.Context) {
			if !connected {
				connect(ctx)
				connected = true
			}
		})
		if before == 0 {
			before = 1
		}
		packet := channel.NewPacket(data.GetBytes(), before, port, id, "icahost", "channel-9", clientv1.ZeroHeight(), uint64(now)*1e9+100)
		commit := func(ctx sdk.Context) {
			app.IBCKeeper.ChannelKeeper.SetPacketCommitment(ctx, port, id, before, channel.CommitPacket(packet))
			set(ctx, active)
		}
		// Also what could not be sent
		r.after("acknowledge "+name, channel.NewMsgAcknowledgement(packet, channel.NewResultAcknowledgement([]byte{1}).Acknowledgement(), proof, height, user), commit)
		r.after("acknowledge an error "+name, channel.NewMsgAcknowledgement(packet, channel.NewErrorAcknowledgement(icatypes.ErrUnknownDataType).Acknowledgement(), proof, height, user), commit)
		r.after("time out on close "+name, channel.NewMsgTimeoutOnClose(packet, 1, proof, proof, height, user), commit)
	}
	callback := func(address, more string) string {
		return `{"src_callback":{"address":"` + address + `"` + more + `}}`
	}
	for i, contract := range owners {
		try("own", i, callback(contract, ""))
	}
	try("another's", 1, callback(owners[2], ""))
	try("a user's", 0, callback(owners[1], ""))
	for _, memo := range []string{
		"", "hello <there>", "{", "[]", "null", `{"src_callback":null}`, `{"src_callback":1}`, `{"src_callback":{}}`, `{"src_callback":{"address":1}}`, `{"src_callback":{"address":" "}}`,
		`{"dest_callback":{"address":"` + owners[1] + `"}}`, `{"src\u005fcallback":{"address":"` + owners[1] + `"}}`, `{"src_callback":{"address":"` + owners[1] + `"},"a":1e999}`,
		callback("cosmos1", ""), callback(strings.ToUpper(owners[1]), ""), callback(owners[1], `,"gas_limit":5`), callback(owners[1], `,"gas_limit":"-5"`), callback(owners[1], `,"gas_limit":"0"`),
		callback(owners[1], `,"gas_limit":"1000000"`), callback(owners[1], `,"gas_limit":"99999999"`), callback(owners[1], `,"gas_limit":"1"`), callback(owners[1], `,"gas_limit":"70000"`),
		callback(owners[1], `,"calldata":"0aFF"`), callback(owners[1], `,"calldata":"0"`), callback(owners[1], `,"calldata":1`), callback(owners[1], `,"note":"<é>"`),
	} {
		try("memo", 1, memo)
	}
	for i := len(owners) - len(oddCallbacks); i < len(owners); i++ {
		for _, gas := range []string{"1", "60000", "100000", "99999999"} {
			try("odd with gas", i, callback(owners[i], `,"gas_limit":"`+gas+`"`))
		}
	}
	try("little gas", 4, callback(owners[4], `,"gas_limit":"60000"`))
	// Types that Go does not know are sent too.
	for _, other := range []icatypes.Type{0, 2, -1, 2147483647, -2147483648} {
		kind = other
		try(fmt.Sprintf("type %d", other), 0, "<é>")
		try(fmt.Sprintf("type %d", other), 1, callback(owners[1], ""))
	}
	// The other chain should not send any packets.
	for i, data := range []string{"", "data", `{"type":"TYPE_EXECUTE_TX","data":"YQ==","memo":""}`, `{"type":"TYPE_EXECUTE_TX","data":"YQ==","memo":"{\"dest_callback\":{\"address\":\"` + owners[1] + `\"}}"}`} {
		packet := channel.NewPacket([]byte(data), uint64(i+1), "icahost", "channel-9", "icacontroller-"+owners[1], "channel-1", clientv1.ZeroHeight(), uint64(now)*1e9+100)
		for range 2 {
			r.after(fmt.Sprintf("receive %q", data), channel.NewMsgRecvPacket(packet, proof, height, user), nothing)
		}
	}
	r.save()
}
