// Writes client_messages.json, which src/ibc/clients.rs reads: what Gaia does
// with messages about clients that ibc-go v10 added, and with those for the
// settings of the fee market. In a checkout of Gaia v29.2.1, put this file and limits_test.go into
// a directory of its own below app/ and run
//
//	OUT=<path of client_messages.json> go test ./app/<directory>/
package clientmsgs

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

	"cosmossdk.io/core/header"
	errorsmod "cosmossdk.io/errors"
	"cosmossdk.io/math"
	storetypes "cosmossdk.io/store/types"
	upgrade "cosmossdk.io/x/upgrade/types"

	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	"github.com/cosmos/gogoproto/proto"
	ibcwasm "github.com/cosmos/ibc-go/modules/light-clients/08-wasm/v10/types"
	ibcclient "github.com/cosmos/ibc-go/v10/modules/core/02-client"
	clientv1 "github.com/cosmos/ibc-go/v10/modules/core/02-client/types"
	clientv2 "github.com/cosmos/ibc-go/v10/modules/core/02-client/v2/types"
	commitment "github.com/cosmos/ibc-go/v10/modules/core/23-commitment/types"
	ibcexported "github.com/cosmos/ibc-go/v10/modules/core/exported"
	solomachine "github.com/cosmos/ibc-go/v10/modules/light-clients/06-solomachine"
	tm "github.com/cosmos/ibc-go/v10/modules/light-clients/07-tendermint"
	feemarket "github.com/skip-mev/feemarket/x/feemarket/types"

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

var stores = []string{"acc", "bank", "distribution", "staking", "slashing", "ibc", "transfer", "tokenfactory", "liquid", "authz", "feegrant", "gov", "mint", "upgrade", "feemarket"}

