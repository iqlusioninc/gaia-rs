// Writes transfer_packets.json, which src/transfer/mod.rs reads: what Gaia does
// with packets for x/transfer whose data is unusual. In a checkout of Gaia
// v29.2.1, put this file, limits_test.go, recorder_test.go, client_code_test.go, contract_queries_test.go and callbacks_test.go into a
// directory of their own below app/ and run
//
//	OUT=<path of transfer_packets.json> go test -run TransferPackets ./app/<directory>/
package clientcode

import (
	"encoding/base64"
	"encoding/json"
	"fmt"
	"regexp"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"

	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"

	wasm "github.com/CosmWasm/wasmd/x/wasm/types"

	ibcwasm "github.com/cosmos/ibc-go/modules/light-clients/08-wasm/v10/types"
	clientv1 "github.com/cosmos/ibc-go/v10/modules/core/02-client/types"
	connection "github.com/cosmos/ibc-go/v10/modules/core/03-connection/types"
	channel "github.com/cosmos/ibc-go/v10/modules/core/04-channel/types"
	commitment "github.com/cosmos/ibc-go/v10/modules/core/23-commitment/types"
)

func TestTransferPackets(t *testing.T) {
	recorded = append(recorded, "packetfowardmiddleware", "wasm")
	app, start := setup(t)
	gov, user := authtypes.NewModuleAddress("gov").String(), authtypes.NewModuleAddress("user").String()
	r := newRecorder(t, app, start)
	const fine = `{"ok":{"messages":[],"attributes":[],"events":[],"data":null}}`
	client := Contract{response: fine, answer: `{"ok":"` + base64.StdEncoding.EncodeToString([]byte(`{"status":"Active","timestamp":1}`)) + `"}`}.code()
	r.after("store the client", ibcwasm.NewMsgStoreCode(gov, client), func(sdk.Context) {})

	const link = "connection-0"
	height := clientv1.NewHeight(1, 9)
	connected := false
	sequence := uint64(0)
	receive := func(data string) {
		sequence++
		name := fmt.Sprintf("%q", data)
		if len(name) > 300 {
			name = name[:300]
		}
		packet := channel.NewPacket([]byte(data), sequence, "transfer", "channel-9", "transfer", "channel-0", clientv1.ZeroHeight(), uint64(now)*1e9+100)
		r.after(name, channel.NewMsgRecvPacket(packet, []byte("proof"), height, user), func(ctx sdk.Context) {
			if connected {
				return
			}
			connected = true
			app.IBCKeeper.ClientKeeper.SetClientState(ctx, "08-wasm-0", &ibcwasm.ClientState{Data: []byte("data"), Checksum: checksumOf(client), LatestHeight: height})
			app.IBCKeeper.ConnectionKeeper.SetConnection(ctx, link, connection.NewConnectionEnd(connection.OPEN, "08-wasm-0", connection.NewCounterparty("07-tendermint-5", "connection-7", commitment.NewMerklePrefix([]byte("ibc"))), connection.GetCompatibleVersions(), 0))
			app.IBCKeeper.ChannelKeeper.SetChannel(ctx, "transfer", "channel-0", channel.NewChannel(channel.OPEN, channel.UNORDERED, channel.NewCounterparty("transfer", "channel-9"), []string{link}, "ics20-1"))
			app.IBCKeeper.ChannelKeeper.SetNextSequenceSend(ctx, "transfer", "channel-0", 1)
		})
	}

	fields := []string{"denom", "amount", "sender", "receiver", "memo"}
	valid := map[string]string{"denom": `"uother"`, "amount": `"5"`, "sender": `"a"`, "receiver": `"` + user + `"`, "memo": `""`}
	// The members of an object in order. An empty value leaves it out.
	object := func(changed, value string, more string) string {
		members := []string{}
		for _, name := range fields {
			v := valid[name]
			if name == changed {
				v = value
			}
			if v != "" {
				members = append(members, `"`+name+`":`+v)
			}
		}
		return `{` + strings.Join(members, ",") + more + `}`
	}
	receive(object("", "", ""))
	for _, data := range []string{
		"", " ", "x", "{", "{}", "[]", "[1]", "null", "true", "1", `""`, `"a"`, "\xff", "\x00", "\x0a\x01a", " {} ", "{} x", "{}{}", `{"a":1}`, `{"a"}`, `{"a":}`, `{,}`, `{"a":1,}`, `{"denom":"a"`, "{\"denom\":\"\n\"}",
		"\xef\xbb\xbf{}", "nul", "nulll", " null ", "null x", "{\"a\":\"\\x\"}", "{\"a\":01}", "{\"a\":1.}", "{\"a\":1e999}", "{\"a\":-}", "{\"a\":\"\xff\"}", "{'a':1}", "{a:1}", "{\"a\":nan}", "{\"a\":[1,2}",
		strings.Repeat("[", 10000), strings.Repeat("[", 10001), `{"a":` + strings.Repeat("[", 9999) + strings.Repeat("]", 9999) + `}`, `{"a":` + strings.Repeat("[", 10000) + strings.Repeat("]", 10000) + `}`,
	} {
		receive(data)
	}
	for _, name := range fields {
		for _, value := range []string{"", "null", "1", "1.5", "true", "[]", `["a"]`, "{}", `{"a":1}`, `""`, `" "`, `"x"`, `"\ud800"`, "\"\xff\"", `"\u0000"`, `"é"`, `"<>&"`, `"\n"`, `" 5 "`, `"-5"`, `"+5"`, `"0"`, `"05"`, `"0x5"`, `"1_0"`, `"1e3"`, `"5.0"`, `"9999999999999999999999"`, `"` + strings.Repeat("9", 77) + `"`, `"` + strings.Repeat("9", 78) + `"`, `"` + strings.Repeat("9", 100) + `"`, `"` + strings.Repeat("a", 2049) + `"`} {
			receive(object(name, value, ""))
		}
		receive(object("", "", `,"`+name+`":"x"`))
		receive(object("", "", `,"`+name+`":null`))
		receive(object("", "", `,"`+strings.ToUpper(name)+`":"x"`))
		receive(object("", "", `,"`+strings.ToUpper(name)+`":1`))
		receive(object("", "", `,"`+strings.ReplaceAll(name, "s", "\u017f")+`":"x"`))
		receive(object(name, "1", `,"`+name+`":`+valid[name]))
		receive(object(name, "", `,"`+strings.ToUpper(name[:1])+name[1:]+`":`+valid[name]))
	}
	for _, more := range []string{`,"other":1`, `,"other":{"a":[]}`, `,"":1`, ` , "memo" : "b" `, `,"other":1e999`, `,"MEMO ":1`} {
		receive(object("", "", more))
	}
	receive(object("amount", "1", `,"denom":2`))
	receive(object("denom", "[]", `,"amount":2`))
	for _, denom := range []string{"transfer/channel-9/stake", "transfer/channel-9/", "transfer/channel-9", "transfer/channel-9/transfer/channel-1", "transfer/channel-9/transfer/channel-9", "transfer/channel-9/a/b", "transfer/channel-9/a/channel-1/", "transfer/channel-9//", "transfer/channel-9/ ", "a/channel-1", "a/channel-1/", "//", "\x00", "transfer/channel-9/\x00", "transfer/channel-0/stake", "/", "a/b", "a/b/c", "transfer/channel-9/transfer/channel-1/a", "ibc/ABCD", "transfer/channel-9/ibc/ABCD", "transfer/07-tendermint-0/a", "a b", "a%sb", strings.Repeat("a/", 60) + "b"} {
		quoted, err := json.Marshal(denom)
		require.NoError(t, err)
		receive(object("denom", string(quoted), ""))
	}
	for _, receiver := range []string{user, strings.ToUpper(user), sdk.ValAddress(sdk.MustAccAddressFromBech32(user)).String(), gov, authtypes.NewModuleAddress("mint").String(), " " + user, user + " ", "osmo1x", strings.Repeat("a", 2049)} {
		receive(object("receiver", `"`+receiver+`"`, ""))
	}
	for _, memo := range []string{"{}", `{"wasm":{}}`, `{"wasm":1}`, `{"forward":{}}`, `{"forward":1}`, `{"dest_callback":{}}`, `{"dest_callback":{"address":"` + user + `"}}`, `{"ibc_callback":"a"}`, "[", `{"wasm":{"contract":"` + user + `","msg":{}}}`, strings.Repeat("a", 32768), strings.Repeat("a", 32769), strings.Repeat("é", 16385)} {
		quoted, err := json.Marshal(memo)
		require.NoError(t, err)
		receive(object("memo", string(quoted), ""))
	}
	// Forwards over clients that return any status, which Go uses as a format
	for i, status := range []string{"Frozen", "", "odd", "%s", "100%", "%%", "%[1]d %d", "%*.*f", "%5.3x%", "a%-", "%99999999999d", "é%é", "\"<>&\n"} {
		answer, err := json.Marshal(map[string]any{"status": status, "timestamp": 1})
		require.NoError(t, err)
		code := Contract{response: fine, answer: `{"ok":"` + base64.StdEncoding.EncodeToString(answer) + `"}`}.code()
		client, link, id := fmt.Sprintf("08-wasm-%d", i+1), fmt.Sprintf("connection-%d", i+1), fmt.Sprintf("channel-%d", i+1)
		r.after("store a client with the status "+status, ibcwasm.NewMsgStoreCode(gov, code), func(ctx sdk.Context) {
			app.IBCKeeper.ClientKeeper.SetClientState(ctx, client, &ibcwasm.ClientState{Data: []byte("data"), Checksum: checksumOf(code), LatestHeight: height})
			app.IBCKeeper.ConnectionKeeper.SetConnection(ctx, link, connection.NewConnectionEnd(connection.OPEN, client, connection.NewCounterparty("07-tendermint-5", "connection-7", commitment.NewMerklePrefix([]byte("ibc"))), connection.GetCompatibleVersions(), 0))
			app.IBCKeeper.ChannelKeeper.SetChannel(ctx, "transfer", id, channel.NewChannel(channel.OPEN, channel.UNORDERED, channel.NewCounterparty("transfer", "channel-9"), []string{link}, "ics20-1"))
			app.IBCKeeper.ChannelKeeper.SetNextSequenceSend(ctx, "transfer", id, 1)
		})
		memo, err := json.Marshal(`{"forward":{"receiver":"b","port":"transfer","channel":"` + id + `"}}`)
		require.NoError(t, err)
		receive(object("memo", string(memo), ""))
	}
	// Contracts that hear of a packet, among them some for which Go panics
	codes := [][]byte{asker("ibc_destination_callback"), Contract{response: `{"error":"no"}`, migrate: "ibc_destination_callback"}.code(), Contract{response: fine, migrate: "ibc_destination_callback", crashes: true}.code()}
	for _, response := range oddCallbacks {
		codes = append(codes, Contract{response: response, migrate: "ibc_destination_callback"}.code())
	}
	known := map[string]bool{}
	for i, code := range codes {
		r.after(fmt.Sprintf("store %d", i), &wasm.MsgStoreCode{Sender: user, WASMByteCode: code}, func(sdk.Context) {})
		r.after(fmt.Sprintf("instantiate %d", i), &wasm.MsgInstantiateContract{Sender: user, CodeID: 1, Label: "a", Msg: []byte("{}")}, func(sdk.Context) {})
		contract := sdk.AccAddress{}
		app.WasmKeeper.IterateContractInfo(r.ctx, func(address sdk.AccAddress, _ wasm.ContractInfo) bool {
			if !known[address.String()] {
				contract = address
			}
			return false
		})
		require.NotEmpty(t, contract)
		known[contract.String()] = true
		// Not all have a constructor that works.
		change := func(ctx sdk.Context) {
			key, store, info := wasm.GetContractAddressKey(contract), ctx.KVStore(app.GetKey("wasm")), wasm.ContractInfo{}
			require.NoError(t, info.Unmarshal(store.Get(key)))
			info.CodeID = uint64(2*i + 1) // Each is stored twice.
			bz, err := info.Marshal()
			require.NoError(t, err)
			store.Set(key, bz)
		}
		r.after(fmt.Sprintf("store the last one again after a change, %d", i), &wasm.MsgStoreCode{Sender: user, WASMByteCode: code}, change)
		for _, more := range []string{"", `,"gas_limit":"1"`, `,"gas_limit":"60000"`, `,"gas_limit":"99999999"`} {
			memo, err := json.Marshal(`{"dest_callback":{"address":"` + contract.String() + `"` + more + `}}`)
			require.NoError(t, err)
			valid["receiver"] = `"` + contract.String() + `"`
			receive(object("memo", string(memo), ""))
		}
	}
	valid["receiver"] = `"` + user + `"`
	// Running out of gas at various places
	forward, err := json.Marshal(`{"forward":{"receiver":"b","port":"transfer","channel":"channel-0"}}`)
	require.NoError(t, err)
	for _, data := range []string{object("denom", `"unew"`, ""), object("memo", string(forward), "")} {
		for r.limit = 1500; ; r.limit += 1500 {
			receive(data)
			last := &r.cases[len(r.cases)-1]
			last.Name = fmt.Sprintf("%s with %d gas", last.Name, r.limit)
			if last.Error == nil {
				break
			}
		}
		r.limit = 0
	}
	// Go prints where a number is in its memory.
	address := regexp.MustCompile(`: got \{\d+\}`)
	for _, c := range r.cases {
		for _, event := range c.Events {
			for _, attribute := range event[1].([][]string) {
				attribute[1] = address.ReplaceAllString(attribute[1], "")
			}
		}
	}
	r.save()
}
