// Writes packets_v2.json, which a test in src/ibc_v2.rs repeats: what Gaia does
// with packets of IBC v2 to and from a made-up chain. In a checkout of Gaia
// v29.2.1, put this file and limits_test.go into a directory of its own below app/ and run it with
// the version of Go in Gaia's Dockerfile:
//
//	OUT=<path of packets_v2.json> GOTOOLCHAIN=go1.26.11 go test ./app/<directory>/
package packetsv2

import (
	"bytes"
	"encoding/json"
	"fmt"
	"math/big"
	"os"
	"regexp"
	"sort"
	"strings"
	"testing"
	"time"

	dbm "github.com/cosmos/cosmos-db"
	"github.com/stretchr/testify/require"

	"cosmossdk.io/core/header"
	errorsmod "cosmossdk.io/errors"
	"cosmossdk.io/log"
	"cosmossdk.io/math"
	"cosmossdk.io/store/metrics"
	"cosmossdk.io/store/rootmulti"
	storetypes "cosmossdk.io/store/types"

	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"
	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	"github.com/cosmos/gogoproto/proto"
	ratelimit "github.com/cosmos/ibc-apps/modules/rate-limiting/v10/types"
	transfer "github.com/cosmos/ibc-go/v10/modules/apps/transfer/types"
	client "github.com/cosmos/ibc-go/v10/modules/core/02-client/types"
	clientv2 "github.com/cosmos/ibc-go/v10/modules/core/02-client/v2/types"
	channel "github.com/cosmos/ibc-go/v10/modules/core/04-channel/v2/types"
	commitment "github.com/cosmos/ibc-go/v10/modules/core/23-commitment/types"
	host "github.com/cosmos/ibc-go/v10/modules/core/24-host/v2"
	tm "github.com/cosmos/ibc-go/v10/modules/light-clients/07-tendermint"

	"github.com/cosmos/gaia/v29/app/helpers"
)

type KV struct {
	Store string `json:"store"`
	Key   []byte `json:"key"`
	Value []byte `json:"value"`
}

type Case struct {
	Name    string  `json:"name"`
	Type    string  `json:"type"`
	Value   []byte  `json:"value"`
	Error   []any   `json:"error"`
	Gas     uint64  `json:"gas"`
	Events  [][]any `json:"events"`
	Before  []KV    `json:"before,omitempty"`
	Changes []KV    `json:"changes"`
	Reset   bool    `json:"reset"`
	// What happens with less gas than it takes
	Limits []Limited `json:"limits,omitempty"`
}

var stores = []string{"acc", "bank", "ibc", "transfer", "ratelimit"}

// Some errors have where a number is in Go's memory. Those of protobuf have one
// of two kinds of space.
var address = regexp.MustCompile(` got \{\d+\}:`)

const now = 1700000000