func TestFixtures(t *testing.T) {
	app := helpers.Setup(t)
	ctx := app.BaseApp.NewUncachedContext(false, cmtproto.Header{Height: 100, Time: time.Unix(1700000000, 0).UTC(), ChainID: "gaia-app", NextValidatorsHash: bytes.Repeat([]byte{7}, 32)})
	ctx = ctx.WithHeaderInfo(header.Info{Height: 100, Time: ctx.BlockTime(), ChainID: "gaia-app"})
	module := func(name string) sdk.AccAddress { return authtypes.NewModuleAddress(name) }
	creator, user, gov := module("creator").String(), module("user").String(), module("gov").String()
	clients := app.IBCKeeper.ClientKeeper
	const connected, fresh, old = "07-tendermint-1", "07-tendermint-2", "07-tendermint-3"
	for _, id := range []string{connected, fresh} {
		clients.SetClientCreator(ctx, id, module("creator"))
	}
	run := func(msg sdk.Msg) {
		_, err := app.MsgServiceRouter().Handler(msg)(ctx, msg)
		require.NoError(t, err)
	}
	prefix := [][]byte{[]byte("ibc"), {}}
	run(clientv2.NewMsgRegisterCounterparty(connected, prefix, "08-wasm-5", creator))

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
	after := func(name string, msg proto.Message, change func(sdk.Context)) {
		// Without a message, it is x/ibc's begin blocker.
		kind, value := "BeginBlock", []byte{}
		if msg != nil {
			var err error
			value, err = proto.Marshal(msg)
			require.NoError(t, err)
			kind = "/" + proto.MessageName(msg)
		}
		cached, _ := ctx.CacheContext()
		change(cached)
		before := dump(cached)
		c := Case{Name: name, Type: kind, Value: value, Events: [][]any{}, Before: kvs(base, before), Reset: true}
		unchanged := cached
		cached, _ = unchanged.CacheContext()
		cached = cached.WithGasMeter(storetypes.NewInfiniteGasMeter())
		func() {
			defer func() {
				if r := recover(); r != nil {
					c.Error = []any{"undefined", 111222, fmt.Sprint(r)}
				}
			}()
			if msg == nil {
				cached = cached.WithEventManager(sdk.NewEventManager())
				ibcclient.BeginBlocker(cached, clients)
			}
			var err error
			res := &sdk.Result{}
			if msg != nil {
				res, err = app.MsgServiceRouter().Handler(msg)(cached, msg)
			} else {
				res.Events = cached.EventManager().ABCIEvents()
			}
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
			c.Changes = kvs(before, dump(cached))
			if msg != nil {
				c.Limits = limits(unchanged, c.Gas, func(ctx sdk.Context) error {
					msg := again(app.InterfaceRegistry(), c.Type, value)
					_, err := app.MsgServiceRouter().Handler(msg)(ctx, msg)
					return err
				})
			}
		}()
		cases = append(cases, c)
	}
	add := func(name string, msg proto.Message) { after(name, msg, func(sdk.Context) {}) }

	ids := []string{connected, fresh, old, "07-tendermint-99", "08-wasm-1", "09-localhost", "client-0", "tendermint", "abc", "", "a/b-1", "07-tendermint-x", "07-tendermint-99999999999999999999", strings.Repeat("a", 63) + "-1"}
	for _, id := range ids {
		for _, signer := range []string{creator, user, gov, "x"} {
			add("register "+id+" by "+signer, clientv2.NewMsgRegisterCounterparty(id, prefix, "07-tendermint-7", signer))
			add("configure "+id+" by "+signer, clientv2.NewMsgUpdateClientConfig(id, signer, clientv2.NewConfig(user)))
			add("forget "+id+" by "+signer, clientv1.NewMsgDeleteClientCreator(id, signer))
		}
		add("register with "+id, clientv2.NewMsgRegisterCounterparty(fresh, prefix, id, creator))
	}
	for i, p := range [][][]byte{nil, {{}}, {[]byte("ibc")}, {{}, {}}, {[]byte("a"), []byte("b"), []byte("c")}} {
		add(fmt.Sprintf("prefix %d", i), clientv2.NewMsgRegisterCounterparty(fresh, p, "07-tendermint-7", creator))
	}
	many := func(count int) (all []string) {
		for i := 0; i < count; i++ {
			all = append(all, module(fmt.Sprint("relayer", i)).String())
		}
		return all
	}
	for i, relayers := range [][]string{nil, {creator, user}, {user, user}, {"x"}, {""}, {user, "x"}, {sdk.ValAddress(module("user")).String()}, many(20), many(21)} {
		add(fmt.Sprintf("relayers %d", i), clientv2.NewMsgUpdateClientConfig(fresh, creator, clientv2.NewConfig(relayers...)))
	}
	after("relayers that replace others", clientv2.NewMsgUpdateClientConfig(fresh, creator, clientv2.NewConfig()), func(ctx sdk.Context) {
		app.IBCKeeper.ClientV2Keeper.SetConfig(ctx, fresh, clientv2.NewConfig(many(3)...))
	})
	after("register after forgetting", clientv2.NewMsgRegisterCounterparty(fresh, prefix, "07-tendermint-7", creator), func(ctx sdk.Context) {
		clients.DeleteClientCreator(ctx, fresh)
	})

	// Upgrades of this chain
	state := func(change func(*tm.ClientState)) *tm.ClientState {
		s := tm.NewClientState("gaia-app-2", tm.DefaultTrustLevel, time.Hour, 2*time.Hour, time.Minute, clientv1.NewHeight(2, 101), commitment.GetSDKSpecs(), []string{"upgrade", "upgradedIBCState"})
		change(s)
		return s
	}
	schedule := func(name string, signer string, plan upgrade.Plan, client ibcexported.ClientState) *clientv1.MsgIBCSoftwareUpgrade {
		msg, err := clientv1.NewMsgIBCSoftwareUpgrade(signer, plan, client)
		require.NoError(t, err)
		add("upgrade: "+name, msg)
		return msg
	}
	same := func(*tm.ClientState) {}
	next := upgrade.Plan{Name: "next", Height: 101, Info: "info"}
	valid := schedule("next block", gov, next, state(same))
	schedule("later", gov, upgrade.Plan{Name: "later", Height: 500}, state(same))
	schedule("by a user", user, next, state(same))
	schedule("by nobody", "x", next, state(same))
	schedule("empty client", gov, next, &tm.ClientState{})
	schedule("client with little", gov, next, state(func(s *tm.ClientState) { s.ProofSpecs, s.UpgradePath, s.ChainId = nil, nil, "" }))
	schedule("frozen client", gov, next, state(func(s *tm.ClientState) { s.FrozenHeight = clientv1.NewHeight(0, 1) }))
	schedule("solo machine", gov, next, &solomachine.ClientState{Sequence: 1})
	schedule("wasm", gov, next, &ibcwasm.ClientState{Data: []byte{1}, Checksum: make([]byte, 32)})
	for i, plan := range []upgrade.Plan{{}, {Name: "x"}, {Name: "x", Height: -1}, {Name: "x", Height: 99}, {Name: "x", Height: 100}, {Height: 200}} {
		schedule(fmt.Sprintf("plan %d", i), gov, plan, state(same))
	}
	add("upgrade: no client", &clientv1.MsgIBCSoftwareUpgrade{Plan: next, Signer: gov})
	planned := func(plan upgrade.Plan) func(sdk.Context) {
		return func(ctx sdk.Context) {
			msg := *valid
			msg.Plan = plan
			_, err := app.MsgServiceRouter().Handler(&msg)(ctx, &msg)
			require.NoError(t, err)
		}
	}
	after("upgrade: another plan", valid, planned(upgrade.Plan{Name: "other", Height: 300}))
	after("upgrade: another plan without clients", &upgrade.MsgSoftwareUpgrade{Authority: gov, Plan: next}, planned(upgrade.Plan{Name: "other", Height: 300}))
	after("upgrade: cancelled", &upgrade.MsgCancelUpgrade{Authority: gov}, planned(next))
	after("block without an upgrade", nil, func(sdk.Context) {})
	after("block before an upgrade", nil, planned(next))
	after("block long before an upgrade", nil, planned(upgrade.Plan{Name: "later", Height: 102}))
	after("block before an upgrade without clients", nil, func(ctx sdk.Context) {
		require.NoError(t, app.UpgradeKeeper.ScheduleUpgrade(ctx, next))
	})

	// The fee market
	dec := math.LegacyMustNewDecFromStr
	market := func(name string, change func(*feemarket.Params)) {
		p := feemarket.DefaultAIMDParams()
		p.FeeDenom = "stake"
		change(&p)
		for before, enabled := range map[string]bool{"enabled": true, "disabled": false} {
			after("fee market, "+before+": "+name, &feemarket.MsgParams{Params: p, Authority: gov}, func(ctx sdk.Context) {
				old, err := app.FeeMarketKeeper.GetParams(ctx)
				require.NoError(t, err)
				old.Enabled = enabled
				require.NoError(t, app.FeeMarketKeeper.SetParams(ctx, old))
			})
		}
	}
	type M = feemarket.Params
	market("defaults", func(*M) {})
	market("off", func(p *M) { p.Enabled = false })
	market("no window", func(p *M) { p.Window = 0 })
	market("window of 1", func(p *M) { p.Window = 1 })
	market("window of 300", func(p *M) { p.Window = 300 })
	market("no denom", func(p *M) { p.FeeDenom = "" })
	market("negative", func(p *M) { p.Alpha, p.Beta, p.MinBaseGasPrice = dec("-1"), dec("-0.5"), dec("-0.001") })
	market("no numbers", func(p *M) { *p = feemarket.Params{Window: 2} })
	market("empty", func(p *M) { *p = feemarket.Params{} })
	market("large numbers", func(p *M) {
		p.Delta, p.MaxBlockUtilization = dec("123456789012345678901234567890.123456789012345678"), 1<<64-1
	})
	market("fees to stakers", func(p *M) { p.DistributeFees = true })
	for _, authority := range []string{user, "x", ""} {
		add("fee market: by "+authority, &feemarket.MsgParams{Params: feemarket.DefaultParams(), Authority: authority})
	}

	sort.SliceStable(cases, func(i, j int) bool { return cases[i].Name < cases[j].Name })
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
	start := kvs(nil, base)
	out.WriteString("{")
	lines("state", len(start), func(i int) any { return start[i] })
	out.WriteString(",")
	lines("cases", len(cases), func(i int) any { return cases[i] })
	out.WriteString("}\n")
	require.NoError(t, os.WriteFile(os.Getenv("OUT"), out.Bytes(), 0o644))
}
