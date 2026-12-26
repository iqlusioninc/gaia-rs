// Writes connections.json, which a test in src/ibc/light_clients.rs repeats:
// what Gaia does with connections and channels of IBC v1 through light clients
// in CosmWasm, and through the localhost client. In a checkout of Gaia v29.2.1,
// put this file and client_code_test.go into a directory of their own below app/
// and run
//
//	OUT=<path of connections.json> go test -run Connections ./app/<directory>/
package clientcode

import (
	"bytes"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"os"
	"sort"
	"strings"
	"testing"
	"time"

	"github.com/cosmos/gogoproto/proto"
	"github.com/stretchr/testify/require"

	"cosmossdk.io/core/header"
	errorsmod "cosmossdk.io/errors"
	storetypes "cosmossdk.io/store/types"

	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"

	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	ibcwasm "github.com/cosmos/ibc-go/modules/light-clients/08-wasm/v10/types"
	controller "github.com/cosmos/ibc-go/v10/modules/apps/27-interchain-accounts/controller/types"
	icatypes "github.com/cosmos/ibc-go/v10/modules/apps/27-interchain-accounts/types"
	transfer "github.com/cosmos/ibc-go/v10/modules/apps/transfer/types"
	clientv1 "github.com/cosmos/ibc-go/v10/modules/core/02-client/types"
	connection "github.com/cosmos/ibc-go/v10/modules/core/03-connection/types"
	channel "github.com/cosmos/ibc-go/v10/modules/core/04-channel/types"
	commitment "github.com/cosmos/ibc-go/v10/modules/core/23-commitment/types"
	host "github.com/cosmos/ibc-go/v10/modules/core/24-host"
	tm "github.com/cosmos/ibc-go/v10/modules/light-clients/07-tendermint"

	"github.com/cosmos/gaia/v29/app/helpers"
)

func checksumOf(code []byte) []byte {
	sum := sha256.Sum256(code)
	return sum[:]
}

