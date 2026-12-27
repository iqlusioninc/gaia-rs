// Writes forwards.json, which a test in src/transfer/forward.rs repeats: how
// Gaia answers packets of tokens that it cannot forward. In a checkout of Gaia
// v29.2.1, put this file into a directory of its own below app/ and run it with
// the version of Go in Gaia's Dockerfile:
//
//	OUT=<path of forwards.json> GOTOOLCHAIN=go1.26.11 go test ./app/<directory>/
package forwards

import (
	"encoding/json"
	"os"
	"regexp"
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/require"

	storetypes "cosmossdk.io/store/types"

	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"

	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"

	transfer "github.com/cosmos/ibc-go/v10/modules/apps/transfer/types"
	channel "github.com/cosmos/ibc-go/v10/modules/core/04-channel/types"

	"github.com/cosmos/gaia/v29/app/helpers"
)

var address = regexp.MustCompile(` got \{\d+\}:`)

type Case struct {
	Data string `json:"data"`
	// Nothing if it panicked.
	Ack    *string `json:"ack"`
	Gas    uint64  `json:"gas"`
	Events [][]any `json:"events"`
}

func TestFixtures(t *testing.T) {
	app := helpers.Setup(t)
	ctx := app.BaseApp.NewUncachedContext(false, cmtproto.Header{Height: 100, Time: time.Unix(1700000000, 0)})
	module, ok := app.GetIBCKeeper().PortKeeper.Route("transfer")
	require.True(t, ok)
	cases := []Case{}
	addPacket := func(data transfer.FungibleTokenPacketData) {
		packet := channel.Packet{Sequence: 1, SourcePort: "transfer", SourceChannel: "channel-0",
			DestinationPort: "transfer", DestinationChannel: "channel-1", Data: data.GetBytes(), TimeoutTimestamp: 1800000000000000000}
		cached, _ := ctx.CacheContext()
		cached = cached.WithGasMeter(storetypes.NewInfiniteGasMeter()).WithEventManager(sdk.NewEventManager())
		c := Case{Data: string(data.GetBytes()), Events: [][]any{}}
		func() {
			defer func() { _ = recover() }()
			ack := string(module.OnRecvPacket(cached, "ics20-1", packet, sdk.AccAddress(make([]byte, 20))).Acknowledgement())
			c.Ack = &ack
			c.Gas = cached.GasMeter().GasConsumed()
			for _, e := range cached.EventManager().ABCIEvents() {
				attributes := [][]string{}
				for _, a := range e.Attributes {
					// Go prints where a number is in its memory.
					attributes = append(attributes, []string{a.Key, address.ReplaceAllString(a.Value, "")})
				}
				c.Events = append(c.Events, []any{e.Type, attributes})
			}
		}()
		cases = append(cases, c)
	}
	sender := "cosmos1sender"
	receiver := authtypes.NewModuleAddress("receiver").String()
	add := func(memo string) {
		addPacket(transfer.NewFungibleTokenPacketData("uother", "7", sender, receiver, memo))
	}
	const valid = `"receiver":"a","port":"transfer","channel":"channel-0"`
	values := []string{`null`, `true`, `false`, `0`, `1`, `-1`, `255`, `256`, `1.5`, `1e2`, `1e400`, `-0`, `99999999999999999999`,
		`""`, `"a"`, `"1"`, `"5m"`, `"5"`, `"-5m"`, `"1x"`, `" "`, `"."`, `"1.5.5s"`, `"9999999999h"`, `[]`, `[1]`, `["a"]`, `{}`, `{"a":1}`, `"\ud800"`, `"é"`, `"a/b"`}
	for _, value := range values {
		add(`{"forward":` + value + `}`)
		add(`{"Forward":` + value + `}`)
		add(`{"forward":{` + valid + `},"FORWARD":` + value + `}`)
		for _, name := range []string{"receiver", "port", "channel", "timeout", "retries", "next", "other", "RETRIES"} {
			add(`{"forward":{` + valid + `,"` + name + `":` + value + `}}`)
			add(`{"forward":{"` + name + `":` + value + `}}`)
		}
	}
	for _, port := range []string{"", " ", "a", "ab", "a/b", "/", "transfer ", strings.Repeat("a", 128), strings.Repeat("a", 129), "wasm.cosmos1", "a%sb", "é", "a\"b", "a\\b"} {
		quoted, err := json.Marshal(port)
		require.NoError(t, err)
		add(`{"forward":{"receiver":"a","port":` + string(quoted) + `,"channel":"channel-0"}}`)
	}
	for _, id := range []string{"", " ", "channel", "channel-", "channel-0 ", "chan/nel", "       ", "         ", strings.Repeat("a", 64), strings.Repeat("a", 65), "07-tendermint-0", "channel%-0", "chännel-0", "<channel>"} {
		quoted, err := json.Marshal(id)
		require.NoError(t, err)
		add(`{"forward":{"receiver":"a","port":"transfer","channel":` + string(quoted) + `}}`)
	}
	for _, memo := range []string{
		`{"forward":{` + valid + `,"retries":"a","timeout":true}}`,
		`{"forward":{` + valid + `,"timeout":true,"retries":"a"}}`,
		`{"forward":{` + valid + `,"retries":"a","receiver":1}}`,
		`{"forward":{` + valid + `,"receiver":1,"retries":"a"}}`,
		`{"forward":{` + valid + `,"retries":1,"retries":"a"}}`,
		`{"forward":{` + valid + `},"forward":1}`,
		`{"forward":1,"forward":{` + valid + `}}`,
		`{"forward":{` + valid + `},"forward":null}`,
		`{"forward":{` + valid + `,"next":{"forward":1}}}`,
		`{"forward":{` + valid + `,"next":{"forward":{"receiver":""}}}}`,
		`{"forward":{` + valid + `}} x`, `{"forward":{` + valid + `}`, `{"wasm":{},"forward":{}}`, ` {"forward":{}}`,
		`[{"forward":{}}]`, `"forward"`, `{"forward":{"receiver":" "}}`, `{"forward":{"retries":3000000000}}`,
		`{hello`, `{`, `hello`, `{"note":"hello"}`, `{"dest_callback":null}`, `{"dest_callback":1}`, `{"dest_callback":{}} x`, `{"forward":{},"a":1e400}`,
		`{"forward":{"receiver":"a","port":"other","channel":"channel-7"}}`,
		`{"forward":{"receiver":"a","port":"transfer","channel":"07-tendermint-0"}}`,
		`{"forward":{"receiver":"a","port":"transfer","channel":"08-wasm-9"}}`,
		`{"forward":{"receiver":" ","port":"transfer","channel":"channel-7"}}`,
		`{"forward":{"receiver":"a","port":"[celestiaorg/ibc-go/v8@v8.7.2/","channel":"channel-7"}}`,
		`{"forward":{"receiver":"a","port":"transfer","channel":"channel-7","timeout":"` + strings.Repeat("1", 60) + `[celestiaorg/ibc-go/v8@v8.7.2/"}}`,
		strings.Repeat("[", 200) + strings.Repeat("]", 200),
		`{"forward":{` + valid + `,"next":` + strings.Repeat("[", 200) + strings.Repeat("]", 200) + `}}`,
		`{"a":` + strings.Repeat("[", 10000) + strings.Repeat("]", 10000) + `,"forward":{}}`,
		`{"a":` + strings.Repeat("[", 9999) + strings.Repeat("]", 9999) + `,"forward":{}}`,
	} {
		add(memo)
	}
	forward := `{"forward":{` + valid + `}}`
	for _, data := range []transfer.FungibleTokenPacketData{
		{Denom: "uother", Amount: "0", Sender: sender, Receiver: receiver, Memo: forward},
		{Denom: "uother", Amount: "-1", Sender: sender, Receiver: receiver, Memo: forward},
		{Denom: "uother", Amount: "x", Sender: sender, Receiver: receiver, Memo: forward},
		{Denom: "", Amount: "1", Sender: sender, Receiver: receiver, Memo: forward},
		{Denom: "uother", Amount: "1", Sender: "", Receiver: receiver, Memo: forward},
		{Denom: "uother", Amount: "1", Sender: sender, Receiver: "", Memo: forward},
		{Denom: "transfer/channel-0/uatom", Amount: "1", Sender: sender, Receiver: receiver, Memo: forward},
		{Denom: "transfer/channel-5/uatom", Amount: "1", Sender: sender, Receiver: receiver, Memo: forward},
		{Denom: "uother", Amount: "1", Sender: sender, Receiver: "x", Memo: ""},
	} {
		addPacket(data)
	}
	for _, name := range []string{
		"fee_collector", "distribution", "interchainaccounts", "mint", "bonded_tokens_pool", "not_bonded_tokens_pool",
		"gov", "transfer", "wasm", "feemarket", "feemarket-fee-collector", "tokenfactory",
		"consumer_rewards_pool", "hyperlane", "warp", "forwarding", "fibre",
	} {
		addPacket(transfer.NewFungibleTokenPacketData("uother", "7", sender, authtypes.NewModuleAddress(name).String(), ""))
	}

	var out strings.Builder
	lines := func(name string, n int, line func(int) any) {
		out.WriteString(`"` + name + `":[`)
		for i := 0; i < n; i++ {
			if i > 0 {
				out.WriteString(",")
			}
			bz, err := json.Marshal(line(i))
			require.NoError(t, err)
			out.WriteString("\n" + string(bz))
		}
		out.WriteString("\n]")
	}
	state := [][]any{}
	for _, name := range []string{"acc", "bank", "ibc", "transfer", "ratelimit", "packetfowardmiddleware"} {
		it := ctx.KVStore(app.GetKey(name)).Iterator(nil, nil)
		for ; it.Valid(); it.Next() {
			state = append(state, []any{name, it.Key(), it.Value()})
		}
		it.Close()
	}
	out.WriteString("{")
	lines("state", len(state), func(i int) any { return state[i] })
	out.WriteString(",")
	lines("cases", len(cases), func(i int) any { return cases[i] })
	out.WriteString("}\n")
	require.NoError(t, os.WriteFile(os.Getenv("OUT"), []byte(out.String()), 0o644))
}
