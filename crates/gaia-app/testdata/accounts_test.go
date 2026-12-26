// Writes accounts.json, which src/accounts.rs reads: what Gaia does with
// messages that name accounts of modules, and with rewards that cannot go
// where their owner wants. In a checkout of Gaia v29.2.1, put this file and limits_test.go into a
// directory of its own below app/ and run
//
//	OUT=<path of accounts.json> go test ./app/<directory>/
package accounts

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
	"cosmossdk.io/x/feegrant"

	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"
	"github.com/cosmos/cosmos-sdk/crypto/keys/ed25519"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	"github.com/cosmos/cosmos-sdk/x/authz"
	bank "github.com/cosmos/cosmos-sdk/x/bank/types"
	distribution "github.com/cosmos/cosmos-sdk/x/distribution/types"
	staking "github.com/cosmos/cosmos-sdk/x/staking/types"
	"github.com/cosmos/gogoproto/proto"

	transfer "github.com/cosmos/ibc-go/v10/modules/apps/transfer/types"
	client "github.com/cosmos/ibc-go/v10/modules/core/02-client/types"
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
	Before  []KV    `json:"before,omitempty"`
	Changes []KV    `json:"changes"`
	Reset   bool    `json:"reset"`
	// What happens with less gas than it takes
	Limits []Limited `json:"limits,omitempty"`
}

var stores = []string{"acc", "bank", "distribution", "staking", "slashing", "ibc", "transfer", "tokenfactory", "liquid", "authz", "feegrant"}

// The modules of Gaia, one that it had, those that only Celestia has, and none.
var names = []string{
	"fee_collector", "distribution", "interchainaccounts", "mint", "bonded_tokens_pool", "not_bonded_tokens_pool",
	"gov", "transfer", "wasm", "feemarket", "feemarket-fee-collector", "tokenfactory",
	"consumer_rewards_pool", "hyperlane", "warp", "forwarding", "fibre", "nobody",
}

