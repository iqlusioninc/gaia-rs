// Writes governed.json, which params/tests.rs reads: what Gaia does with
// messages that only governance may send. In a checkout of Gaia v29.2.1, put
// this file into a directory of its own below app/ and run
//
//	OUT=<path of governed.json> go test ./app/<directory>/
package governed

import (
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"sort"
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/require"

	errorsmod "cosmossdk.io/errors"
	"cosmossdk.io/math"
	storetypes "cosmossdk.io/store/types"

	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"
	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	consensustypes "github.com/cosmos/cosmos-sdk/x/consensus/types"
	govtypes "github.com/cosmos/cosmos-sdk/x/gov/types"
	"github.com/cosmos/gogoproto/proto"

	ratelimit "github.com/cosmos/ibc-apps/modules/rate-limiting/v10/types"
	controller "github.com/cosmos/ibc-go/v10/modules/apps/27-interchain-accounts/controller/types"
	host "github.com/cosmos/ibc-go/v10/modules/apps/27-interchain-accounts/host/types"
	transfer "github.com/cosmos/ibc-go/v10/modules/apps/transfer/types"
	client "github.com/cosmos/ibc-go/v10/modules/core/02-client/types"
	connection "github.com/cosmos/ibc-go/v10/modules/core/03-connection/types"
	channel "github.com/cosmos/ibc-go/v10/modules/core/04-channel/types"
	tokenfactory "github.com/cosmos/tokenfactory/x/tokenfactory/types"

	"github.com/cosmos/gaia/v29/app/helpers"
	liquid "github.com/cosmos/gaia/v29/x/liquid/types"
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
	Changes []KV    `json:"changes"`
}

var stores = []string{"acc", "bank", "consensus", "ibc", "transfer", "icahost", "icacontroller", "tokenfactory", "liquid", "ratelimit"}

