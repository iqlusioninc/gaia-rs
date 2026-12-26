// Writes vesting.json, which src/vesting.rs reads: how Gaia creates accounts
// whose tokens are released over time, and what these can do. In a checkout of
// Gaia v29.2.1, put this file and limits_test.go into a directory of its own below app/ and run
//
//	OUT=<path of vesting.json> go test ./app/<directory>/
package vesting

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
	"github.com/cosmos/cosmos-sdk/crypto/keys/ed25519"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	vesting "github.com/cosmos/cosmos-sdk/x/auth/vesting/types"
	bank "github.com/cosmos/cosmos-sdk/x/bank/types"
	distribution "github.com/cosmos/cosmos-sdk/x/distribution/types"
	staking "github.com/cosmos/cosmos-sdk/x/staking/types"
	"github.com/cosmos/gogoproto/proto"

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
	Before  []KV    `json:"before,omitempty"`
	Changes []KV    `json:"changes"`
	Reset   bool    `json:"reset"`
	// What happens with less gas than it takes
	Limits []Limited `json:"limits,omitempty"`
}

var stores = []string{"acc", "bank", "distribution", "staking", "slashing", "ibc", "transfer", "tokenfactory", "liquid", "authz", "feegrant"}

func TestFixtures(t *testing.T) {
	app := helpers.Setup(t)
	ctx := app.BaseApp.NewUncachedContext(false, cmtproto.Header{Height: 100, Time: time.Unix(1700000000, 0).UTC(), ChainID: "gaia-app"})
	n := math.NewInt
	coin := func(denom string, amount int64) sdk.Coin { return sdk.NewCoin(denom, n(amount)) }
	stake := func(amount int64) sdk.Coins { return sdk.NewCoins(coin("stake", amount)) }
	module := func(name string) sdk.AccAddress { return authtypes.NewModuleAddress(name) }

	user := module("user")
	require.NoError(t, app.BankKeeper.MintCoins(ctx, "mint", sdk.NewCoins(coin("stake", 1000000000), coin("other", 1000000000))))
	require.NoError(t, app.BankKeeper.SendCoins(ctx, module("mint"), user, sdk.NewCoins(coin("stake", 1000000000), coin("other", 1000000000))))
	app.BankKeeper.SetSendEnabled(ctx, "frozen", false)
	// Without the caps on liquid staking.
	require.NoError(t, app.LiquidKeeper.SetParams(ctx, liquid.Params{GlobalLiquidStakingCap: math.LegacyOneDec(), ValidatorLiquidStakingCap: math.LegacyOneDec()}))
	// The genesis validator has far fewer shares than tokens.
	key := ed25519.GenPrivKeyFromSecret([]byte("validator")).PubKey()
	one := math.LegacyOneDec()
	validator := sdk.ValAddress(user).String()
	create, err := staking.NewMsgCreateValidator(validator, key, coin("stake", 5000000), staking.Description{Moniker: "second"},
		staking.NewCommissionRates(math.LegacyNewDecWithPrec(1, 1), one, one), n(1))
	require.NoError(t, err)
	_, err = app.MsgServiceRouter().Handler(create)(ctx, create)
	require.NoError(t, err)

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
			c.Limits = limits(unchanged, c.Gas, func(ctx sdk.Context) error {
				msg := again(app.InterfaceRegistry(), c.Type, value)
				_, err := app.MsgServiceRouter().Handler(msg)(ctx, msg)
				return err
			})
		}()
		cases = append(cases, c)
	}
	add := func(name string, msg proto.Message) { after(name, msg, func(sdk.Context) {}) }

	const now = 1700000000
	it := module("new")
	raw := func(coins ...sdk.Coin) sdk.Coins { return coins }
	bad := map[string]sdk.Coins{
		"none": nil, "zero": raw(sdk.Coin{Denom: "stake", Amount: n(0)}), "negative": raw(sdk.Coin{Denom: "stake", Amount: n(-1)}),
		"unsorted": raw(coin("stake", 1), coin("other", 1)), "twice": raw(coin("stake", 1), coin("stake", 1)),
		"denom": raw(sdk.Coin{Denom: "1", Amount: n(1)}), "too much": stake(2000000000), "disabled": raw(coin("frozen", 1)), "two": raw(coin("other", 3), coin("stake", 4)),
	}
	kinds := []string{}
	for kind := range bad {
		kinds = append(kinds, kind)
	}
	sort.Strings(kinds)
	period := func(length int64, amount sdk.Coins) vesting.Period {
		return vesting.Period{Length: length, Amount: amount}
	}
	continuous := func(to sdk.AccAddress, amount sdk.Coins, end int64, delayed bool) *vesting.MsgCreateVestingAccount {
		return vesting.NewMsgCreateVestingAccount(user, to, amount, end, delayed)
	}
	for _, kind := range kinds {
		add("amount "+kind, continuous(it, bad[kind], now+100, false))
		add("locked amount "+kind, vesting.NewMsgCreatePermanentLockedAccount(user, it, bad[kind]))
		add("period amount "+kind, vesting.NewMsgCreatePeriodicVestingAccount(user, it, now, []vesting.Period{period(5, stake(1)), period(5, bad[kind])}))
	}
	for _, to := range []string{"gov", "mint", "consumer_rewards_pool", "warp", "user"} {
		add("to "+to, continuous(module(to), stake(5), now+100, false))
		add("locked to "+to, vesting.NewMsgCreatePermanentLockedAccount(user, module(to), stake(5)))
		add("periodic to "+to, vesting.NewMsgCreatePeriodicVestingAccount(user, module(to), now, []vesting.Period{period(5, stake(1))}))
	}
	for _, end := range []int64{-1, 0, 1, now - 1, now, now + 1, 1<<63 - 1} {
		for _, delayed := range []bool{false, true} {
			add(fmt.Sprintf("end %d, delayed: %t", end, delayed), continuous(it, stake(5), end, delayed))
		}
	}
	for i, m := range []struct {
		start   int64
		periods []vesting.Period
	}{
		{0, []vesting.Period{period(5, stake(1))}}, {-1, nil}, {1, nil}, {now, []vesting.Period{}},
		{1, []vesting.Period{period(0, stake(1))}}, {1, []vesting.Period{period(1, stake(1)), period(-1, stake(1))}},
		{now, []vesting.Period{period(5, stake(1)), period(6, sdk.NewCoins(coin("other", 2))), period(7, sdk.NewCoins(coin("other", 3), coin("stake", 4)))}},
		{now, []vesting.Period{period(1<<63-1, stake(1))}}, {now, []vesting.Period{period(1<<63-1, stake(1)), period(1<<63-1, stake(1))}},
		{now, []vesting.Period{period(1<<63-1, stake(1)), period(1<<63-1, stake(1)), period(5, stake(1))}},
	} {
		add(fmt.Sprintf("periods %d", i), vesting.NewMsgCreatePeriodicVestingAccount(user, it, m.start, m.periods))
	}
	for _, at := range []string{"", "x", "cosmosvaloper1x", sdk.ValAddress(it).String()} {
		add("from address "+at, &vesting.MsgCreateVestingAccount{FromAddress: at, ToAddress: it.String()})
		add("to address "+at, &vesting.MsgCreateVestingAccount{FromAddress: user.String(), ToAddress: at})
		add("locked, from address "+at, &vesting.MsgCreatePermanentLockedAccount{FromAddress: at, ToAddress: it.String()})
		add("locked, to address "+at, &vesting.MsgCreatePermanentLockedAccount{FromAddress: user.String(), ToAddress: at})
		add("periodic, from address "+at, &vesting.MsgCreatePeriodicVestingAccount{FromAddress: at, ToAddress: it.String()})
		add("periodic, to address "+at, &vesting.MsgCreatePeriodicVestingAccount{FromAddress: user.String(), ToAddress: at})
	}

	// Accounts at different stages, which have 1000 locked at first and 50 more.
	thousand := stake(1000)
	stages := []struct {
		name    string
		created int64
		msg     sdk.Msg
	}{
		{"continuous, new", now, continuous(it, thousand, now+300, false)},
		{"continuous, third", now - 100, continuous(it, thousand, now+200, false)},
		{"continuous, over", now - 100, continuous(it, thousand, now, false)},
		{"delayed", now - 100, continuous(it, thousand, now+1, true)},
		{"delayed, over", now - 100, continuous(it, thousand, now, true)},
		{"locked", now - 100, vesting.NewMsgCreatePermanentLockedAccount(user, it, thousand)},
		{"periodic, future", now - 100, vesting.NewMsgCreatePeriodicVestingAccount(user, it, now+5, []vesting.Period{period(5, thousand)})},
		{"periodic, second", now - 100, vesting.NewMsgCreatePeriodicVestingAccount(user, it, now-100, []vesting.Period{period(50, stake(300)), period(50, stake(200)), period(50, stake(500))})},
		{"periodic, over", now - 100, vesting.NewMsgCreatePeriodicVestingAccount(user, it, now-100, []vesting.Period{period(50, stake(300)), period(50, stake(700))})},
	}
	for _, stage := range stages {
		setUp := func(delegated int64) func(sdk.Context) {
			return func(ctx sdk.Context) {
				run := func(msg sdk.Msg) {
					_, err := app.MsgServiceRouter().Handler(msg)(ctx, msg)
					require.NoError(t, err)
				}
				_, err := app.MsgServiceRouter().Handler(stage.msg)(ctx.WithBlockTime(time.Unix(stage.created, 0).UTC()), stage.msg)
				require.NoError(t, err)
				run(bank.NewMsgSend(user, it, stake(50)))
				if delegated > 0 {
					run(staking.NewMsgDelegate(it.String(), validator, coin("stake", delegated)))
				}
			}
		}
		for _, amount := range []int64{50, 51, 333, 383, 384, 550, 551, 1050, 1051} {
			after(fmt.Sprintf("send %d, %s", amount, stage.name), bank.NewMsgSend(it, user, stake(amount)), setUp(0))
			after(fmt.Sprintf("send %d after delegating, %s", amount, stage.name), bank.NewMsgSend(it, user, stake(amount)), setUp(400))
			after(fmt.Sprintf("delegate %d, %s", amount, stage.name), staking.NewMsgDelegate(it.String(), validator, coin("stake", amount)), setUp(0))
			after(fmt.Sprintf("tokenize %d, %s", amount, stage.name), &liquid.MsgTokenizeShares{DelegatorAddress: it.String(), ValidatorAddress: validator, Amount: coin("stake", amount), TokenizedShareOwner: it.String()}, setUp(1050))
		}
		after("undelegate, "+stage.name, staking.NewMsgUndelegate(it.String(), validator, coin("stake", 100)), setUp(1050))
		after("fund the pool, "+stage.name, distribution.NewMsgFundCommunityPool(stake(60), it.String()), setUp(0))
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
