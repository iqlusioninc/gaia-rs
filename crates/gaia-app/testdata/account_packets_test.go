// Writes account_packets.json, which src/interchain/packet_tests.rs reads: what
// Gaia does with packets for interchain accounts on this chain, above all with
// ones that cannot be read. In a checkout of Gaia v29.2.1, put this file, limits_test.go,
// recorder_test.go and client_code_test.go into a directory of their own below
// app/ and run
//
//	OUT=<path of account_packets.json> go test -run AccountPackets ./app/<directory>/
package clientcode

import (
	"encoding/base64"
	"fmt"
	"sort"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"

	"github.com/cosmos/gogoproto/proto"

	"cosmossdk.io/math"

	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	"github.com/cosmos/cosmos-sdk/x/authz"
	bank "github.com/cosmos/cosmos-sdk/x/bank/types"
	govv1 "github.com/cosmos/cosmos-sdk/x/gov/types/v1"
	staking "github.com/cosmos/cosmos-sdk/x/staking/types"

	ibcwasm "github.com/cosmos/ibc-go/modules/light-clients/08-wasm/v10/types"
	host "github.com/cosmos/ibc-go/v10/modules/apps/27-interchain-accounts/host/types"
	icatypes "github.com/cosmos/ibc-go/v10/modules/apps/27-interchain-accounts/types"
	clientv1 "github.com/cosmos/ibc-go/v10/modules/core/02-client/types"
	connection "github.com/cosmos/ibc-go/v10/modules/core/03-connection/types"
	channel "github.com/cosmos/ibc-go/v10/modules/core/04-channel/types"
	commitment "github.com/cosmos/ibc-go/v10/modules/core/23-commitment/types"
)