func TestFixtures(t *testing.T) {
	app := helpers.Setup(t)
	ctx := app.BaseApp.NewUncachedContext(false, cmtproto.Header{Height: 100, Time: time.Unix(now, 0).UTC(), ChainID: "gaia-app", NextValidatorsHash: bytes.Repeat([]byte{7}, 32)})
	ctx = ctx.WithHeaderInfo(header.Info{Height: 100, Time: ctx.BlockTime(), ChainID: "gaia-app"})
	module := func(name string) sdk.AccAddress { return authtypes.NewModuleAddress(name) }
	relayer, user, gov := module("relayer").String(), module("user").String(), module("gov").String()
	keeper := app.IBCKeeper.ChannelKeeperV2
	// The client here, the one on the other chain, and one that is not connected.
	const own, other, alone = "07-tendermint-0", "07-tendermint-7", "07-tendermint-1"
	run := func(msg sdk.Msg) {
		_, err := app.MsgServiceRouter().Handler(msg)(ctx, msg)
		require.NoError(t, err)
	}

	// Data in all the forms
	type Data = transfer.FungibleTokenPacketData
	type Form struct {
		name, version, encoding string
		value                   []byte
	}
	form := func(name string, d Data) Form { return Form{name, "ics20-1", transfer.EncodingJSON, d.GetBytes()} }
	with := func(sender, receiver string, change func(*Data)) Data {
		d := Data{Denom: "stake", Amount: "100", Sender: sender, Receiver: receiver}
		change(&d)
		return d
	}
	forms := func(sender, receiver string) []Form {
		all := []Form{}
		add := func(name string, change func(*Data)) { all = append(all, form(name, with(sender, receiver, change))) }
		add("plain", func(*Data) {})
		add("memo", func(d *Data) { d.Memo = `<a> "b" & é` })
		add("own voucher", func(d *Data) { d.Denom = "transfer/" + own + "/uatom" })
		add("their voucher", func(d *Data) { d.Denom = "transfer/" + other + "/stake" })
		add("their voucher, not escrowed", func(d *Data) { d.Denom = "transfer/" + other + "/uosmo" })
		add("their voucher, too many", func(d *Data) { d.Denom, d.Amount = "transfer/"+other+"/stake", "1001" })
		add("voucher of a channel", func(d *Data) { d.Denom = "transfer/channel-0/uatom" })
		add("longer path", func(d *Data) { d.Denom = "transfer/" + own + "/transfer/channel-3/uatom" })
		add("other port", func(d *Data) { d.Denom = "other/" + own + "/uatom" })
		add("local name", func(d *Data) { d.Denom = ibcName("transfer/" + own + "/uatom") })
		for i, denom := range []string{"factory/a/b", "a/b", "/", "x", "", " ", "1abc", "transfer/" + other + "/", "transfer/" + other + "/x", "transfer/" + own + "/", "transfer//stake", "stake/", "transfer/" + other + "/a/b", strings.Repeat("a", 128), strings.Repeat("a", 129)} {
			add(fmt.Sprintf("denom %d", i), func(d *Data) { d.Denom = denom })
		}
		for i, amount := range []string{"", "0", "-1", "+5", "007", "0x10", "1.5", "1e3", " 1", "1_000", "100000000000000000000000", "115792089237316195423570985008687907853269984665640564039457584007913129639935", "115792089237316195423570985008687907853269984665640564039457584007913129639936"} {
			add(fmt.Sprintf("amount %d", i), func(d *Data) { d.Amount = amount })
		}
		for i, sender := range []string{"", " ", "x", gov, module("transfer").String(), module("fee_collector").String(), module("nobody").String(), strings.ToUpper(user), sdk.ValAddress(module("user")).String()} {
			add(fmt.Sprintf("sender %d", i), func(d *Data) { d.Sender = sender })
		}
		for i, receiver := range []string{"", " ", "x", gov, module("transfer").String(), module("fee_collector").String(), module("nobody").String(), strings.ToUpper(user), sdk.ValAddress(module("user")).String()} {
			add(fmt.Sprintf("receiver %d", i), func(d *Data) { d.Receiver = receiver })
		}
		for i, callback := range []string{
			`{}`, `null`, `[]`, `"x"`, `{"address":""}`, `{"address":1}`, `{"address":"x"}`, `{"address":"USER"}`, `{"address":"GOV"}`, `{"address":"USER","gas_limit":"50"}`,
			`{"address":"USER","gas_limit":50}`, `{"address":"USER","gas_limit":"x"}`, `{"address":"USER","gas_limit":"200000"}`, `{"address":"USER","gas_limit":"20000000"}`, `{"address":"USER","calldata":"00ff"}`, `{"address":"USER","calldata":"x"}`,
		} {
			callback = strings.NewReplacer("USER", user, "GOV", gov).Replace(callback)
			add(fmt.Sprintf("source callback %d", i), func(d *Data) { d.Memo = `{"src_callback":` + callback + `}` })
			add(fmt.Sprintf("destination callback %d", i), func(d *Data) { d.Memo = `{"dest_callback":` + callback + `}` })
		}
		for i, denom := range []string{"straße", "ᾳŉǆ", "a\x00b", "transfer/" + other + "/a\x00b", "transfer/" + other + "/é"} {
			add(fmt.Sprintf("unusual denom %d", i), func(d *Data) { d.Denom = denom })
		}
		add("forward", func(d *Data) { d.Memo = `{"forward":{"receiver":"x","port":"transfer","channel":"channel-0"}}` })
		add("wasm", func(d *Data) { d.Memo = `{"wasm":{"contract":"x","msg":{}}}` })

		plain := with(sender, receiver, func(d *Data) { d.Memo = "memo" })
		raw := func(name, version, encoding string, value []byte) {
			all = append(all, Form{name, version, encoding, value})
		}
		field := func(name, value string) string { return fmt.Sprintf("%q:%q", name, value) }
		fields := []string{field("denom", "stake"), field("amount", "100"), field("sender", sender), field("receiver", receiver)}
		for i, text := range []string{
			"{" + strings.Join(append([]string{field("denom", "other")}, fields...), ",") + "}",
			"{" + strings.Join(append(fields, `"denom":null`, `"more":[1,{"a":2}]`), ", ") + " }\n",
			strings.ToUpper("{" + field("denom", "x") + "}"), strings.Replace("{"+strings.Join(fields, ",")+"}", "denom", "DeNom", 1),
			strings.Replace("{"+strings.Join(fields, ",")+"}", "sender", "\u017fender", 1),
			"{" + strings.Join(append(fields, `"memo":"\ud800\u00e9\ud83d\ude00"`), ",") + "}", "{" + strings.Join(append(fields, "\"memo\":\"\xff\""), ",") + "}",
			"{" + strings.Join(append(fields, `"memo":1`), ",") + "}", "{" + strings.Join(append(fields, `"memo":true`, `"denom":[1]`), ",") + "}", "{" + strings.Join(append(fields, `"memo":{}`), ",") + "}",
			"{" + strings.Join(fields, ",") + "", "{" + strings.Join(fields, ",") + ",}", "{" + strings.Join(fields, ",") + "}}", "null", "[]", "1", `"x"`, "true", "{}", " ", "x",
		} {
			raw(fmt.Sprintf("json %d", i), "ics20-1", transfer.EncodingJSON, []byte(text))
		}
		pb, err := proto.Marshal(&plain)
		require.NoError(t, err)
		abi, err := transfer.EncodeABIFungibleTokenPacketData(&plain)
		require.NoError(t, err)
		for i, more := range [][]byte{nil, {10, 1, 'x'}, {42, 1, 0xff}, {42, 0}, {48, 1}, {50, 0}, {0xc2, 0x83, 1, 0}, {40, 1}, {45, 1, 2, 3, 4}, {43}, {47, 0}, {0}, {7}, {10}, {10, 5}, {0x80}, {42, 0x81, 0x00, 'y'}, {0xaa, 0x00, 1, 'z'}, append([]byte{42}, bytes.Repeat([]byte{0xff}, 10)...), append([]byte{42}, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1)} {
			raw(fmt.Sprintf("protobuf %d", i), "ics20-1", transfer.EncodingProtobuf, append(append([]byte{}, pb...), more...))
		}
		raw("abi", "ics20-1", transfer.EncodingABI, abi)
		raw("abi, longer", "ics20-1", transfer.EncodingABI, append(append([]byte{}, abi...), 1))
		for _, length := range []int{1, 32, 64, 191, 192, 250, len(abi) - 32, len(abi) - 28, len(abi) - 29} {
			raw(fmt.Sprintf("abi, first %d", length), "ics20-1", transfer.EncodingABI, abi[:length])
		}
		// Its offset, each field, and the length of a text.
		for word := 0; word < 7; word++ {
			for i, n := range []*big.Int{big.NewInt(0), big.NewInt(1), big.NewInt(32), big.NewInt(int64(len(abi) - 32)), big.NewInt(int64(len(abi))), big.NewInt(1 << 40), new(big.Int).Lsh(big.NewInt(1), 63), new(big.Int).Lsh(big.NewInt(1), 64), new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 256), big.NewInt(1))} {
				changed := append([]byte{}, abi...)
				n.FillBytes(changed[32*word : 32*word+32])
				raw(fmt.Sprintf("abi, word %d, %d", word, i), "ics20-1", transfer.EncodingABI, changed)
			}
		}
		for i, v := range []string{"ics20-2", "x", "ICS20-1"} {
			raw(fmt.Sprintf("version %d", i), v, transfer.EncodingJSON, plain.GetBytes())
		}
		for i, e := range []string{"x", "application/JSON", transfer.EncodingProtobuf, transfer.EncodingABI} {
			raw(fmt.Sprintf("encoding %d", i), "ics20-1", e, plain.GetBytes())
		}
		return all
	}
	payload := func(f Form) channel.Payload {
		return channel.NewPayload("transfer", "transfer", f.version, f.encoding, f.value)
	}

	// What the other chain has, and the messages that prove it.
	values := map[string][]byte{}
	type Proof struct {
		key     []byte
		message func(proof []byte) sdk.Msg
		name    string
		change  func(sdk.Context)
	}
	proofs := []Proof{}
	nothing := func(sdk.Context) {}
	height := client.NewHeight(1, 50)
	sequence := uint64(0)
	receive := func(name string, change func(sdk.Context), edit func(*channel.Packet), payload channel.Payload) {
		sequence++
		packet := channel.NewPacket(sequence, other, own, now+100, payload)
		edit(&packet)
		key := host.PacketCommitmentKey(packet.SourceClient, packet.Sequence)
		values[string(key)] = channel.CommitPacket(packet)
		proofs = append(proofs, Proof{key, func(proof []byte) sdk.Msg {
			return channel.NewMsgRecvPacket(packet, proof, height, relayer)
		}, "receive: " + name, change})
	}
	sent := func(change func(sdk.Context), packet channel.Packet) func(sdk.Context) {
		return func(ctx sdk.Context) {
			keeper.SetPacketCommitment(ctx, packet.SourceClient, packet.Sequence, channel.CommitPacket(packet))
			change(ctx)
		}
	}
	success := []byte(`{"result":"AQ=="}`)
	acknowledge := func(name string, change func(sdk.Context), payload channel.Payload, ack []byte) {
		sequence++
		packet := channel.NewPacket(sequence, own, other, now+100, payload)
		key := host.PacketAcknowledgementKey(other, packet.Sequence)
		acks := channel.Acknowledgement{AppAcknowledgements: [][]byte{ack}}
		values[string(key)] = channel.CommitAcknowledgement(acks)
		proofs = append(proofs, Proof{key, func(proof []byte) sdk.Msg {
			return channel.NewMsgAcknowledgement(packet, acks, proof, height, relayer)
		}, "acknowledge: " + name, sent(change, packet)})
	}
	timeout := func(name string, change func(sdk.Context), edit func(*channel.Packet), payload channel.Payload) {
		sequence++
		packet := channel.NewPacket(sequence, own, other, now-1000, payload)
		edit(&packet)
		key := host.PacketReceiptKey(other, packet.Sequence)
		proofs = append(proofs, Proof{key, func(proof []byte) sdk.Msg {
			return channel.NewMsgTimeout(packet, proof, height, relayer)
		}, "timeout: " + name, sent(change, packet)})
	}
	same := func(*channel.Packet) {}

	const foreign = "0x5a0b54d5dc17e0aadc383d2db43b0a0d3e029c4c"
	for _, f := range forms(foreign, user) {
		receive(f.name, nothing, same, payload(f))
	}
	for _, f := range forms(user, foreign) {
		// Go's first error is the same for both.
		acknowledge("success: "+f.name, nothing, payload(f), success)
		acknowledge("failure: "+f.name, nothing, payload(f), channel.ErrorAcknowledgement[:])
		if !strings.HasPrefix(f.name, "abi, word") {
			timeout(f.name, nothing, same, payload(f))
		}
	}
	in, out := payload(form("", with(foreign, user, func(*Data) {}))), payload(form("", with(user, foreign, func(*Data) {})))
	for i, ack := range []string{`{"result":"Ag=="}`, `{"result":"//79"}`, ` {"result":"AQ=="}`, `{"result":"AQ==" }`, `{"result":""}`, `{"result":null}`, `{}`, `null`, `x`, `{"error":"no"}`, `{"error":"<no>"}`, `{"error":"no" }`, `{"error":""}`, `{"other":1}`, `{"result":"AQ=="}x`} {
		acknowledge(fmt.Sprintf("other %d", i), nothing, out, []byte(ack))
	}

	// Limits
	rl := app.RatelimitKeeper
	limit := func(denom string, send, recv, inflow, outflow int64) func(sdk.Context) {
		return func(ctx sdk.Context) {
			n := math.NewInt
			rl.SetRateLimit(ctx, ratelimit.RateLimit{
				Path:  &ratelimit.Path{Denom: denom, ChannelOrClientId: own},
				Quota: &ratelimit.Quota{MaxPercentSend: n(send), MaxPercentRecv: n(recv), DurationHours: 1},
				Flow:  &ratelimit.Flow{Inflow: n(inflow), Outflow: n(outflow), ChannelValue: n(1000)},
			})
		}
	}
	both := func(changes ...func(sdk.Context)) func(sdk.Context) {
		return func(ctx sdk.Context) {
			for _, change := range changes {
				change(ctx)
			}
		}
	}
	voucher := ibcName("transfer/" + own + "/stake")
	bad := payload(form("", with(foreign, "x", func(*Data) {})))
	receive("within the limit", limit(voucher, 10, 10, 0, 0), same, in)
	receive("above the limit", limit(voucher, 10, 9, 0, 0), same, in)
	receive("within the net limit", limit(voucher, 10, 10, 50, 50), same, in)
	receive("limited, refused", limit(voucher, 10, 10, 0, 0), same, bad)
	receive("limited, by protobuf", limit(voucher, 10, 10, 0, 0), same, func() channel.Payload {
		d := with(foreign, user, func(*Data) {})
		bz, _ := proto.Marshal(&d)
		return channel.NewPayload("transfer", "transfer", "ics20-1", transfer.EncodingProtobuf, bz)
	}())
	receive("denied", func(ctx sdk.Context) { rl.AddDenomToBlacklist(ctx, voucher) }, same, in)
	receive("exempt", both(limit(voucher, 10, 1, 0, 0), func(ctx sdk.Context) {
		rl.SetWhitelistedAddressPair(ctx, ratelimit.WhitelistedAddressPair{Sender: foreign, Receiver: user})
	}), same, in)
	receive("return within the limit", limit("stake", 10, 10, 0, 0), same, payload(form("", with(foreign, user, func(d *Data) { d.Denom = "transfer/" + other + "/stake" }))))
	for name, ack := range map[string][]byte{"success": success, "failure": channel.ErrorAcknowledgement[:]} {
		acknowledge("limited, not pending: "+name, limit("stake", 10, 10, 0, 100), out, ack)
		for _, outflow := range []int64{100, 40} {
			next := sequence + 1
			acknowledge(fmt.Sprintf("limited, pending, %d: %s", outflow, name), both(limit("stake", 10, 10, 0, outflow), func(ctx sdk.Context) {
				require.NoError(t, rl.SetPendingSendPacket(ctx, own, next, "stake"))
			}), out, ack)
		}
	}
	nul := "a\x00b"
	receive("limited, with a zero byte", limit(nul, 10, 10, 0, 0), same, payload(form("", with(foreign, user, func(d *Data) { d.Denom = "transfer/" + other + "/" + nul }))))
	acknowledge("limited, with a zero byte", limit(nul, 10, 10, 0, 100), payload(form("", with(user, foreign, func(d *Data) { d.Denom = nul }))), channel.ErrorAcknowledgement[:])
	next := sequence + 1
	timeout("limited, pending", both(limit("stake", 10, 10, 0, 150), func(ctx sdk.Context) {
		require.NoError(t, rl.SetPendingSendPacket(ctx, own, next, "stake"))
	}), same, out)

	// Packets
	clients := app.IBCKeeper.ClientKeeper
	freeze := func(ctx sdk.Context) {
		state, _ := clients.GetClientState(ctx, own)
		s := state.(*tm.ClientState)
		s.FrozenHeight = client.NewHeight(0, 1)
		clients.SetClientState(ctx, own, s)
	}
	allow := func(relayers ...string) func(sdk.Context) {
		return func(ctx sdk.Context) {
			app.IBCKeeper.ClientV2Keeper.SetConfig(ctx, own, clientv2.NewConfig(relayers...))
		}
	}
	disable := func(send, receive bool) func(sdk.Context) {
		return func(ctx sdk.Context) { app.TransferKeeper.SetParams(ctx, transfer.NewParams(send, receive)) }
	}
	forbid := func(ctx sdk.Context) {
		clients.SetParams(ctx, client.NewParams("06-solomachine"))
	}
	missing := func(ctx sdk.Context) {
		ctx.KVStore(app.GetKey("ibc")).Delete([]byte("clients/" + own + "/clientState"))
	}
	unconnected := func(ctx sdk.Context) {
		ctx.KVStore(app.GetKey("ibc")).Delete([]byte("clients/" + own + "/counterparty"))
	}
	type Change = func(sdk.Context)
	for name, change := range map[string]Change{
		"frozen": freeze, "allowed": allow(user, relayer), "not allowed": allow(user), "disabled": disable(false, false), "forbidden client": forbid, "missing client": missing, "unconnected": unconnected,
	} {
		receive(name, change, same, in)
		acknowledge(name, change, out, success)
		acknowledge("failure, "+name, change, out, channel.ErrorAcknowledgement[:])
		timeout(name, change, same, out)
	}
	ports := [][2]string{{"transfer", "other"}, {"other", "transfer"}, {"other", "other"}, {"transfer", "x"}, {"", "transfer"}, {"transfer", ""}, {"a/b", "transfer"}}
	edits := map[string]func(*channel.Packet){
		"no payload":    func(p *channel.Packet) { p.Payloads = nil },
		"two payloads":  func(p *channel.Packet) { p.Payloads = append(p.Payloads, p.Payloads...) },
		"no value":      func(p *channel.Packet) { p.Payloads[0].Value = nil },
		"no version":    func(p *channel.Packet) { p.Payloads[0].Version = " " },
		"no encoding":   func(p *channel.Packet) { p.Payloads[0].Encoding = "" },
		"long value":    func(p *channel.Packet) { p.Payloads[0].Value = bytes.Repeat([]byte("a"), 262145) },
		"no sequence":   func(p *channel.Packet) { p.Sequence = 0 },
		"no timeout":    func(p *channel.Packet) { p.TimeoutTimestamp = 0 },
		"timeout now":   func(p *channel.Packet) { p.TimeoutTimestamp = now },
		"timeout next":  func(p *channel.Packet) { p.TimeoutTimestamp = now + 1 },
		"timeout proof": func(p *channel.Packet) { p.TimeoutTimestamp = now - 500 },
		"timeout after": func(p *channel.Packet) { p.TimeoutTimestamp = now - 499 },
		"timeout large": func(p *channel.Packet) { p.TimeoutTimestamp = 1<<64 - 1 },
	}
	for i, id := range []string{own, other, alone, "07-tendermint-99", "channel-0", "tendermint", "abc", "", "a/bcdefgh", "09-localhost", "08-wasm-1", "client-0", "07-tendermint-99999999999999999999"} {
		edits[fmt.Sprintf("source %d", i)] = func(p *channel.Packet) { p.SourceClient = id }
		edits[fmt.Sprintf("destination %d", i)] = func(p *channel.Packet) { p.DestinationClient = id }
	}
	names := []string{}
	for name := range edits {
		names = append(names, name)
	}
	sort.Strings(names)
	fresh := func(p channel.Payload) channel.Payload { return p }
	for _, name := range names {
		if name != "long value" {
			receive(name, nothing, edits[name], fresh(in))
		}
		if name != "long value" && name != "no payload" {
			timeout(name, nothing, edits[name], fresh(out))
		}
	}
	for i, p := range ports {
		changed := func(payload channel.Payload) channel.Payload {
			payload.SourcePort, payload.DestinationPort = p[0], p[1]
			return payload
		}
		receive(fmt.Sprintf("ports %d", i), nothing, same, changed(in))
		acknowledge(fmt.Sprintf("ports %d", i), nothing, changed(out), success)
		timeout(fmt.Sprintf("ports %d", i), nothing, same, changed(out))
	}

	// The other chain
	store := rootmulti.NewStore(dbm.NewMemDB(), log.NewNopLogger(), metrics.NewNoOpMetrics())
	key := storetypes.NewKVStoreKey("ibc")
	store.MountStoreWithDB(key, storetypes.StoreTypeIAVL, nil)
	require.NoError(t, store.LoadLatestVersion())
	for k, v := range values {
		if k != "" {
			store.GetKVStore(key).Set([]byte(k), v)
		}
	}
	id := store.Commit()
	prove := func(key []byte) []byte {
		res, err := store.Query(&storetypes.RequestQuery{Path: "/ibc/key", Data: key, Height: id.Version, Prove: true})
		require.NoError(t, err)
		proof, err := commitment.ConvertProofs(res.ProofOps)
		require.NoError(t, err)
		bz, err := app.AppCodec().Marshal(&proof)
		require.NoError(t, err)
		return bz
	}
	pack := func(msg proto.Message) *codectypes.Any {
		packed, err := codectypes.NewAnyWithValue(msg)
		require.NoError(t, err)
		return packed
	}
	day := 24 * time.Hour
	for range 2 {
		state := tm.NewClientState("other-1", tm.DefaultTrustLevel, 14*day, 21*day, 10*time.Second, height, commitment.GetSDKSpecs(), []string{"upgrade", "upgradedIBCState"})
		consensus := tm.NewConsensusState(time.Unix(now-500, 5).UTC(), commitment.NewMerkleRoot(id.Hash), make([]byte, 32))
		run(&client.MsgCreateClient{ClientState: pack(state), ConsensusState: pack(consensus), Signer: relayer})
	}
	run(clientv2.NewMsgRegisterCounterparty(own, [][]byte{[]byte("ibc"), {}}, other, relayer))

	// Tokens
	coin := func(denom string, amount int64) sdk.Coins { return sdk.Coins{sdk.NewInt64Coin(denom, amount)} }
	for _, path := range []string{"stake", "transfer/" + own + "/uatom", "transfer/channel-0/uatom", "transfer/" + own + "/transfer/channel-3/uatom", "other/" + own + "/uatom", "stake/"} {
		denom := transfer.ExtractDenomFromPath(path).IBCDenom()
		for _, to := range []sdk.AccAddress{module("user"), transfer.GetEscrowAddress("transfer", own), module("gov")} {
			require.NoError(t, app.BankKeeper.MintCoins(ctx, "transfer", coin(denom, 1000)))
			require.NoError(t, app.BankKeeper.SendCoins(ctx, module("transfer"), to, coin(denom, 1000)))
		}
		app.TransferKeeper.SetTotalEscrowForDenom(ctx, coin(denom, 1000)[0])
	}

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
	base := dump(ctx)
	cases := []Case{}
	after := func(name string, msg sdk.Msg, change func(sdk.Context)) {
		value, err := proto.Marshal(msg)
		require.NoError(t, err)
		cached, _ := ctx.CacheContext()
		change(cached)
		before := dump(cached)
		c := Case{Name: name, Type: "/" + proto.MessageName(msg), Value: value, Events: [][]any{}, Before: kvs(base, before), Reset: true}
		unchanged := cached
		cached, _ = unchanged.CacheContext()
		cached = cached.WithGasMeter(storetypes.NewInfiniteGasMeter())
		func() {
			defer func() {
				if r := recover(); r != nil {
					c.Error = []any{"undefined", 111222, fmt.Sprint(r)}
				}
			}()
			res, err := app.MsgServiceRouter().Handler(msg)(cached, msg)
			c.Gas = cached.GasMeter().GasConsumed()
			if err != nil {
				space, code, _ := errorsmod.ABCIInfo(err, true)
				c.Error = []any{space, code, strings.ReplaceAll(address.ReplaceAllString(err.Error(), ""), "\u00a0", " ")}
				return
			}
			for _, e := range res.Events {
				attributes := [][]string{}
				for _, a := range e.Attributes {
					attributes = append(attributes, []string{a.Key, a.Value})
				}
				c.Events = append(c.Events, []any{e.Type, attributes})
			}
			c.Changes = kvs(before, dump(cached))
			c.Limits = limits(unchanged, c.Gas, func(ctx sdk.Context) error {
				msg := again(app.InterfaceRegistry(), c.Type, value)
				_, err := app.MsgServiceRouter().Handler(msg)(ctx, msg)
				return err
			})
		}()
		cases = append(cases, c)
	}
	add := func(name string, msg sdk.Msg) { after(name, msg, nothing) }

	for _, p := range proofs {
		after(p.name, p.message(prove(p.key)), p.change)
	}

	// Messages with other proofs, about a packet that the other chain has
	find := func(name string) (Proof, []byte) {
		for _, p := range proofs {
			if p.name == name {
				return p, prove(p.key)
			}
		}
		panic(name)
	}
	odd := func(proof []byte, wrong []byte) map[string][]byte {
		return map[string][]byte{"no proof": nil, "unreadable proof": {1}, "empty proof": {10, 0}, "other proof": wrong, "cut proof": proof[:len(proof)/2]}
	}
	p, proof := find("receive: plain")
	a, answer := find("acknowledge: success: plain")
	o, absence := find("timeout: plain")
	r := *p.message(proof).(*channel.MsgRecvPacket)
	k := *a.message(answer).(*channel.MsgAcknowledgement)
	x := *o.message(absence).(*channel.MsgTimeout)
	for name, bz := range odd(proof, answer) {
		m := r
		m.ProofCommitment = bz
		add("receive: "+name, &m)
	}
	for name, bz := range odd(answer, absence) {
		m := k
		m.ProofAcked = bz
		after("acknowledge: "+name, &m, a.change)
	}
	for name, bz := range odd(absence, answer) {
		m := x
		m.ProofUnreceived = bz
		after("timeout: "+name, &m, o.change)
	}
	for _, h := range []client.Height{{}, client.NewHeight(1, 49), client.NewHeight(1, 51), client.NewHeight(2, 1), client.NewHeight(0, 50)} {
		m, n, l := r, k, x
		m.ProofHeight, n.ProofHeight, l.ProofHeight = h, h, h
		add("receive: height "+h.String(), &m)
		after("acknowledge: height "+h.String(), &n, a.change)
		after("timeout: height "+h.String(), &l, o.change)
	}
	for _, signer := range []string{"", "x", user, sdk.ValAddress(module("user")).String()} {
		m, n, l := r, k, x
		m.Signer, n.Signer, l.Signer = signer, signer, signer
		add("receive: signer "+signer, &m)
		after("acknowledge: signer "+signer, &n, a.change)
		after("timeout: signer "+signer, &l, o.change)
	}
	after("receive: again", &r, func(ctx sdk.Context) { keeper.SetPacketReceipt(ctx, own, r.Packet.Sequence) })
	after("receive: acknowledged", &r, func(ctx sdk.Context) {
		keeper.SetPacketAcknowledgement(ctx, own, r.Packet.Sequence, []byte{1})
	})
	add("acknowledge: again", &k)
	add("timeout: again", &x)
	wrong := func(ctx sdk.Context) { keeper.SetPacketCommitment(ctx, own, k.Packet.Sequence, []byte{1, 2, 255}) }
	after("acknowledge: other packet", &k, wrong)
	after("timeout: other packet", &x, func(ctx sdk.Context) { keeper.SetPacketCommitment(ctx, own, x.Packet.Sequence, []byte{1, 2, 255}) })
	for i, acks := range [][][]byte{nil, {{}}, {success, success}, {channel.ErrorAcknowledgement[:]}} {
		m := k
		m.Acknowledgement = channel.Acknowledgement{AppAcknowledgements: acks}
		after(fmt.Sprintf("acknowledge: acknowledgements %d", i), &m, a.change)
	}

	// Sending
	msg := func(change func(*channel.MsgSendPacket)) *channel.MsgSendPacket {
		m := channel.NewMsgSendPacket(own, now+100, user, out)
		change(m)
		return m
	}
	for _, f := range forms(user, foreign) {
		add("send: "+f.name, msg(func(m *channel.MsgSendPacket) { m.Payloads[0] = payload(f) }))
		if strings.HasPrefix(f.name, "sender ") {
			var d Data
			require.NoError(t, json.Unmarshal(f.value, &d))
			add("send by them: "+f.name, msg(func(m *channel.MsgSendPacket) { m.Payloads[0], m.Signer = payload(f), d.Sender }))
		}
	}
	for i, id := range []string{own, other, alone, "07-tendermint-99", "channel-0", "tendermint", "abc", "", "a/bcdefgh", "09-localhost", "08-wasm-1", "client-0", strings.Repeat("a", 65) + "-1"} {
		add(fmt.Sprintf("send: client %d", i), msg(func(m *channel.MsgSendPacket) { m.SourceClient = id }))
	}
	for i, p := range ports {
		add(fmt.Sprintf("send: ports %d", i), msg(func(m *channel.MsgSendPacket) { m.Payloads[0].SourcePort, m.Payloads[0].DestinationPort = p[0], p[1] }))
	}
	for i, at := range []uint64{0, 1, now - 500, now - 1, now, now + 1, now + 86400, now + 86401, now * 1e9, 1<<63 - 1, 1 << 63, 1<<64 - 1} {
		add(fmt.Sprintf("send: timeout %d", i), msg(func(m *channel.MsgSendPacket) { m.TimeoutTimestamp = at }))
	}
	add("send: no payload", msg(func(m *channel.MsgSendPacket) { m.Payloads = nil }))
	add("send: two payloads", msg(func(m *channel.MsgSendPacket) { m.Payloads = append(m.Payloads, out) }))
	add("send: no value", msg(func(m *channel.MsgSendPacket) { m.Payloads[0].Value = nil }))
	add("send: no version", msg(func(m *channel.MsgSendPacket) { m.Payloads[0].Version = "" }))
	add("send: no encoding", msg(func(m *channel.MsgSendPacket) { m.Payloads[0].Encoding = "" }))
	add("send: by nobody", msg(func(m *channel.MsgSendPacket) { m.Signer = "x" }))
	plain := msg(func(*channel.MsgSendPacket) {})
	numbered := func(value []byte) Change {
		return func(ctx sdk.Context) { ctx.KVStore(app.GetKey("ibc")).Set([]byte("nextSequenceSend/"+own), value) }
	}
	for name, change := range map[string]Change{
		"frozen": freeze, "relayers": allow(relayer), "disabled": disable(false, true), "only sending": disable(true, false), "forbidden client": forbid, "missing client": missing, "unconnected": unconnected,
		"later number": numbered([]byte{0, 0, 0, 0, 0, 0, 1, 2}), "last number": numbered(bytes.Repeat([]byte{255}, 8)), "number 0": numbered(make([]byte, 8)),
		"no number":        func(ctx sdk.Context) { ctx.KVStore(app.GetKey("ibc")).Delete([]byte("nextSequenceSend/" + own)) },
		"within the limit": limit("stake", 10, 10, 0, 0), "above the limit": limit("stake", 9, 10, 0, 0), "within the net limit": limit("stake", 10, 10, 50, 50),
		"denied": func(ctx sdk.Context) { rl.AddDenomToBlacklist(ctx, "stake") },
		"exempt": both(limit("stake", 1, 10, 0, 0), func(ctx sdk.Context) {
			rl.SetWhitelistedAddressPair(ctx, ratelimit.WhitelistedAddressPair{Sender: user, Receiver: foreign})
		}),
		"denom disabled": func(ctx sdk.Context) { app.BankKeeper.SetSendEnabled(ctx, "stake", false) },
	} {
		after("send: "+name, plain, change)
	}
	// Through the older message
	for i, id := range []string{own, alone, "07-tendermint-99", "channel-0"} {
		for _, memo := range []string{"", "memo", `{"src_callback":{"address":"` + user + `"}}`, `{"src_callback":{"address":"` + gov + `"}}`, `{"src_callback":{}}`} {
			add(fmt.Sprintf("transfer: %d %s", i, memo), transfer.NewMsgTransfer("transfer", id, sdk.NewInt64Coin("stake", 5), user, foreign, client.Height{}, now+100, memo))
		}
	}

	sort.SliceStable(cases, func(i, j int) bool { return cases[i].Name < cases[j].Name })
	var buffer bytes.Buffer
	lines := func(name string, n int, line func(int) any) {
		fmt.Fprintf(&buffer, "%q:[", name)
		for i := 0; i < n; i++ {
			if i > 0 {
				buffer.WriteString(",")
			}
			buffer.WriteString("\n")
			bz, err := json.Marshal(line(i))
			require.NoError(t, err)
			buffer.Write(bz)
		}
		buffer.WriteString("\n]")
	}
	start := kvs(nil, base)
	buffer.WriteString("{")
	lines("state", len(start), func(i int) any { return start[i] })
	buffer.WriteString(",")
	lines("cases", len(cases), func(i int) any { return cases[i] })
	buffer.WriteString("}\n")
	require.NoError(t, os.WriteFile(os.Getenv("OUT"), buffer.Bytes(), 0o644))
}

func ibcName(path string) string { return transfer.ExtractDenomFromPath(path).IBCDenom() }