func TestFixtures(t *testing.T) {
	app := helpers.Setup(t)
	ctx := app.BaseApp.NewUncachedContext(false, cmtproto.Header{Height: 100, Time: time.Unix(1700000000, 0).UTC(), ChainID: "gaia-app"})
	app.IBCKeeper.ChannelKeeper.SetChannel(ctx, "transfer", "channel-7", channel.Channel{State: channel.OPEN, ConnectionHops: []string{"connection-0"}})
	ctx.KVStore(app.GetKey("ratelimit")).Set([]byte("\x00channel-7\x00stake\x0012345678"), []byte{})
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
	gov := authtypes.NewModuleAddress(govtypes.ModuleName).String()
	other := authtypes.NewModuleAddress("other").String()
	n := math.NewInt
	d := math.LegacyMustNewDecFromStr
	cases := []Case{}
	raw := func(name, url string, value []byte) {
		var msg sdk.Msg
		require.NoError(t, app.InterfaceRegistry().UnpackAny(&codectypes.Any{TypeUrl: url, Value: value}, &msg), name)
		c := Case{Name: name, Type: url, Value: value, Events: [][]any{}}
		cached, write := ctx.CacheContext()
		cached = cached.WithGasMeter(storetypes.NewInfiniteGasMeter())
		before := dump(ctx)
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
				c.Error = []any{space, code, err.Error()}
				return
			}
			for _, e := range res.Events {
				at := [][]string{}
				for _, a := range e.Attributes {
					at = append(at, []string{a.Key, a.Value})
				}
				c.Events = append(c.Events, []any{e.Type, at})
			}
			write()
		}()
		c.Changes = kvs(before, dump(ctx))
		cases = append(cases, c)
	}
	add := func(name string, msg proto.Message) {
		bz, err := proto.Marshal(msg)
		require.NoError(t, err)
		raw(name, "/"+proto.MessageName(msg), bz)
	}

	ap := authtypes.NewParams(300, 8, 11, 600, 1100)
	add("auth", &authtypes.MsgUpdateParams{Authority: gov, Params: ap})
	add("auth: other", &authtypes.MsgUpdateParams{Authority: other, Params: ap})
	for i := 0; i < 5; i++ {
		p := ap
		*[]*uint64{&p.MaxMemoCharacters, &p.TxSigLimit, &p.TxSizeCostPerByte, &p.SigVerifyCostED25519, &p.SigVerifyCostSecp256k1}[i] = 0
		add(fmt.Sprintf("auth: zero %d", i), &authtypes.MsgUpdateParams{Authority: gov, Params: p})
	}

	cons := func(change func(*consensustypes.MsgUpdateParams)) *consensustypes.MsgUpdateParams {
		m := &consensustypes.MsgUpdateParams{
			Authority: gov,
			Block:     &cmtproto.BlockParams{MaxBytes: 1000000, MaxGas: 75000000},
			Evidence:  &cmtproto.EvidenceParams{MaxAgeNumBlocks: 1000, MaxAgeDuration: 90*time.Minute + 5, MaxBytes: 50000},
			Validator: &cmtproto.ValidatorParams{PubKeyTypes: []string{"ed25519"}},
		}
		change(m)
		return m
	}
	type M = consensustypes.MsgUpdateParams
	for i, f := range []func(*M){
		func(m *M) {},
		func(m *M) {
			m.Block.MaxGas = 80000000
			m.Validator.PubKeyTypes = []string{"ed25519", "secp256k1", "ml_dsa_65"}
		},
		func(m *M) { m.Block.MaxBytes = -1; m.Block.MaxGas = -1; m.Evidence.MaxBytes = 104857600 },
		func(m *M) { m.Block.MaxBytes = 104857600; m.Evidence.MaxBytes = 0 },
		func(m *M) { m.Authority = other },
		func(m *M) { m.Block = nil },
		func(m *M) { m.Evidence = nil },
		func(m *M) { m.Validator = nil },
		func(m *M) { m.Block.MaxBytes = 0 },
		func(m *M) { m.Block.MaxBytes = -2 },
		func(m *M) { m.Block.MaxBytes = 104857601 },
		func(m *M) { m.Block.MaxGas = -2 },
		func(m *M) { m.Evidence.MaxAgeNumBlocks = 0 },
		func(m *M) { m.Evidence.MaxAgeDuration = 0 },
		func(m *M) { m.Evidence.MaxAgeDuration = -1500 * time.Millisecond },
		func(m *M) { m.Evidence.MaxBytes = 1000001 },
		func(m *M) { m.Block.MaxBytes = -1; m.Evidence.MaxBytes = 104857601 },
		func(m *M) { m.Evidence.MaxBytes = -1 },
		func(m *M) { m.Validator.PubKeyTypes = nil },
		func(m *M) { m.Validator.PubKeyTypes = []string{"ed25519", "sr25519"} },
		func(m *M) { m.Abci = &cmtproto.ABCIParams{VoteExtensionsEnableHeight: -1} },
		func(m *M) { m.Abci = &cmtproto.ABCIParams{VoteExtensionsEnableHeight: 100} },
		func(m *M) { m.Abci = &cmtproto.ABCIParams{} },
		func(m *M) { m.Abci = &cmtproto.ABCIParams{VoteExtensionsEnableHeight: 101} },
		func(m *M) {},
		func(m *M) { m.Abci = &cmtproto.ABCIParams{VoteExtensionsEnableHeight: 99} },
		func(m *M) { m.Abci = &cmtproto.ABCIParams{VoteExtensionsEnableHeight: 200} },
		func(m *M) { m.Abci = &cmtproto.ABCIParams{} },
	} {
		add(fmt.Sprintf("consensus %d", i), cons(f))
	}

	tooMany := func(n int) (names []string) {
		for i := 0; i < n; i++ {
			names = append(names, fmt.Sprintf("type-%d", i))
		}
		return
	}
	for i, x := range [][]string{{"07-tendermint", "08-wasm", "09-localhost"}, nil, {"*"}, {"*", "a"}, {"a", " "}, {"a", "b", "a"}, tooMany(200), tooMany(201)} {
		add(fmt.Sprintf("clients %d", i), &client.MsgUpdateParams{Signer: gov, Params: client.Params{AllowedClients: x}})
	}
	add("clients: other", &client.MsgUpdateParams{Signer: other, Params: client.Params{AllowedClients: []string{"a"}}})
	add("clients: no address", &client.MsgUpdateParams{Signer: "cosmos1x"})
	add("clients: empty", &client.MsgUpdateParams{})
	add("connections", &connection.MsgUpdateParams{Signer: gov, Params: connection.Params{MaxExpectedTimePerBlock: 7}})
	add("connections: zero", &connection.MsgUpdateParams{Signer: gov})
	add("connections: other", &connection.MsgUpdateParams{Signer: other, Params: connection.Params{MaxExpectedTimePerBlock: 7}})
	add("transfer: off", &transfer.MsgUpdateParams{Signer: gov})
	add("transfer: on", &transfer.MsgUpdateParams{Signer: gov, Params: transfer.Params{SendEnabled: true, ReceiveEnabled: true}})
	add("transfer: blank", &transfer.MsgUpdateParams{Signer: " "})
	add("transfer: no address", &transfer.MsgUpdateParams{Signer: "x"})
	add("controller: off", &controller.MsgUpdateParams{Signer: gov})
	add("controller: on", &controller.MsgUpdateParams{Signer: gov, Params: controller.Params{ControllerEnabled: true}})
	add("controller: other", &controller.MsgUpdateParams{Signer: other})
	add("controller: no address", &controller.MsgUpdateParams{Signer: "x"})
	for i, x := range [][]string{{"/a", "/a"}, nil, {"*"}, {"*", "/a"}, {"/a", " "}, tooMany(500), tooMany(501)} {
		add(fmt.Sprintf("host %d", i), &host.MsgUpdateParams{Signer: gov, Params: host.Params{HostEnabled: i%2 == 0, AllowMessages: x}})
	}
	add("host: other", &host.MsgUpdateParams{Signer: other})
	add("host: no address", &host.MsgUpdateParams{Signer: "x"})

	coin := func(denom string, amount int64) sdk.Coin { return sdk.Coin{Denom: denom, Amount: n(amount)} }
	for i, x := range []sdk.Coins{{coin("stake", 5)}, nil, {coin("abc", 1), coin("stake", 5)}, {coin("stake", 5), coin("abc", 1)}, {coin("stake", 0)}, {coin("a", 1)}, {coin("stake", 1), coin("stake", 1)}} {
		add(fmt.Sprintf("tokenfactory %d", i), &tokenfactory.MsgUpdateParams{Authority: gov, Params: tokenfactory.Params{DenomCreationFee: x, DenomCreationGasConsume: uint64(i)}})
	}
	add("tokenfactory: other", &tokenfactory.MsgUpdateParams{Authority: other})
	add("tokenfactory: no address", &tokenfactory.MsgUpdateParams{Authority: "x"})
	field := func(tag byte, value []byte) []byte { return append([]byte{tag<<3 | 2, byte(len(value))}, value...) }
	raw("tokenfactory: no amount", "/osmosis.tokenfactory.v1beta1.MsgUpdateParams", append(field(1, []byte(gov)), field(2, field(1, field(1, []byte("stake"))))...))

	for i, x := range [][2]string{{"0.25", "0.5"}, {"0", "1"}, {"-0.1", "1"}, {"1.000000000000000001", "1"}, {"1", "-1"}, {"1", "2"}} {
		add(fmt.Sprintf("liquid %d", i), &liquid.MsgUpdateParams{Authority: gov, Params: liquid.Params{GlobalLiquidStakingCap: d(x[0]), ValidatorLiquidStakingCap: d(x[1])}})
	}
	add("liquid: other", &liquid.MsgUpdateParams{Authority: other, Params: liquid.DefaultParams()})
	raw("liquid: no numbers", "/gaia.liquid.v1beta1.MsgUpdateParams", field(1, []byte(gov)))

	rl := func(denom, id string, send, recv int64, hours uint64) *ratelimit.MsgAddRateLimit {
		return &ratelimit.MsgAddRateLimit{Authority: gov, Denom: denom, ChannelOrClientId: id, MaxPercentSend: n(send), MaxPercentRecv: n(recv), DurationHours: hours}
	}
	add("allow all clients", &client.MsgUpdateParams{Signer: gov, Params: client.Params{AllowedClients: []string{"*"}}})
	add("limit", rl("stake", "channel-7", 10, 0, 24))
	add("limit: again", rl("stake", "channel-7", 10, 0, 24))
	add("limit: no supply", rl("other", "channel-7", 10, 0, 24))
	add("limit: no channel", rl("stake", "channel-8", 10, 20, 24))
	for _, id := range []string{"07-tendermint-5", "08-wasm-5", "09-localhost", "06-solomachine-5", "a-1", "a--1", "-1", "a-b-1", "a", "a-", "channel-", "channel-x", "channel-1x", "a-99999999999999999999", "a-18446744073709551615", "é-1", "", "a b-1", "channel-99999999999999999999999"} {
		add("limit id "+id, rl("stake", id, 100, 100, 1))
	}
	for i, m := range []*ratelimit.MsgAddRateLimit{rl("", "channel-7", 1, 1, 1), rl("stake", "channel-7", 101, 1, 1), rl("stake", "channel-7", -1, 1, 1), rl("stake", "channel-7", 1, 101, 1), rl("stake", "channel-7", 1, -1, 1), rl("stake", "channel-7", 0, 0, 1), rl("stake", "channel-7", 1, 1, 0)} {
		add(fmt.Sprintf("limit invalid %d", i), m)
		u := ratelimit.MsgUpdateRateLimit(*m)
		add(fmt.Sprintf("limit update invalid %d", i), &u)
	}
	x := *rl("stake", "channel-7", 1, 1, 1)
	x.Authority = other
	add("limit: other", &x)
	x.Authority = "x"
	add("limit: no address", &x)
	raw("limit: no numbers", "/ratelimit.v1.MsgAddRateLimit", append(append(field(1, []byte(gov)), field(2, []byte("stake"))...), field(3, []byte("channel-7"))...))
	add("clients: tendermint", &client.MsgUpdateParams{Signer: gov, Params: client.Params{AllowedClients: []string{"07-tendermint"}}})
	add("limit: tendermint", rl("stake", "07-tendermint-6", 1, 1, 1))
	add("limit: wasm not allowed", rl("stake", "08-wasm-6", 1, 1, 1))
	add("limit update", &ratelimit.MsgUpdateRateLimit{Authority: gov, Denom: "stake", ChannelOrClientId: "channel-7", MaxPercentSend: n(0), MaxPercentRecv: n(100), DurationHours: 5})
	add("limit update: missing", &ratelimit.MsgUpdateRateLimit{Authority: gov, Denom: "stake", ChannelOrClientId: "channel-9", MaxPercentSend: n(0), MaxPercentRecv: n(100), DurationHours: 5})
	add("limit update: other", &ratelimit.MsgUpdateRateLimit{Authority: other, Denom: "stake", ChannelOrClientId: "channel-7", MaxPercentSend: n(0), MaxPercentRecv: n(100), DurationHours: 5})
	for _, w := range []struct{ who, denom, id string }{{other, "stake", "channel-7"}, {"x", "stake", "channel-7"}, {gov, "", "channel-7"}, {gov, "stake", "nope"}, {gov, "stake", "channel-9"}, {gov, "stake", "channel-7"}, {gov, "stake", "channel-7"}} {
		add("reset "+w.denom+w.id, &ratelimit.MsgResetRateLimit{Authority: w.who, Denom: w.denom, ChannelOrClientId: w.id})
	}
	for _, w := range []struct{ who, denom, id string }{{other, "stake", "channel-7"}, {"x", "stake", "channel-7"}, {gov, "", "channel-7"}, {gov, "stake", "nope"}, {gov, "stake", "channel-9"}, {gov, "stake", "channel-7"}, {gov, "stake", "channel-7"}} {
		add("remove "+w.denom+w.id, &ratelimit.MsgRemoveRateLimit{Authority: w.who, Denom: w.denom, ChannelOrClientId: w.id})
	}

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