func TestAccountPackets(t *testing.T) {
	app, start := setup(t)
	gov, user := authtypes.NewModuleAddress("gov").String(), authtypes.NewModuleAddress("user").String()
	known := app.InterfaceRegistry().ListImplementations(sdk.MsgInterfaceProtoName)
	sort.Strings(known)

	r := newRecorder(t, app, start)
	const fine = `{"ok":{"messages":[],"attributes":[],"events":[],"data":null}}`
	client := Contract{response: fine, answer: `{"ok":"` + base64.StdEncoding.EncodeToString([]byte(`{"status":"Active","timestamp":1}`)) + `"}`}.code()
	r.after("store the client", ibcwasm.NewMsgStoreCode(gov, client), func(sdk.Context) {})

	const link, owner = "connection-0", "icacontroller-owner"
	height := clientv1.NewHeight(1, 9)
	account := authtypes.NewModuleAddress("interchain")
	connected := false
	sequence := uint64(0)
	receive := func(name string, id string, data []byte) {
		sequence++
		packet := channel.NewPacket(data, sequence, owner, "channel-9", "icahost", id, clientv1.ZeroHeight(), uint64(now)*1e9+100)
		r.after(name, channel.NewMsgRecvPacket(packet, []byte("proof"), height, user), func(ctx sdk.Context) {
			if connected {
				return
			}
			connected = true
			app.IBCKeeper.ClientKeeper.SetClientState(ctx, "08-wasm-0", &ibcwasm.ClientState{Data: []byte("data"), Checksum: checksumOf(client), LatestHeight: height})
			app.IBCKeeper.ConnectionKeeper.SetConnection(ctx, link, connection.NewConnectionEnd(connection.OPEN, "08-wasm-0", connection.NewCounterparty("07-tendermint-5", "connection-7", commitment.NewMerklePrefix([]byte("ibc"))), connection.GetCompatibleVersions(), 0))
			metadata := icatypes.NewDefaultMetadata("connection-7", link)
			metadata.Address = account.String()
			for i, encoding := range []string{icatypes.EncodingProtobuf, "other", icatypes.EncodingProto3JSON} {
				metadata.Encoding = encoding
				version := string(icatypes.ModuleCdc.MustMarshalJSON(&metadata))
				app.IBCKeeper.ChannelKeeper.SetChannel(ctx, "icahost", fmt.Sprintf("channel-%d", i), channel.NewChannel(channel.OPEN, channel.UNORDERED, channel.NewCounterparty(owner, "channel-9"), []string{link}, version))
			}
			app.ICAHostKeeper.SetParams(ctx, host.NewParams(true, []string{"*"}))
			app.ICAHostKeeper.SetInterchainAccountAddress(ctx, link, owner, account.String())
			money := sdk.NewCoins(sdk.NewInt64Coin("stake", 1000000))
			require.NoError(t, app.BankKeeper.MintCoins(ctx, "mint", money))
			require.NoError(t, app.BankKeeper.SendCoins(ctx, authtypes.NewModuleAddress("mint"), account, money))
		})
	}
	run := func(name string, data []byte) {
		receive(name, "channel-0", icatypes.InterchainAccountPacketData{Type: icatypes.EXECUTE_TX, Data: data}.GetBytes())
	}
	tx := func(messages ...*codectypes.Any) []byte {
		bz, err := (&icatypes.CosmosTx{Messages: messages}).Marshal()
		require.NoError(t, err)
		return bz
	}
	pack := func(msg sdk.Msg) *codectypes.Any {
		packed, err := codectypes.NewAnyWithValue(msg)
		require.NoError(t, err)
		return packed
	}
	raw := func(url string, value string) *codectypes.Any {
		return &codectypes.Any{TypeUrl: url, Value: []byte(value)}
	}
	coins := sdk.NewCoins(sdk.NewInt64Coin("stake", 5))
	send := bank.NewMsgSend(account, sdk.MustAccAddressFromBech32(user), coins)
	const sendURL = "/cosmos.bank.v1beta1.MsgSend"

	run("a payment", tx(pack(send)))
	run("two payments", tx(pack(send), pack(send)))
	run("no data", nil)
	run("an empty message", tx(raw("", "")))
	run("an empty message with a value", tx(raw("", "a")))
	run("an empty message after another", tx(pack(send), raw("", "")))
	run("an empty message before another", tx(raw("", ""), pack(send)))
	run("an empty message before a forbidden one", tx(raw("", ""), pack(bank.NewMsgSend(authtypes.NewModuleAddress("other"), account, coins))))
	for _, data := range []string{"x", "hello", "\x0a", "\x0a\xff", "\x0a\x05abc", "\x00", "\x08\x01", "\x0a\x00", "\x12\x00", "\x12\x05", "\x0b", "\x0c", "\x0b\x0c", "\x07", "\x0f", "\x0a\xff\xff\xff\xff\xff\xff\xff\xff\xff\x01", "\x0a\xff\xff\xff\xff\xff\xff\xff\xff\x7f", "\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\x01", "\x0a\x02\x0a\x05", "\x0a\x02\x08\x01", "\x0a\x02\x12\x05"} {
		run(fmt.Sprintf("the bytes %x", data), []byte(data))
	}
	for _, url := range []string{"/x", "x", "/", "//", "cosmos.bank.v1beta1.MsgSend", "type.googleapis.com/cosmos.bank.v1beta1.MsgSend", "/cosmos.bank.v1beta1.MsgSend ", "/cosmos.bank.v1beta1.MsgSendResponse", "/cosmos.bank.v1beta1.Msgsend", "/\xff", "/é", "/%d", "/cosmos.crisis.v1beta1.MsgVerifyInvariant", "/cosmos.crypto.secp256k1.PubKey"} {
		run(fmt.Sprintf("the type %q", url), tx(raw(url, "")))
		run(fmt.Sprintf("the type %q after a payment", url), tx(pack(send), raw(url, "a")))
	}
	for _, value := range []string{"", "x", "\x0a", "\x0a\x01\xff", "\x0a\x01a", "\x20\x01", "\x1a\x00", "\x1a\x03\x12\x01x", "\x1a\x02\x12\x00", "\x1a\x02\x0a\x00", "\x1a\x01\x0a", "\x0a\x00\x0a\x01a", "\x0b\x0c", "\x0c"} {
		run(fmt.Sprintf("a payment of %x", value), tx(raw(sendURL, value)))
	}
	for _, change := range []func(*bank.MsgSend){
		func(m *bank.MsgSend) { m.FromAddress = user },
		func(m *bank.MsgSend) { m.FromAddress = "" },
		func(m *bank.MsgSend) { m.FromAddress = " " },
		func(m *bank.MsgSend) { m.FromAddress = "x" },
		func(m *bank.MsgSend) { m.FromAddress = strings.ToUpper(account.String()) },
		func(m *bank.MsgSend) { m.FromAddress = sdk.ValAddress(account).String() },
		func(m *bank.MsgSend) { m.ToAddress = "x" },
		func(m *bank.MsgSend) { m.Amount = nil },
		func(m *bank.MsgSend) { m.Amount = sdk.Coins{{Denom: "stake", Amount: math.Int{}}} },
		func(m *bank.MsgSend) { m.Amount = sdk.Coins{{Denom: "stake", Amount: math.NewInt(-1)}} },
		func(m *bank.MsgSend) { m.Amount = sdk.Coins{{Denom: "stake", Amount: math.NewInt(1 << 60)}} },
	} {
		changed := *send
		change(&changed)
		run(fmt.Sprintf("the payment %v", &changed), tx(pack(&changed)))
		run(fmt.Sprintf("after another the payment %v", &changed), tx(pack(send), pack(&changed)))
	}
	nested := func(depth int, innermost *codectypes.Any) *codectypes.Any {
		for range depth {
			innermost = pack(&authz.MsgExec{Grantee: account.String(), Msgs: []*codectypes.Any{innermost}})
		}
		return innermost
	}
	for _, depth := range []int{1, 2, 6, 7, 8, 9, 10, 11} {
		run(fmt.Sprintf("%d messages in each other", depth), tx(nested(depth, pack(send))))
	}
	many := func(count int) *codectypes.Any {
		messages := make([]*codectypes.Any, count)
		for i := range messages {
			messages[i] = pack(send)
		}
		return pack(&authz.MsgExec{Grantee: account.String(), Msgs: messages})
	}
	for _, count := range []int{0, 98, 99, 100, 101} {
		run(fmt.Sprintf("%d messages in one", count), tx(many(count)))
	}
	run("a message in another with no type", tx(nested(1, raw("", ""))))
	run("a message in another with an unknown type", tx(nested(1, raw("/x", ""))))
	run("a message in another with a type that is no message", tx(nested(1, raw("/cosmos.crypto.secp256k1.PubKey", ""))))
	run("a message in another that is a broken payment", tx(nested(1, raw(sendURL, "x"))))
	run("a grant without its grant", tx(pack(&authz.MsgGrant{Granter: account.String(), Grantee: user})))
	run("a proposal with an unknown message", tx(pack(&govv1.MsgSubmitProposal{Messages: []*codectypes.Any{raw("/x", "")}, Proposer: account.String()})))
	run("a proposal with an empty message", tx(pack(&govv1.MsgSubmitProposal{Messages: []*codectypes.Any{raw("", "")}, Proposer: account.String()})))
	run("a new validator without a key", tx(pack(&staking.MsgCreateValidator{ValidatorAddress: sdk.ValAddress(account).String()})))
	run("a validator's change by nobody", tx(pack(&staking.MsgEditValidator{})))
	for _, url := range known {
		run("nothing of the type "+url, tx(raw(url, "")))
		run("garbage of the type "+url, tx(raw(url, "\x0a")))
	}
	receive("another encoding", "channel-1", icatypes.InterchainAccountPacketData{Type: icatypes.EXECUTE_TX, Data: tx(pack(send))}.GetBytes())
	receive("no packet data", "channel-0", nil)
	for _, data := range []string{"x", "{}", "[]", "null", `{"type":0}`, `{"type":1}`, `{"type":2}`, `{"type":"TYPE_EXECUTE_TX"}`, `{"type":"x"}`, `{"type":1,"data":"!"}`, `{"type":1,"data":"eA"}`, `{"type":1,"data":"eA=="}`, `{"type":1,"other":1}`, `{"type":1} x`, `{"data":"eA==","memo":1,"type":1}`} {
		receive("the packet data "+data, "channel-0", []byte(data))
	}
	inJSON := func(name string, data string) {
		receive("in JSON "+name, "channel-2", icatypes.InterchainAccountPacketData{Type: icatypes.EXECUTE_TX, Data: []byte(data)}.GetBytes())
	}
	asJSON := func(messages ...proto.Message) string {
		bz, err := icatypes.SerializeCosmosTx(app.AppCodec(), messages, icatypes.EncodingProto3JSON)
		require.NoError(t, err)
		return string(bz)
	}
	payment := asJSON(send)
	inJSON("a payment", payment)
	inJSON("two payments", asJSON(send, send))
	inJSON("a payment by another", asJSON(bank.NewMsgSend(authtypes.NewModuleAddress("other"), account, coins)))
	inJSON("a payment that is too large", asJSON(send, bank.NewMsgSend(account, account, sdk.NewCoins(sdk.NewInt64Coin("stake", 1<<60)))))
	inJSON("a payment in another", asJSON(&authz.MsgExec{Grantee: account.String(), Msgs: []*codectypes.Any{pack(send)}}))
	inJSON("a payment with spaces", " "+strings.ReplaceAll(payment, ":", " : "))
	inJSON("a payment with its amount written otherwise", strings.Replace(payment, `"5"`, `"05"`, 1))
	inJSON("a payment without an amount", strings.Replace(payment, `,"amount":[{"denom":"stake","amount":"5"}]`, "", 1))
	inJSON("a payment with other names", strings.Replace(payment, "from_address", "fromAddress", 1))
	inJSON("no messages", `{"messages":[]}`)
	inJSON("an empty message", `{"messages":[null]}`)
	inJSON("a payment and an empty message", strings.Replace(payment, "]}", "]},null]}", 1))
	inJSON("a nil in a list", `{"messages":[{"@type":"/cosmos.gov.v1.MsgVoteWeighted","options":[null]}]}`)
	inJSON("a removed message", `{"messages":[{"@type":"/interchain_security.ccv.provider.v1.MsgOptIn"}]}`)
	r.save()
}