func TestFixtures(t *testing.T) {
	app := helpers.Setup(t)
	ctx := app.BaseApp.NewUncachedContext(false, cmtproto.Header{Height: 100, Time: time.Unix(1700000000, 0).UTC(), ChainID: "gaia-app"})
	n := math.NewInt
	coin := func(denom string, amount int64) sdk.Coin { return sdk.NewCoin(denom, n(amount)) }
	stake := func(amount int64) sdk.Coins { return sdk.NewCoins(coin("stake", amount)) }
	module := func(name string) sdk.AccAddress { return authtypes.NewModuleAddress(name) }
	run := func(msg sdk.Msg) {
		_, err := app.MsgServiceRouter().Handler(msg)(ctx, msg)
		require.NoError(t, err)
	}

	user, plain, operator := module("user"), module("plain"), module("operator")
	for _, name := range names {
		app.AccountKeeper.GetModuleAccount(ctx, name)
	}
	fund := func(to sdk.AccAddress, coins sdk.Coins) {
		require.NoError(t, app.BankKeeper.MintCoins(ctx, "mint", coins))
		require.NoError(t, app.BankKeeper.SendCoins(ctx, module("mint"), to, coins))
	}
	for _, to := range []sdk.AccAddress{user, plain, operator} {
		fund(to, stake(1000000000))
	}
	for _, name := range names {
		if name != "bonded_tokens_pool" && name != "not_bonded_tokens_pool" && name != "nobody" {
			fund(module(name), stake(100000000))
		}
	}

	// Two validators, and rewards for everyone who delegates to them.
	key := ed25519.GenPrivKeyFromSecret([]byte("validator")).PubKey()
	one := math.LegacyOneDec()
	create, err := staking.NewMsgCreateValidator(sdk.ValAddress(operator).String(), key, coin("stake", 5000000), staking.Description{Moniker: "second"},
		staking.NewCommissionRates(math.LegacyNewDecWithPrec(1, 1), one, one), n(1))
	require.NoError(t, err)
	run(create)
	all, err := app.StakingKeeper.GetAllValidators(ctx)
	require.NoError(t, err)
	second := sdk.ValAddress(operator).String()
	first := all[0].OperatorAddress
	if first == second {
		first = all[1].OperatorAddress
	}
	for _, who := range []sdk.AccAddress{user, plain, module("feemarket")} {
		run(staking.NewMsgDelegate(who.String(), second, coin("stake", 3000000)))
	}
	run(staking.NewMsgUndelegate(user.String(), second, coin("stake", 500000)))
	tokenize := func(who, owner sdk.AccAddress, amount int64) *liquid.MsgTokenizeShares {
		return &liquid.MsgTokenizeShares{DelegatorAddress: who.String(), ValidatorAddress: second, Amount: coin("stake", amount), TokenizedShareOwner: owner.String()}
	}
	run(tokenize(plain, module("feemarket"), 100000))
	run(tokenize(plain, plain, 100000))
	address, err := sdk.ValAddressFromBech32(second)
	require.NoError(t, err)
	validator, err := app.StakingKeeper.Validator(ctx, address)
	require.NoError(t, err)
	fund(module("distribution"), stake(100000))
	require.NoError(t, app.DistrKeeper.AllocateTokensToValidator(ctx, validator, sdk.NewDecCoins(sdk.NewDecCoinFromDec("stake", math.LegacyMustNewDecFromStr("98765.4321")))))
	// Addresses that were not blocked when they were chosen.
	pool := module("consumer_rewards_pool")
	require.NoError(t, app.DistrKeeper.SetDelegatorWithdrawAddr(ctx, user, pool))
	require.NoError(t, app.DistrKeeper.SetDelegatorWithdrawAddr(ctx, operator, pool))

	app.IBCKeeper.ChannelKeeper.SetChannel(ctx, "transfer", "channel-7", channel.Channel{State: channel.OPEN, ConnectionHops: []string{"connection-0"}})

	run(tokenfactory.NewMsgCreateDenom(user.String(), "coin"))
	run(tokenfactory.NewMsgCreateDenom(user.String(), "theirs"))
	ours, theirs := "factory/"+user.String()+"/coin", "factory/"+user.String()+"/theirs"
	run(tokenfactory.NewMsgMint(user.String(), coin(ours, 1000)))
	run(tokenfactory.NewMsgMint(user.String(), coin(theirs, 1000)))
	for _, name := range []string{"tokenfactory", "gov", "warp"} {
		require.NoError(t, app.BankKeeper.SendCoins(ctx, user, module(name), sdk.NewCoins(coin(theirs, 10))))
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

	allowance := &feegrant.BasicAllowance{SpendLimit: stake(5)}
	for _, name := range names {
		it := module(name)
		add("send: "+name, bank.NewMsgSend(user, it, stake(7)))
		add("send from: "+name, bank.NewMsgSend(it, user, stake(7)))
		add("multisend: "+name, bank.NewMsgMultiSend(bank.NewInput(user, stake(9)), []bank.Output{bank.NewOutput(plain, stake(4)), bank.NewOutput(it, stake(5))}))
		add("withdraw to: "+name, distribution.NewMsgSetWithdrawAddress(plain, it))
		add("fund pool: "+name, distribution.NewMsgFundCommunityPool(stake(3), it.String()))
		add("spend pool: "+name, &distribution.MsgCommunityPoolSpend{Authority: module("gov").String(), Recipient: it.String(), Amount: stake(1)})
		add("transfer: "+name, transfer.NewMsgTransfer("transfer", "channel-7", coin("stake", 3), it.String(), "x", client.ZeroHeight(), 1800000000000000000, ""))
		add("delegate: "+name, staking.NewMsgDelegate(it.String(), first, coin("stake", 11)))
		grant, err := authz.NewMsgGrant(user, it, authz.NewGenericAuthorization("/cosmos.bank.v1beta1.MsgSend"), nil)
		require.NoError(t, err)
		add("authz: "+name, grant)
		fees, err := feegrant.NewMsgGrantAllowance(allowance, user, it)
		require.NoError(t, err)
		add("feegrant: "+name, fees)
		add("tokenize for: "+name, tokenize(plain, it, 1000))
		add("give record: "+name, &liquid.MsgTransferTokenizeShareRecord{TokenizeShareRecordId: 2, Sender: plain.String(), NewOwner: it.String()})
		add("record reward: "+name, &liquid.MsgWithdrawTokenizeShareRecordReward{OwnerAddress: it.String(), RecordId: 1})
		add("record rewards: "+name, &liquid.MsgWithdrawAllTokenizeShareRecordReward{OwnerAddress: it.String()})
		add("create denom: "+name, tokenfactory.NewMsgCreateDenom(it.String(), "new"))
		add("mint: "+name, tokenfactory.NewMsgMintTo(user.String(), coin(ours, 5), it.String()))
		admin := func(ctx sdk.Context) {
			msg := tokenfactory.NewMsgChangeAdmin(user.String(), theirs, it.String())
			_, err := app.MsgServiceRouter().Handler(msg)(ctx, msg)
			require.NoError(t, err)
		}
		after("mint as admin: "+name, tokenfactory.NewMsgMint(it.String(), coin(theirs, 5)), admin)
		after("burn as admin: "+name, tokenfactory.NewMsgBurn(it.String(), coin(theirs, 5)), admin)
		after("mint, first use, "+name, tokenfactory.NewMsgMintTo(user.String(), coin(ours, 5), it.String()), func(ctx sdk.Context) {
			account := app.AccountKeeper.GetAccount(ctx, module("tokenfactory"))
			app.AccountKeeper.RemoveAccount(ctx, account)
		})
	}

	who := map[string]sdk.AccAddress{"blocked address": user, "ordinary address": plain, "blocked owner": module("feemarket")}
	for _, name := range []string{"blocked address", "ordinary address", "blocked owner"} {
		it := who[name]
		add("delegate, "+name, staking.NewMsgDelegate(it.String(), second, coin("stake", 11)))
		add("undelegate, "+name, staking.NewMsgUndelegate(it.String(), second, coin("stake", 11)))
		add("redelegate, "+name, staking.NewMsgBeginRedelegate(it.String(), second, first, coin("stake", 11)))
		add("cancel, "+name, staking.NewMsgCancelUnbondingDelegation(it.String(), second, 100, coin("stake", 11)))
		add("withdraw, "+name, distribution.NewMsgWithdrawDelegatorReward(it.String(), second))
		// Rewards that are too low to send any.
		after("withdraw again, "+name, distribution.NewMsgWithdrawDelegatorReward(it.String(), second), func(ctx sdk.Context) {
			require.NoError(t, app.DistrKeeper.SetDelegatorWithdrawAddr(ctx, it, plain))
			_, err := app.DistrKeeper.WithdrawDelegationRewards(ctx, it, address)
			require.NoError(t, err)
			require.NoError(t, app.DistrKeeper.SetDelegatorWithdrawAddr(ctx, it, it))
		})
		add("tokenize, "+name, tokenize(it, plain, 1000))
		add("tokenize all, "+name, tokenize(it, plain, 2400000))
	}
	add("commission, blocked address", distribution.NewMsgWithdrawValidatorCommission(second))
	after("commission", distribution.NewMsgWithdrawValidatorCommission(second), func(ctx sdk.Context) {
		require.NoError(t, app.DistrKeeper.SetDelegatorWithdrawAddr(ctx, operator, plain))
	})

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