func TestConnections(t *testing.T) {
	const now = 1700000000
	stores := append([]string{"icahost", "icacontroller", "ratelimit"}, stores...)
	app := helpers.Setup(t)
	start := app.BaseApp.NewUncachedContext(false, cmtproto.Header{Height: 100, Time: time.Unix(now, 0).UTC(), ChainID: "gaia-app", NextValidatorsHash: bytes.Repeat([]byte{7}, 32)})
	start = start.WithHeaderInfo(header.Info{Height: 100, Time: start.BlockTime(), ChainID: "gaia-app"})
	module := func(name string) sdk.AccAddress { return authtypes.NewModuleAddress(name) }
	user, relayer, gov := module("user").String(), module("relayer").String(), module("gov").String()
	clients, connections, channels := app.IBCKeeper.ClientKeeper, app.IBCKeeper.ConnectionKeeper, app.IBCKeeper.ChannelKeeper

	dump := func(ctx sdk.Context) map[string][]byte {
		all := map[string][]byte{}
		for _, name := range stores {
			it := ctx.KVStore(app.GetKey(name)).Iterator(nil, nil)
			for ; it.Valid(); it.Next() {
				all[name+"|"+string(it.Key())] = append([]byte{}, it.Value()...)
			}
			it.Close()
		}
		return all
	}
	kvs := func(from, to map[string][]byte) []KV {
		out := []KV{}
		add := func(k string, v []byte) {
			n, key, _ := strings.Cut(k, "|")
			out = append(out, KV{n, []byte(key), v})
		}
		for k, v := range to {
			if old, ok := from[k]; !ok || string(old) != string(v) {
				add(k, v)
			}
		}
		for k := range from {
			if _, ok := to[k]; !ok {
				add(k, nil)
			}
		}
		sort.Slice(out, func(i, j int) bool {
			return out[i].Store+string(out[i].Key) < out[j].Store+string(out[j].Key)
		})
		return out
	}

	// Clients with contracts that agree with everything, or not
	coins := sdk.NewCoins(sdk.NewInt64Coin("stake", 1_000_000))
	require.NoError(t, app.BankKeeper.MintCoins(start, "mint", coins))
	require.NoError(t, app.BankKeeper.SendCoinsFromModuleToAccount(start, "mint", module("user"), coins))
	const fine = `{"ok":{"messages":[],"attributes":[],"events":[],"data":null}}`
	answer := func(status string) string {
		text := fmt.Sprintf(`{"status":%q,"timestamp":%d}`, status, (now-10)*int64(1e9))
		return `{"ok":"` + base64.StdEncoding.EncodeToString([]byte(text)) + `"}`
	}
	height := clientv1.NewHeight(0, 50)
	codes := [][]byte{}
	client := func(id string, contract Contract, isStored bool, latest clientv1.Height) {
		code := contract.code()
		codes = append(codes, code)
		checksum := checksumOf(code)
		clients.SetClientState(start, id, &ibcwasm.ClientState{Data: []byte("data"), Checksum: checksum, LatestHeight: latest})
		if isStored {
			require.NoError(t, app.WasmClientKeeper.GetChecksums().Set(start, checksum))
		}
	}
	accepting := Contract{response: fine, answer: answer("Active"), records: "message"}
	client("08-wasm-0", accepting, true, height)
	client("08-wasm-1", Contract{response: `{"error":"no such <proof>"}`, answer: answer("Active")}, true, height)
	client("08-wasm-2", Contract{response: fine, answer: answer("Frozen")}, true, height)
	client("08-wasm-3", Contract{response: `{"error":"other"}`, answer: answer("Expired")}, false, height)
	client("08-wasm-4", accepting, true, clientv1.ZeroHeight())
	client("08-wasm-5", Contract{response: `{"ok":{"messages":[],"attributes":[],"events":[],"data":"AQ=="}}`, answer: answer("Active")}, true, height)
	hash := bytes.Repeat([]byte{1}, 32)
	clients.SetClientState(start, "07-tendermint-0", tm.NewClientState("other-0", tm.DefaultTrustLevel, 14*24*time.Hour, 21*24*time.Hour, time.Minute, height, commitment.GetSDKSpecs(), nil))
	consensus := tm.NewConsensusState(start.BlockTime().Add(-10*time.Second), commitment.NewMerkleRoot(hash), hash)
	clients.SetClientConsensusState(start, "07-tendermint-0", height, consensus)
	store := clients.ClientStore(start, "07-tendermint-0")
	tm.SetProcessedTime(store, height, uint64(now-5)*1e9)
	tm.SetProcessedHeight(store, height, clientv1.NewHeight(0, 99))
	tm.SetIterationKey(store, height)
	ids := []string{"08-wasm-0", "08-wasm-1", "08-wasm-2", "08-wasm-3", "08-wasm-4", "08-wasm-5", "08-wasm-9", "07-tendermint-0", "09-localhost"}

	base := dump(start)
	ctx, _ := start.CacheContext()
	cases := []Case{}
	// Runs a message after a change. The state stays unless it is reset.
	after := func(name string, msg proto.Message, change func(sdk.Context)) {
		value, err := proto.Marshal(msg)
		require.NoError(t, err)
		kind := "/" + proto.MessageName(msg)
		previous := dump(ctx)
		change(ctx)
		before := dump(ctx)
		c := Case{Name: name, Type: kind, Value: value, Events: [][]any{}, Before: kvs(previous, before)}
		cached, write := ctx.CacheContext()
		cached = cached.WithGasMeter(storetypes.NewInfiniteGasMeter()).WithEventManager(sdk.NewEventManager())
		func() {
			defer func() {
				if r := recover(); r != nil {
					c.Error = []any{"undefined", 111222, fmt.Sprint(r)}
				}
			}()
			var decoded sdk.Msg
			require.NoError(t, app.InterfaceRegistry().UnpackAny(&codectypes.Any{TypeUrl: kind, Value: value}, &decoded), name)
			res, err := app.MsgServiceRouter().Handler(decoded)(cached, decoded)
			c.Gas = cached.GasMeter().GasConsumed()
			if err != nil {
				space, code, _ := errorsmod.ABCIInfo(err, true)
				c.Error = []any{space, code, err.Error()}
				return
			}
			for _, e := range res.Events {
				attributes := [][]string{}
				for _, a := range e.Attributes {
					attributes = append(attributes, []string{a.Key, a.Value})
				}
				c.Events = append(c.Events, []any{e.Type, attributes})
			}
			write()
		}()
		c.Changes = kvs(before, dump(ctx))
		cases = append(cases, c)
	}
	reset := func() {
		cases[len(cases)-1].Reset = true
		ctx, _ = start.CacheContext()
	}
	nothing := func(sdk.Context) {}
	run := func(name string, msg proto.Message) { after(name, msg, nothing) }
	once := func(name string, msg proto.Message, change func(sdk.Context)) { after(name, msg, change); reset() }
	for i, code := range codes {
		once(fmt.Sprintf("store %d", i), ibcwasm.NewMsgStoreCode(gov, code), func(ctx sdk.Context) {
			require.NoError(t, app.WasmClientKeeper.GetChecksums().Remove(ctx, checksumOf(code)))
		})
	}

	// Every step with every client, on its own
	prefix := commitment.NewMerklePrefix([]byte("ibc"))
	proof := []byte{1}
	versions := connection.GetCompatibleVersions()
	other := connection.NewCounterparty("07-tendermint-7", "connection-7", prefix)
	data := func(memo string) []byte {
		return transfer.NewFungibleTokenPacketData("stake", "5", user, "receiver", memo).GetBytes()
	}
	incoming := transfer.NewFungibleTokenPacketData("uosmo", "5", "sender", user, "").GetBytes()
	for _, id := range ids {
		link := "connection-0"
		connect := func(state connection.State, delay uint64) func(sdk.Context) {
			return func(ctx sdk.Context) {
				if id != "09-localhost" {
					connections.SetConnection(ctx, link, connection.NewConnectionEnd(state, id, other, versions, delay))
				}
			}
		}
		if id == "09-localhost" {
			link = "connection-localhost"
		}
		open := func(state channel.State, order channel.Order, delay uint64) func(sdk.Context) {
			return func(ctx sdk.Context) {
				connect(connection.OPEN, delay)(ctx)
				channels.SetChannel(ctx, "transfer", "channel-0", channel.NewChannel(state, order, channel.NewCounterparty("transfer", "channel-7"), []string{link}, "ics20-1"))
				channels.SetNextSequenceSend(ctx, "transfer", "channel-0", 3)
				channels.SetNextSequenceRecv(ctx, "transfer", "channel-0", 2)
				channels.SetNextSequenceAck(ctx, "transfer", "channel-0", 2)
			}
		}
		if id != "09-localhost" {
			init := connection.NewMsgConnectionOpenInit(id, "07-tendermint-7", prefix, versions[0], 0, user)
			once(id+": connection init", init, nothing)
			try := connection.NewMsgConnectionOpenTry(id, "connection-7", "07-tendermint-7", prefix, versions, 7, proof, height, user)
			once(id+": connection try", try, nothing)
			ack := connection.NewMsgConnectionOpenAck("connection-0", "connection-7", proof, height, versions[0], user)
			once(id+": connection ack", ack, connect(connection.INIT, 7))
			confirm := connection.NewMsgConnectionOpenConfirm("connection-0", proof, height, user)
			once(id+": connection confirm", confirm, connect(connection.TRYOPEN, 7))
			high := *try
			high.ProofHeight = clientv1.NewHeight(1, 2)
			once(id+": connection try, too high", &high, nothing)
			bare := *try
			bare.Counterparty.Prefix = commitment.NewMerklePrefix([]byte("a\xffb"))
			once(id+": connection try, odd prefix", &bare, nothing)
		}
		for _, order := range []channel.Order{channel.UNORDERED, channel.ORDERED} {
			what := id + ": " + order.String() + " "
			once(what+"channel init", channel.NewMsgChannelOpenInit("transfer", "ics20-1", order, []string{link}, "transfer", user), connect(connection.OPEN, 0))
			once(what+"channel try", channel.NewMsgChannelOpenTry("transfer", "ics20-1", order, []string{link}, "transfer", "channel-7", "ics20-1", proof, height, user), connect(connection.OPEN, 0))
			once(what+"channel ack", channel.NewMsgChannelOpenAck("transfer", "channel-0", "channel-7", "ics20-1", proof, height, user), open(channel.INIT, order, 0))
			once(what+"channel confirm", channel.NewMsgChannelOpenConfirm("transfer", "channel-0", proof, height, user), open(channel.TRYOPEN, order, 0))
			once(what+"channel close", channel.NewMsgChannelCloseConfirm("transfer", "channel-0", proof, height, user), open(channel.OPEN, order, 0))
			delays := []uint64{0}
			if id == "08-wasm-0" {
				// The contract stores what it is told about them.
				delays = []uint64{0, 1, 30e9, 30e9 + 1, 1<<53 + 1, 1<<64 - 1}
			} else if id == "07-tendermint-0" {
				delays = []uint64{0, 30e9}
			}
			for _, delay := range delays {
				step := fmt.Sprintf("%s, delay %d: ", what, delay)
				ready := open(channel.OPEN, order, delay)
				sent := channel.NewPacket(data(""), 2, "transfer", "channel-0", "transfer", "channel-7", clientv1.NewHeight(0, 40), 0)
				pending := func(ctx sdk.Context) {
					ready(ctx)
					channels.SetPacketCommitment(ctx, "transfer", "channel-0", 2, channel.CommitPacket(sent))
					require.NoError(t, app.BankKeeper.SendCoins(ctx, module("user"), transfer.GetEscrowAddress("transfer", "channel-0"), sdk.NewCoins(sdk.NewInt64Coin("stake", 5))))
					app.TransferKeeper.SetTotalEscrowForDenom(ctx, sdk.NewInt64Coin("stake", 5))
				}
				received := channel.NewPacket(incoming, 2, "transfer", "channel-7", "transfer", "channel-0", clientv1.NewHeight(0, 400), 0)
				once(step+"receive", channel.NewMsgRecvPacket(received, proof, height, relayer), ready)
				good := channel.NewResultAcknowledgement([]byte{1}).Acknowledgement()
				once(step+"acknowledge", channel.NewMsgAcknowledgement(sent, good, proof, height, relayer), pending)
				once(step+"time out", channel.NewMsgTimeout(sent, 2, proof, height, relayer), pending)
				once(step+"time out on close", channel.NewMsgTimeoutOnClose(sent, 2, proof, proof, height, relayer), pending)
				if delay > 1 {
					continue
				}
				for _, blockTime := range []uint64{0, 1} {
					set := func(ctx sdk.Context) {
						ready(ctx)
						connections.SetParams(ctx, connection.NewParams(blockTime))
					}
					once(fmt.Sprintf("%sreceive with block time %d", step, blockTime), channel.NewMsgRecvPacket(received, proof, height, relayer), set)
				}
				once(step+"receive, too high", channel.NewMsgRecvPacket(received, proof, clientv1.NewHeight(0, 51), relayer), ready)
				once(step+"time out too early", channel.NewMsgTimeout(sent, 2, proof, clientv1.NewHeight(0, 39), relayer), pending)
				failed := channel.NewErrorAcknowledgement(transfer.ErrInvalidAmount).Acknowledgement()
				once(step+"acknowledge an error", channel.NewMsgAcknowledgement(sent, failed, proof, height, relayer), pending)
				send := func(name string, timeout clientv1.Height, at uint64) {
					once(step+"send "+name, transfer.NewMsgTransfer("transfer", "channel-0", sdk.NewInt64Coin("stake", 5), user, "receiver", timeout, at, ""), ready)
				}
				send("", clientv1.NewHeight(0, 400), 0)
				send("with a time", clientv1.ZeroHeight(), uint64(now+9)*1e9)
				send("too late", clientv1.NewHeight(0, 50), 0)
				send("with a late time", clientv1.ZeroHeight(), uint64(now-10)*1e9)
			}
		}
		once(id+": account", controller.NewMsgRegisterInterchainAccount(link, user, "", channel.ORDERED), connect(connection.OPEN, 0))
		port, err := icatypes.NewControllerPortID(user)
		require.NoError(t, err)
		once(id+": send for an account", controller.NewMsgSendTx(user, link, 100, icatypes.InterchainAccountPacketData{Type: icatypes.EXECUTE_TX, Data: []byte("data")}), func(ctx sdk.Context) {
			connect(connection.OPEN, 0)(ctx)
			channels.SetChannel(ctx, port, "channel-0", channel.NewChannel(channel.OPEN, channel.ORDERED, channel.NewCounterparty("icahost", "channel-7"), []string{link}, "x"))
			channels.SetNextSequenceSend(ctx, port, "channel-0", 1)
			app.ICAControllerKeeper.SetActiveChannelID(ctx, link, port, "channel-0")
		})
		metadata := icatypes.NewDefaultMetadataString("connection-7", link)
		once(id+": host an account", channel.NewMsgChannelOpenTry("icahost", metadata, channel.ORDERED, []string{link}, "icacontroller-x", "channel-7", metadata, proof, height, user), connect(connection.OPEN, 0))
	}

	// Channels and packets in states that do not fit
	{
		change := func(changes ...func(sdk.Context)) func(sdk.Context) {
			return func(ctx sdk.Context) {
				for _, change := range changes {
					change(ctx)
				}
			}
		}
		connect := func(edit func(*connection.ConnectionEnd)) func(sdk.Context) {
			return func(ctx sdk.Context) {
				end := connection.NewConnectionEnd(connection.OPEN, "08-wasm-0", other, versions, 0)
				edit(&end)
				connections.SetConnection(ctx, "connection-0", end)
			}
		}
		same := func(*connection.ConnectionEnd) {}
		open := func(edit func(*channel.Channel)) func(sdk.Context) {
			return func(ctx sdk.Context) {
				end := channel.NewChannel(channel.OPEN, channel.UNORDERED, channel.NewCounterparty("transfer", "channel-7"), []string{"connection-0"}, "ics20-1")
				edit(&end)
				channels.SetChannel(ctx, "transfer", "channel-0", end)
			}
		}
		out := channel.NewPacket(data(""), 2, "transfer", "channel-0", "transfer", "channel-7", clientv1.NewHeight(0, 40), 0)
		in := channel.NewPacket(incoming, 2, "transfer", "channel-7", "transfer", "channel-0", clientv1.NewHeight(0, 400), 0)
		pending := func(ctx sdk.Context) {
			channels.SetPacketCommitment(ctx, "transfer", "channel-0", 2, channel.CommitPacket(out))
		}
		numbers := func(n uint64) func(sdk.Context) {
			return func(ctx sdk.Context) {
				channels.SetNextSequenceSend(ctx, "transfer", "channel-0", n)
				channels.SetNextSequenceRecv(ctx, "transfer", "channel-0", n)
				channels.SetNextSequenceAck(ctx, "transfer", "channel-0", n)
			}
		}
		good := channel.NewResultAcknowledgement([]byte{1}).Acknowledgement()
		receive := channel.NewMsgRecvPacket(in, proof, height, relayer)
		messages := map[string]proto.Message{
			"connection ack":     connection.NewMsgConnectionOpenAck("connection-0", "connection-7", proof, height, versions[0], user),
			"connection confirm": connection.NewMsgConnectionOpenConfirm("connection-0", proof, height, user),
			"init":               channel.NewMsgChannelOpenInit("transfer", "ics20-1", channel.UNORDERED, []string{"connection-0"}, "transfer", user),
			"try":                channel.NewMsgChannelOpenTry("transfer", "ics20-1", channel.UNORDERED, []string{"connection-0"}, "transfer", "channel-7", "ics20-1", proof, height, user),
			"ack":                channel.NewMsgChannelOpenAck("transfer", "channel-0", "channel-7", "ics20-1", proof, height, user),
			"confirm":            channel.NewMsgChannelOpenConfirm("transfer", "channel-0", proof, height, user),
			"close":              channel.NewMsgChannelCloseConfirm("transfer", "channel-0", proof, height, user),
			"close init":         channel.NewMsgChannelCloseInit("transfer", "channel-0", user),
			"send":               transfer.NewMsgTransfer("transfer", "channel-0", sdk.NewInt64Coin("stake", 5), user, "receiver", clientv1.NewHeight(0, 400), 0, ""),
			"receive":            receive,
			"acknowledge":        channel.NewMsgAcknowledgement(out, good, proof, height, relayer),
			"time out":           channel.NewMsgTimeout(out, 2, proof, height, relayer),
			"time out, received": channel.NewMsgTimeout(out, 3, proof, height, relayer),
			"on close":           channel.NewMsgTimeoutOnClose(out, 2, proof, proof, height, relayer),
			"on close, received": channel.NewMsgTimeoutOnClose(out, 3, proof, proof, height, relayer),
		}
		names := []string{}
		for name := range messages {
			names = append(names, name)
		}
		sort.Strings(names)
		normal := change(connect(same), open(func(*channel.Channel) {}), pending, numbers(2))
		ordered := open(func(c *channel.Channel) { c.Ordering = channel.ORDERED })
		none := func(kind string, key []byte) func(sdk.Context) {
			return func(ctx sdk.Context) { ctx.KVStore(app.GetKey(kind)).Delete(key) }
		}
		states := map[string]func(sdk.Context){
			"normal":         normal,
			"no connection":  change(normal, none("ibc", host.ConnectionKey("connection-0"))),
			"no channel":     change(normal, none("ibc", host.ChannelKey("transfer", "channel-0"))),
			"no packet":      change(normal, none("ibc", host.PacketCommitmentKey("transfer", "channel-0", 2))),
			"another packet": change(normal, func(ctx sdk.Context) { channels.SetPacketCommitment(ctx, "transfer", "channel-0", 2, hash) }),
			"two versions": change(normal, connect(func(c *connection.ConnectionEnd) {
				c.Versions = append(c.Versions, connection.NewVersion("2", []string{"a \"b\""}))
			})),
			"no versions": change(normal, connect(func(c *connection.ConnectionEnd) { c.Versions = nil })),
			"only ordered": change(normal, connect(func(c *connection.ConnectionEnd) {
				c.Versions = []*connection.Version{connection.NewVersion("1", []string{"ORDER_ORDERED"})}
			})),
			"another prefix":             change(normal, connect(func(c *connection.ConnectionEnd) { c.Counterparty.Prefix = commitment.MerklePrefix{} })),
			"an ordered channel":         change(normal, ordered),
			"later numbers":              change(normal, ordered, numbers(5)),
			"earlier numbers":            change(normal, ordered, numbers(1)),
			"another port":               change(normal, open(func(c *channel.Channel) { c.Counterparty.PortId = "other" })),
			"another channel over there": change(normal, open(func(c *channel.Channel) { c.Counterparty.ChannelId = "channel-9" })),
			"received":                   change(normal, func(ctx sdk.Context) { channels.SetPacketReceipt(ctx, "transfer", "channel-0", 2) }),
			"acknowledged":               change(normal, func(ctx sdk.Context) { channels.SetPacketAcknowledgement(ctx, "transfer", "channel-0", 2, hash) }),
			"no numbers": change(normal, ordered, none("ibc", host.NextSequenceSendKey("transfer", "channel-0")),
				none("ibc", host.NextSequenceRecvKey("transfer", "channel-0")), none("ibc", host.NextSequenceAckKey("transfer", "channel-0"))),
		}
		for _, state := range []connection.State{connection.UNINITIALIZED, connection.INIT, connection.TRYOPEN} {
			states["connection "+state.String()] = change(normal, connect(func(c *connection.ConnectionEnd) { c.State = state }))
		}
		for _, state := range []channel.State{channel.UNINITIALIZED, channel.INIT, channel.TRYOPEN, channel.CLOSED} {
			states["channel "+state.String()] = change(normal, open(func(c *channel.Channel) { c.State = state }))
		}
		kinds := []string{}
		for kind := range states {
			kinds = append(kinds, kind)
		}
		sort.Strings(kinds)
		for _, kind := range kinds {
			for _, name := range names {
				once(kind+": "+name, messages[name], states[kind])
			}
		}
		for i, timeout := range []channel.Timeout{
			channel.NewTimeout(clientv1.NewHeight(0, 100), 0), channel.NewTimeout(clientv1.NewHeight(0, 99), uint64(now)*1e9), channel.NewTimeout(clientv1.NewHeight(0, 101), uint64(now)*1e9),
			channel.NewTimeoutWithTimestamp(uint64(now) * 1e9), channel.NewTimeoutWithTimestamp(uint64(now)*1e9 + 1),
		} {
			late := *receive
			late.Packet.TimeoutHeight, late.Packet.TimeoutTimestamp = timeout.Height, timeout.Timestamp
			once(fmt.Sprintf("receive with timeout %d", i), &late, normal)
			sent := out
			sent.TimeoutHeight, sent.TimeoutTimestamp = timeout.Height, timeout.Timestamp
			once(fmt.Sprintf("time out with timeout %d", i), channel.NewMsgTimeout(sent, 2, proof, height, relayer), normal)
		}
		odd := connection.NewVersion("1", []string{"ORDER_\"X\"", "é"})
		once("connection ack with another version", connection.NewMsgConnectionOpenAck("connection-0", "connection-7", proof, height, odd, user), connect(func(c *connection.ConnectionEnd) { c.State = connection.INIT }))
		once("connection init with another version", connection.NewMsgConnectionOpenInit("08-wasm-0", "07-tendermint-7", prefix, odd, 0, user), nothing)
		once("connection try with another version", connection.NewMsgConnectionOpenTry("08-wasm-0", "connection-7", "07-tendermint-7", prefix, []*connection.Version{odd}, 7, proof, height, user), nothing)
	}

	// A chain with itself
	const link = "connection-localhost"
	local := func(order channel.Order) {
		what := "local " + order.String() + ": "
		at := clientv1.NewHeight(0, 100)
		init := channel.NewMsgChannelOpenInit("transfer", "ics20-1", channel.UNORDERED, []string{link}, "transfer", user)
		run(what+"init", init)
		try := channel.NewMsgChannelOpenTry("transfer", "ics20-1", channel.UNORDERED, []string{link}, "transfer", "channel-0", "ics20-1", proof, at, user)
		for i, bad := range [][]byte{{2}, {}, {1, 1}, []byte("text"), {0xff}} {
			wrong := *try
			wrong.ProofInit = bad
			run(fmt.Sprintf("%stry with proof %d", what, i), &wrong)
		}
		wrong := *try
		wrong.CounterpartyVersion = "ics20-2"
		run(what+"try with another version", &wrong)
		wrong = *try
		wrong.Channel.Counterparty.ChannelId = "channel-5"
		run(what+"try with no such channel", &wrong)
		run(what+"try", try)
		run(what+"ack", channel.NewMsgChannelOpenAck("transfer", "channel-0", "channel-1", "ics20-1", proof, at, user))
		run(what+"confirm", channel.NewMsgChannelOpenConfirm("transfer", "channel-1", proof, at, user))
		timeout := uint64(now+100) * 1e9
		// Transfers cannot open an ordered channel, but use one.
		reorder := func(ctx sdk.Context) {
			for _, id := range []string{"channel-0", "channel-1"} {
				end, _ := channels.GetChannel(ctx, "transfer", id)
				end.Ordering = order
				channels.SetChannel(ctx, "transfer", id, end)
			}
		}
		for i := 0; i < 3; i++ {
			after(fmt.Sprintf("%ssend %d", what, i), transfer.NewMsgTransfer("transfer", "channel-0", sdk.NewInt64Coin("stake", 5), user, relayer, clientv1.ZeroHeight(), timeout, ""), reorder)
		}
		packet := func(n uint64) channel.Packet {
			data := transfer.NewFungibleTokenPacketData("stake", "5", user, relayer, "").GetBytes()
			return channel.NewPacket(data, n, "transfer", "channel-0", "transfer", "channel-1", clientv1.ZeroHeight(), timeout)
		}
		run(what+"receive what was not sent", channel.NewMsgRecvPacket(packet(4), proof, at, relayer))
		run(what+"receive", channel.NewMsgRecvPacket(packet(1), proof, at, relayer))
		run(what+"receive again", channel.NewMsgRecvPacket(packet(1), proof, at, relayer))
		good := channel.NewResultAcknowledgement([]byte{1}).Acknowledgement()
		failed := channel.NewErrorAcknowledgement(transfer.ErrInvalidAmount).Acknowledgement()
		run(what+"acknowledge something else", channel.NewMsgAcknowledgement(packet(1), failed, proof, at, relayer))
		run(what+"acknowledge what was not received", channel.NewMsgAcknowledgement(packet(2), good, proof, at, relayer))
		run(what+"acknowledge", channel.NewMsgAcknowledgement(packet(1), good, proof, at, relayer))
		run(what+"time out too early", channel.NewMsgTimeout(packet(2), 2, proof, at, relayer))
		run(what+"time out on close, not closed", channel.NewMsgTimeoutOnClose(packet(2), 2, proof, proof, at, relayer))
		late := packet(3)
		late.TimeoutTimestamp = uint64(now) * 1e9
		after(what+"time out what was received", channel.NewMsgTimeout(late, 3, proof, at, relayer), func(ctx sdk.Context) {
			channels.SetPacketCommitment(ctx, "transfer", "channel-0", 3, channel.CommitPacket(late))
			channels.SetPacketReceipt(ctx, "transfer", "channel-1", 3)
		})
		after(what+"time out", channel.NewMsgTimeout(late, 2, proof, at, relayer), func(ctx sdk.Context) {
			ctx.KVStore(app.GetKey("ibc")).Delete(host.PacketReceiptKey("transfer", "channel-1", 3))
		})
		after(what+"time out on close", channel.NewMsgTimeoutOnClose(packet(2), 2, proof, proof, at, relayer), func(ctx sdk.Context) {
			end, _ := channels.GetChannel(ctx, "transfer", "channel-1")
			end.State = channel.CLOSED
			channels.SetChannel(ctx, "transfer", "channel-1", end)
		})
		run(what+"close", channel.NewMsgChannelCloseConfirm("transfer", "channel-0", proof, at, relayer))
		reset()
	}
	local(channel.UNORDERED)
	local(channel.ORDERED)

	ok := map[string]int{}
	for _, c := range cases {
		if c.Error == nil {
			ok[c.Type]++
		}
	}
	fmt.Println(len(cases), "cases, that succeed:", ok)
	var out bytes.Buffer
	lines := func(name string, n int, line func(int) any) {
		fmt.Fprintf(&out, "%q:[", name)
		for i := 0; i < n; i++ {
			if i > 0 {
				out.WriteString(",")
			}
			out.WriteString("\n")
			bz, err := json.Marshal(line(i))
			require.NoError(t, err)
			out.Write(bz)
		}
		out.WriteString("\n]")
	}
	state := kvs(nil, base)
	out.WriteString("{")
	lines("state", len(state), func(i int) any { return state[i] })
	out.WriteString(",")
	lines("cases", len(cases), func(i int) any { return cases[i] })
	out.WriteString("}\n")
	require.NoError(t, os.WriteFile(os.Getenv("OUT"), out.Bytes(), 0o644))
}
