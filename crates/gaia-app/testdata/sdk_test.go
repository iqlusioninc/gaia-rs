// Writes sdk.json, which src/sdk_messages.rs reads: what Gaia does with
// messages of the Cosmos SDK that the shared crates handle. In a checkout of
// Gaia v29.2.1, put this file and limits_test.go into a directory of its own below app/ and run
//
//	OUT=<path of sdk.json> go test ./app/<directory>/
package sdkmsgs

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
	evidence "cosmossdk.io/x/evidence/types"
	"cosmossdk.io/x/feegrant"
	upgrade "cosmossdk.io/x/upgrade/types"

	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"
	"github.com/cosmos/cosmos-sdk/crypto/keys/ed25519"
	"github.com/cosmos/cosmos-sdk/crypto/keys/secp256k1"
	cryptotypes "github.com/cosmos/cosmos-sdk/crypto/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	"github.com/cosmos/cosmos-sdk/x/authz"
	bank "github.com/cosmos/cosmos-sdk/x/bank/types"
	distribution "github.com/cosmos/cosmos-sdk/x/distribution/types"
	govv1 "github.com/cosmos/cosmos-sdk/x/gov/types/v1"
	govv1beta1 "github.com/cosmos/cosmos-sdk/x/gov/types/v1beta1"
	mint "github.com/cosmos/cosmos-sdk/x/mint/types"
	proposaltypes "github.com/cosmos/cosmos-sdk/x/params/types/proposal"
	slashing "github.com/cosmos/cosmos-sdk/x/slashing/types"
	staking "github.com/cosmos/cosmos-sdk/x/staking/types"
	"github.com/cosmos/gogoproto/proto"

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

var stores = []string{"acc", "bank", "distribution", "staking", "slashing", "ibc", "transfer", "tokenfactory", "liquid", "authz", "feegrant", "gov", "mint", "upgrade", "evidence"}

func TestFixtures(t *testing.T) {
	app := helpers.Setup(t)
	ctx := app.BaseApp.NewUncachedContext(false, cmtproto.Header{Height: 100, Time: time.Unix(1700000000, 0).UTC(), ChainID: "gaia-app"})
	ctx = ctx.WithHeaderInfo(header.Info{Height: 100, Time: ctx.BlockTime(), ChainID: "gaia-app"})
	n := math.NewInt
	coin := func(denom string, amount int64) sdk.Coin { return sdk.NewCoin(denom, n(amount)) }
	stake := func(amount int64) sdk.Coins { return sdk.NewCoins(coin("stake", amount)) }
	module := func(name string) sdk.AccAddress { return authtypes.NewModuleAddress(name) }
	run := func(msg sdk.Msg) {
		_, err := app.MsgServiceRouter().Handler(msg)(ctx, msg)
		require.NoError(t, err)
	}

	user, plain, operator, gov := module("user"), module("plain"), module("operator"), module("gov").String()
	for _, to := range []sdk.AccAddress{user, plain, operator} {
		coins := sdk.NewCoins(coin("stake", 1000000000), coin("other", 1000))
		require.NoError(t, app.BankKeeper.MintCoins(ctx, "mint", coins))
		require.NoError(t, app.BankKeeper.SendCoins(ctx, module("mint"), to, coins))
	}
	dec := math.LegacyMustNewDecFromStr
	key := func(seed string) cryptotypes.PubKey { return ed25519.GenPrivKeyFromSecret([]byte(seed)).PubKey() }
	validator := func(who sdk.AccAddress, pub cryptotypes.PubKey, change func(*staking.MsgCreateValidator)) *staking.MsgCreateValidator {
		msg, err := staking.NewMsgCreateValidator(sdk.ValAddress(who).String(), pub, coin("stake", 5000000), staking.Description{Moniker: "second"},
			staking.NewCommissionRates(dec("0.1"), dec("0.5"), dec("0.05")), n(1))
		require.NoError(t, err)
		change(msg)
		return msg
	}
	same := func(*staking.MsgCreateValidator) {}
	run(validator(operator, key("validator"), same))
	second := sdk.ValAddress(operator).String()
	for _, who := range []sdk.AccAddress{user, plain} {
		run(staking.NewMsgDelegate(who.String(), second, coin("stake", 3000000)))
	}
	run(staking.NewMsgUndelegate(user.String(), second, coin("stake", 500000)))

	send := func(from string) sdk.Msg {
		return &bank.MsgSend{FromAddress: from, ToAddress: plain.String(), Amount: stake(1)}
	}
	propose := func(deposit int64, expedited bool, msgs ...sdk.Msg) *govv1.MsgSubmitProposal {
		msg, err := govv1.NewMsgSubmitProposal(msgs, sdk.Coins{coin("stake", deposit)}, user.String(), "", "Title", "Summary", expedited)
		require.NoError(t, err)
		return msg
	}
	run(propose(1000000, false, send(gov)))  // 1 waits for deposits
	run(propose(10000000, false, send(gov))) // 2 can be voted on
	run(propose(50000000, true, send(gov)))  // 3 as well, for less time
	run(govv1.NewMsgVote(plain, 2, govv1.OptionYes, ""))
	expiry := ctx.BlockTime().Add(time.Hour)
	grant := func(granter, grantee sdk.AccAddress, authorization authz.Authorization, until *time.Time) *authz.MsgGrant {
		msg, err := authz.NewMsgGrant(granter, grantee, authorization, until)
		require.NoError(t, err)
		return msg
	}
	run(grant(user, plain, bank.NewSendAuthorization(stake(10), nil), &expiry))
	run(grant(user, plain, authz.NewGenericAuthorization("/cosmos.gov.v1.MsgVote"), nil))
	limit := coin("stake", 100)
	operatorAddress, err := sdk.ValAddressFromBech32(second)
	require.NoError(t, err)
	stakeAuthorization := func(allow, deny []sdk.ValAddress, kind staking.AuthorizationType, limit *sdk.Coin) authz.Authorization {
		a, err := staking.NewStakeAuthorization(allow, deny, kind, limit)
		require.NoError(t, err)
		return a
	}
	run(grant(user, plain, stakeAuthorization([]sdk.ValAddress{operatorAddress}, nil, staking.AuthorizationType_AUTHORIZATION_TYPE_DELEGATE, &limit), nil))
	run(grant(user, plain, stakeAuthorization(nil, []sdk.ValAddress{operatorAddress}, staking.AuthorizationType_AUTHORIZATION_TYPE_UNDELEGATE, nil), nil))
	allow := func(granter, grantee sdk.AccAddress, allowance feegrant.FeeAllowanceI) *feegrant.MsgGrantAllowance {
		msg, err := feegrant.NewMsgGrantAllowance(allowance, granter, grantee)
		require.NoError(t, err)
		return msg
	}
	run(allow(user, plain, &feegrant.BasicAllowance{SpendLimit: stake(5), Expiration: &expiry}))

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

	// Governance
	for _, deposit := range []int64{0, 99999, 100000, 9999999, 10000000, 49999999, 50000000, 2000000000} {
		for _, expedited := range []bool{false, true} {
			add(fmt.Sprintf("propose with %d, expedited: %t", deposit, expedited), propose(deposit, expedited, send(gov)))
		}
	}
	proposal := func(name string, change func(*govv1.MsgSubmitProposal), msgs ...sdk.Msg) {
		msg := propose(10000000, false, msgs...)
		change(msg)
		add("propose: "+name, msg)
	}
	type P = govv1.MsgSubmitProposal
	proposal("no messages", func(*P) {})
	proposal("only metadata", func(m *P) { m.Metadata = "ipfs://x" })
	proposal("two messages", func(*P) {}, send(gov), &bank.MsgUpdateParams{Authority: gov})
	proposal("another signer", func(*P) {}, send(user.String()))
	proposal("no title", func(m *P) { m.Title = "" }, send(gov))
	proposal("no summary", func(m *P) { m.Summary = "" }, send(gov))
	for _, length := range []int{255, 256, 10200, 10201} {
		proposal(fmt.Sprintf("title of %d", length), func(m *P) { m.Title = strings.Repeat("t", length) }, send(gov))
		proposal(fmt.Sprintf("summary of %d", length), func(m *P) { m.Summary = strings.Repeat("t", length) }, send(gov))
		proposal(fmt.Sprintf("metadata of %d", length), func(m *P) { m.Metadata = strings.Repeat("t", length) }, send(gov))
	}
	for _, metadata := range []string{`{"title":"Title","summary":"Summary"}`, `{"title":"Other","summary":"Summary"}`, `{"title":"Title"}`, `{}`, `{`, `null`, `{"TITLE":"Title","summary":"Summary","authors":"x"}`} {
		proposal("metadata "+metadata, func(m *P) { m.Metadata = metadata }, send(gov))
	}
	proposal("no proposer", func(m *P) { m.Proposer = "" }, send(gov))
	proposal("another denom", func(m *P) { m.InitialDeposit = sdk.Coins{coin("other", 5)} }, send(gov))
	proposal("two denoms", func(m *P) { m.InitialDeposit = sdk.Coins{coin("other", 5), coin("stake", 10000000)} }, send(gov))
	proposal("no deposit", func(m *P) { m.InitialDeposit = nil }, send(gov))
	proposal("negative deposit", func(m *P) { m.InitialDeposit = sdk.Coins{{Denom: "stake", Amount: n(-1)}} }, send(gov))
	proposal("invalid upgrade", func(*P) {}, &upgrade.MsgSoftwareUpgrade{Authority: gov})

	legacy := func(name string, content govv1beta1.Content, deposit int64) {
		msg, err := govv1beta1.NewMsgSubmitProposal(content, sdk.Coins{coin("stake", deposit)}, user)
		require.NoError(t, err)
		add("legacy proposal: "+name, msg)
	}
	text := func(title, description string) govv1beta1.Content {
		return govv1beta1.NewTextProposal(title, description)
	}
	legacy("text", text("Title", "Description"), 10000000)
	legacy("text, low deposit", text("Title", "Description"), 100000)
	legacy("text, too low deposit", text("Title", "Description"), 1)
	legacy("no title", text(" ", "Description"), 10000000)
	legacy("no description", text("Title", ""), 10000000)
	legacy("blank description", text("Title", " "), 10000000)
	for _, length := range []int{140, 141, 256, 10000, 10001} {
		legacy(fmt.Sprintf("title of %d", length), text(strings.Repeat("t", length), "Description"), 10000000)
		legacy(fmt.Sprintf("description of %d", length), text("Title", strings.Repeat("t", length)), 10000000)
	}
	legacy("parameters", proposaltypes.NewParameterChangeProposal("Title", "Description", []proposaltypes.ParamChange{proposaltypes.NewParamChange("staking", "MaxValidators", "1")}), 10000000)
	legacy("no parameters", proposaltypes.NewParameterChangeProposal("Title", "Description", nil), 10000000)
	legacy("spend", &distribution.CommunityPoolSpendProposal{Title: "Title", Description: "Description", Recipient: plain.String(), Amount: stake(1)}, 10000000) //nolint:staticcheck
	legacy("upgrade", &upgrade.SoftwareUpgradeProposal{Title: "Title", Description: "Description", Plan: upgrade.Plan{Name: "x", Height: 500}}, 10000000)        //nolint:staticcheck
	legacy("invalid upgrade", &upgrade.SoftwareUpgradeProposal{Title: "Title", Description: "Description"}, 10000000)                                            //nolint:staticcheck
	legacy("cancel upgrade", &upgrade.CancelSoftwareUpgradeProposal{Title: "Title", Description: "Description"}, 10000000)                                       //nolint:staticcheck
	add("legacy proposal: none", &govv1beta1.MsgSubmitProposal{InitialDeposit: stake(10000000), Proposer: user.String()})
	for name, authority := range map[string]string{"governance": gov} {
		for kind, content := range map[string]govv1beta1.Content{"text": text("Title", "Description")} {
			msg, err := govv1.NewLegacyContent(content, authority)
			require.NoError(t, err)
			add("legacy "+kind+" by "+name, msg)
		}
	}
	execText, err := govv1.NewLegacyContent(text("Title", "Description"), user.String())
	require.NoError(t, err)
	add("legacy text by another", execText)
	execUpgrade, err := govv1.NewLegacyContent(&upgrade.CancelSoftwareUpgradeProposal{Title: "Title", Description: "Description"}, gov) //nolint:staticcheck
	require.NoError(t, err)
	add("legacy cancel by governance", execUpgrade)
	add("legacy nothing", &govv1.MsgExecLegacyContent{Authority: gov})
	proposal("legacy text", func(*P) {}, execText)
	execText.Authority = gov
	proposal("legacy text by governance", func(*P) {}, execText)
	proposal("legacy cancel by governance", func(*P) {}, execUpgrade)

	for id := uint64(0); id <= 4; id++ {
		for _, amount := range []int64{0, 1, 99999, 100000, 9000000, 2000000000} {
			add(fmt.Sprintf("deposit %d on %d", amount, id), govv1.NewMsgDeposit(plain, id, sdk.Coins{{Denom: "stake", Amount: n(amount)}}))
		}
		add(fmt.Sprintf("legacy deposit on %d", id), govv1beta1.NewMsgDeposit(user, id, stake(9000000)))
		add(fmt.Sprintf("deposit another denom on %d", id), govv1.NewMsgDeposit(plain, id, sdk.Coins{coin("other", 5)}))
		add(fmt.Sprintf("deposit nothing on %d", id), govv1.NewMsgDeposit(plain, id, nil))
		add(fmt.Sprintf("cancel %d", id), govv1.NewMsgCancelProposal(id, user.String()))
		add(fmt.Sprintf("cancel another's %d", id), govv1.NewMsgCancelProposal(id, plain.String()))
		for option := govv1.VoteOption(-1); option <= 5; option++ {
			add(fmt.Sprintf("vote %d on %d", option, id), govv1.NewMsgVote(user, id, option, "why"))
			add(fmt.Sprintf("legacy vote %d on %d", option, id), govv1beta1.NewMsgVote(plain, id, govv1beta1.VoteOption(option)))
		}
	}
	add("vote with long metadata", govv1.NewMsgVote(user, 2, govv1.OptionYes, strings.Repeat("m", 256)))
	add("vote without stake", govv1.NewMsgVote(module("nobody"), 2, govv1.OptionYes, ""))
	for i, weights := range [][]string{{"1"}, {"0.5", "0.5"}, {"0.3", "0.3", "0.4"}, {"0.5"}, {"0.6", "0.6"}, {"0", "1"}, {"-1", "2"}, {"x"}, {""}, {}, {"0.25", "0.25", "0.25", "0.25"}, {"0.2", "0.2", "0.2", "0.2", "0.2"}, {"1.0000000000000000001"}} {
		var options govv1.WeightedVoteOptions
		for j, weight := range weights {
			options = append(options, &govv1.WeightedVoteOption{Option: govv1.VoteOption(j + 1), Weight: weight})
		}
		add(fmt.Sprintf("weighted vote %d", i), govv1.NewMsgVoteWeighted(user, 2, options, ""))
	}
	add("weighted vote twice", govv1.NewMsgVoteWeighted(user, 2, govv1.WeightedVoteOptions{{Option: 1, Weight: "0.5"}, {Option: 1, Weight: "0.5"}}, ""))
	add("legacy weighted vote", govv1beta1.NewMsgVoteWeighted(user, 2, govv1beta1.WeightedVoteOptions{{Option: 1, Weight: dec("0.7")}, {Option: 3, Weight: dec("0.3")}}))
	add("legacy weighted vote, low", govv1beta1.NewMsgVoteWeighted(user, 2, govv1beta1.WeightedVoteOptions{{Option: 1, Weight: dec("0.7")}}))

	// Authorizations
	exec := func(name string, grantee sdk.AccAddress, msgs ...sdk.Msg) {
		msg := authz.NewMsgExec(grantee, msgs)
		add("exec: "+name, &msg)
	}
	from := func(amount int64) sdk.Msg { return bank.NewMsgSend(user, operator, stake(amount)) }
	exec("send some", plain, from(4))
	exec("send all", plain, from(10))
	exec("send too much", plain, from(11))
	exec("send twice", plain, from(4), from(5))
	exec("send too often", plain, from(6), from(5))
	exec("send own", plain, send(plain.String()), from(1))
	exec("not granted", operator, from(1))
	exec("nothing", plain)
	exec("vote", plain, govv1.NewMsgVote(user, 2, govv1.OptionNo, ""))
	exec("legacy vote", plain, govv1beta1.NewMsgVote(user, 2, govv1beta1.OptionNo))
	exec("delegate", plain, staking.NewMsgDelegate(user.String(), second, coin("stake", 40)))
	exec("delegate all", plain, staking.NewMsgDelegate(user.String(), second, coin("stake", 100)))
	exec("delegate too much", plain, staking.NewMsgDelegate(user.String(), second, coin("stake", 101)))
	exec("undelegate from one that is denied", plain, staking.NewMsgUndelegate(user.String(), second, coin("stake", 4)))
	nested := authz.NewMsgExec(plain, []sdk.Msg{from(2)})
	exec("nested", plain, &nested)
	after("exec: late", func() proto.Message { msg := authz.NewMsgExec(plain, []sdk.Msg{from(2)}); return &msg }(), func(ctx sdk.Context) {
		past := ctx.BlockTime()
		require.NoError(t, app.AuthzKeeper.SaveGrant(ctx.WithBlockTime(past.Add(-time.Hour)), plain, user, bank.NewSendAuthorization(stake(10), nil), &past))
	})
	now, before := ctx.BlockTime(), ctx.BlockTime().Add(-time.Second)
	for name, until := range map[string]*time.Time{"never": nil, "later": &expiry} {
		add("grant, expires "+name, grant(plain, user, bank.NewSendAuthorization(stake(10), []sdk.AccAddress{operator}), until))
	}
	raw := grant(plain, user, authz.NewGenericAuthorization("/cosmos.bank.v1beta1.MsgSend"), nil)
	for i, until := range []time.Time{now, before} {
		x := *raw
		x.Grant.Expiration = &until
		add(fmt.Sprintf("grant, too late %d", i), &x)
	}
	add("grant again", grant(user, plain, bank.NewSendAuthorization(stake(3), nil), nil))
	add("grant to oneself", &authz.MsgGrant{Granter: user.String(), Grantee: user.String(), Grant: raw.Grant})
	add("grant to a new account", grant(user, module("nobody"), authz.NewGenericAuthorization("/cosmos.bank.v1beta1.MsgSend"), nil))
	add("grant for an unknown message", grant(user, operator, authz.NewGenericAuthorization("/x"), nil))
	add("grant nothing", &authz.MsgGrant{Granter: user.String(), Grantee: plain.String()})
	add("grant sending no coins", &authz.MsgGrant{Granter: user.String(), Grantee: plain.String(), Grant: grant(user, plain, &bank.SendAuthorization{}, nil).Grant})
	for _, kind := range []staking.AuthorizationType{1, 2, 3, 4} {
		add(fmt.Sprintf("grant staking %d", kind), grant(plain, user, stakeAuthorization([]sdk.ValAddress{operatorAddress}, nil, kind, nil), nil))
	}
	for _, kind := range []string{"/cosmos.bank.v1beta1.MsgSend", "/cosmos.gov.v1.MsgVote", "/x", ""} {
		add("revoke "+kind, &authz.MsgRevoke{Granter: user.String(), Grantee: plain.String(), MsgTypeUrl: kind})
	}
	add("revoke from oneself", &authz.MsgRevoke{Granter: user.String(), Grantee: user.String(), MsgTypeUrl: "/x"})

	// Fees
	basic := &feegrant.BasicAllowance{SpendLimit: stake(5), Expiration: &expiry}
	limited, err := feegrant.NewAllowedMsgAllowance(basic, []string{"/cosmos.bank.v1beta1.MsgSend"})
	require.NoError(t, err)
	none, err := feegrant.NewAllowedMsgAllowance(basic, nil)
	require.NoError(t, err)
	periodic := func(change func(*feegrant.PeriodicAllowance)) *feegrant.PeriodicAllowance {
		a := &feegrant.PeriodicAllowance{Basic: *basic, Period: time.Minute, PeriodSpendLimit: stake(2), PeriodCanSpend: stake(2), PeriodReset: expiry}
		change(a)
		return a
	}
	type F = feegrant.PeriodicAllowance
	for name, allowance := range map[string]feegrant.FeeAllowanceI{
		"basic": basic, "no limit": &feegrant.BasicAllowance{}, "late": &feegrant.BasicAllowance{Expiration: &before}, "now": &feegrant.BasicAllowance{Expiration: &now},
		"negative": &feegrant.BasicAllowance{SpendLimit: sdk.Coins{{Denom: "stake", Amount: n(-1)}}}, "zero": &feegrant.BasicAllowance{SpendLimit: sdk.Coins{{Denom: "stake", Amount: n(0)}}},
		"limited": limited, "limited to none": none,
		"periodic": periodic(func(*F) {}), "periodic, no reset": periodic(func(a *F) { a.PeriodReset = time.Time{} }), "periodic, no period": periodic(func(a *F) { a.Period = 0 }),
		"periodic, no limit": periodic(func(a *F) { a.PeriodSpendLimit = nil }), "periodic, another denom": periodic(func(a *F) { a.PeriodSpendLimit = sdk.Coins{coin("other", 1)} }),
		"periodic, can spend less": periodic(func(a *F) { a.PeriodCanSpend = stake(1) }), "periodic, can spend nothing": periodic(func(a *F) { a.PeriodCanSpend = nil }),
	} {
		add("allowance: "+name, allow(plain, user, allowance))
		add("allowance for a new account: "+name, allow(plain, module("nobody"), allowance))
	}
	add("allowance again", allow(user, plain, basic))
	add("allowance for oneself", allow(user, user, basic))
	add("no allowance", &feegrant.MsgGrantAllowance{Granter: user.String(), Grantee: operator.String()})
	for _, grantee := range []sdk.AccAddress{plain, operator, user} {
		revoke := feegrant.NewMsgRevokeAllowance(user, grantee)
		add("revoke allowance of "+grantee.String(), &revoke)
	}
	add("prune", &feegrant.MsgPruneAllowances{Pruner: user.String()})
	add("prune: no address", &feegrant.MsgPruneAllowances{Pruner: "x"})

	// Validators
	third := module("third")
	fund := func(ctx sdk.Context) {
		require.NoError(t, app.BankKeeper.SendCoins(ctx, user, third, stake(100000000)))
	}
	type V = staking.MsgCreateValidator
	secp := secp256k1.GenPrivKeyFromSecret([]byte("validator")).PubKey()
	for _, v := range []struct {
		name   string
		key    cryptotypes.PubKey
		change func(*V)
	}{
		{"valid", key("third"), same}, {"used key", key("validator"), same}, {"another type of key", secp, same},
		{"no moniker", key("third"), func(m *V) { m.Description.Moniker = "" }}, {"long moniker", key("third"), func(m *V) { m.Description.Moniker = strings.Repeat("m", 71) }},
		{"long website", key("third"), func(m *V) { m.Description.Website = strings.Repeat("m", 141) }}, {"long details", key("third"), func(m *V) { m.Description.Details = strings.Repeat("m", 281) }},
		{"no commission", key("third"), func(m *V) { m.Commission = staking.NewCommissionRates(dec("0"), dec("0"), dec("0")) }},
		{"commission of 60%", key("third"), func(m *V) { m.Commission = staking.NewCommissionRates(dec("0.6"), dec("1"), dec("1")) }},
		{"commission over the highest", key("third"), func(m *V) { m.Commission.Rate = dec("0.51") }},
		{"change over the highest", key("third"), func(m *V) { m.Commission.MaxChangeRate = dec("0.51") }},
		{"commission of 100%", key("third"), func(m *V) { m.Commission = staking.NewCommissionRates(dec("1"), dec("1"), dec("1")) }},
		{"commission over 100%", key("third"), func(m *V) { m.Commission = staking.NewCommissionRates(dec("1.1"), dec("1"), dec("1")) }},
		{"highest over 1", key("third"), func(m *V) { m.Commission.MaxRate = dec("1.1") }},
		{"negative commission", key("third"), func(m *V) { m.Commission.Rate = dec("-0.1") }},
		{"no self-delegation", key("third"), func(m *V) { m.MinSelfDelegation = n(0) }}, {"low value", key("third"), func(m *V) { m.MinSelfDelegation = n(5000001) }},
		{"another denom", key("third"), func(m *V) { m.Value.Denom = "other" }}, {"no value", key("third"), func(m *V) { m.Value.Amount = n(0) }},
		{"too much", key("third"), func(m *V) { m.Value.Amount = n(2000000000) }},
	} {
		after("create validator: "+v.name, validator(third, v.key, v.change), fund)
	}
	add("create validator again", validator(operator, key("third"), same))
	edit := func(name string, description staking.Description, rate *math.LegacyDec, self *math.Int) {
		add("edit validator: "+name, staking.NewMsgEditValidator(second, description, rate, self))
		after("edit validator later: "+name, staking.NewMsgEditValidator(second, description, rate, self), func(ctx sdk.Context) {
			v, err := app.StakingKeeper.GetValidator(ctx, operatorAddress)
			require.NoError(t, err)
			if strings.HasPrefix(name, "high") {
				v.Commission.MaxRate, v.Commission.MaxChangeRate = dec("1"), dec("1")
			}
			v.Commission.UpdateTime = ctx.BlockTime().Add(-25 * time.Hour)
			require.NoError(t, app.StakingKeeper.SetValidator(ctx, v))
		})
	}
	d := func(s string) *math.LegacyDec { x := dec(s); return &x }
	z := func(i int64) *math.Int { x := n(i); return &x }
	keep := staking.Description{Moniker: staking.DoNotModifyDesc, Identity: staking.DoNotModifyDesc, Website: staking.DoNotModifyDesc, SecurityContact: staking.DoNotModifyDesc, Details: staking.DoNotModifyDesc}
	edit("nothing", keep, nil, nil)
	edit("description", staking.Description{Moniker: "new", Details: "x"}, nil, nil)
	edit("empty description", staking.Description{}, nil, nil)
	edit("rate", keep, d("0.15"), nil)
	edit("rate by too much", keep, d("0.16"), nil)
	edit("rate over the highest", keep, d("0.51"), nil)
	edit("negative rate", keep, d("-0.01"), nil)
	edit("rate over 1", keep, d("1.01"), nil)
	edit("high rate", keep, d("0.61"), nil)
	edit("highest rate", keep, d("1"), nil)
	edit("more self-delegation", keep, nil, z(5))
	edit("less self-delegation", keep, nil, z(1))
	edit("no self-delegation", keep, nil, z(0))
	edit("too much self-delegation", keep, nil, z(5000001))
	add("unjail", slashing.NewMsgUnjail(second))
	add("unjail none", slashing.NewMsgUnjail(sdk.ValAddress(user).String()))
	add("unjail: no address", slashing.NewMsgUnjail("x"))
	for _, amount := range []int64{0, 1, 2999999, 3000000, 3000001} {
		for name, denom := range map[string]string{"": "stake", " of another denom": "other"} {
			value := sdk.Coin{Denom: denom, Amount: n(amount)}
			add(fmt.Sprintf("delegate %d%s", amount, name), staking.NewMsgDelegate(plain.String(), second, value))
			add(fmt.Sprintf("undelegate %d%s", amount, name), staking.NewMsgUndelegate(plain.String(), second, value))
			add(fmt.Sprintf("redelegate %d%s", amount, name), staking.NewMsgBeginRedelegate(plain.String(), second, second, value))
		}
	}
	for _, amount := range []int64{0, 1, 499999, 500000, 500001} {
		add(fmt.Sprintf("cancel undelegating %d", amount), staking.NewMsgCancelUnbondingDelegation(user.String(), second, 100, sdk.Coin{Denom: "stake", Amount: n(amount)}))
	}
	add("cancel undelegating at another height", staking.NewMsgCancelUnbondingDelegation(user.String(), second, 99, coin("stake", 1)))

	// Settings and others
	other := user.String()
	for name, authority := range map[string]string{"governance": gov, "another": other, "nobody": "x"} {
		bankParams, slashingParams, stakingParams, distributionParams, mintParams, govParams := bank.DefaultParams(), slashing.DefaultParams(), staking.DefaultParams(), distribution.DefaultParams(), mint.DefaultParams(), govv1.DefaultParams()
		bankParams.DefaultSendEnabled = false
		slashingParams.SignedBlocksWindow = 77
		stakingParams.MaxValidators = 7
		stakingParams.BondDenom = "stake"
		distributionParams.CommunityTax = dec("0.3")
		mintParams.BlocksPerYear = 9
		govParams.Quorum = "0.4"
		add("bank settings by "+name, &bank.MsgUpdateParams{Authority: authority, Params: bankParams})
		add("slashing settings by "+name, &slashing.MsgUpdateParams{Authority: authority, Params: slashingParams})
		add("staking settings by "+name, &staking.MsgUpdateParams{Authority: authority, Params: stakingParams})
		add("distribution settings by "+name, &distribution.MsgUpdateParams{Authority: authority, Params: distributionParams})
		add("mint settings by "+name, &mint.MsgUpdateParams{Authority: authority, Params: mintParams})
		add("gov settings by "+name, &govv1.MsgUpdateParams{Authority: authority, Params: govParams})
		add("upgrade by "+name, &upgrade.MsgSoftwareUpgrade{Authority: authority, Plan: upgrade.Plan{Name: "next", Height: 500, Info: "x"}})
		add("cancel upgrade by "+name, &upgrade.MsgCancelUpgrade{Authority: authority})
		add("send enabled by "+name, &bank.MsgSetSendEnabled{Authority: authority, SendEnabled: []*bank.SendEnabled{{Denom: "stake", Enabled: false}, {Denom: "other", Enabled: true}}, UseDefaultFor: []string{"abc"}})
	}
	for i, change := range []func(*slashing.Params){
		func(p *slashing.Params) { p.SignedBlocksWindow = 0 }, func(p *slashing.Params) { p.MinSignedPerWindow = dec("1.1") }, func(p *slashing.Params) { p.MinSignedPerWindow = dec("-0.1") },
		func(p *slashing.Params) { p.DowntimeJailDuration = 0 }, func(p *slashing.Params) { p.SlashFractionDoubleSign = dec("1.1") }, func(p *slashing.Params) { p.SlashFractionDowntime = dec("-1") },
	} {
		p := slashing.DefaultParams()
		change(&p)
		add(fmt.Sprintf("invalid slashing settings %d", i), &slashing.MsgUpdateParams{Authority: gov, Params: p})
	}
	for i, change := range []func(*staking.Params){
		func(p *staking.Params) { p.UnbondingTime = 0 }, func(p *staking.Params) { p.MaxValidators = 0 }, func(p *staking.Params) { p.MaxEntries = 0 }, func(p *staking.Params) { p.BondDenom = "" },
		func(p *staking.Params) { p.BondDenom = "1" }, func(p *staking.Params) { p.MinCommissionRate = dec("1.1") }, func(p *staking.Params) { p.MinCommissionRate = dec("-1") }, func(p *staking.Params) { p.HistoricalEntries = 0 },
		func(p *staking.Params) { p.MinCommissionRate = dec("0.05") }, func(p *staking.Params) { p.MinCommissionRate = dec("0.2") },
	} {
		p := staking.DefaultParams()
		change(&p)
		add(fmt.Sprintf("changed staking settings %d", i), &staking.MsgUpdateParams{Authority: gov, Params: p})
	}
	for i, change := range []func(*distribution.Params){
		func(p *distribution.Params) { p.CommunityTax = dec("1.1") }, func(p *distribution.Params) { p.CommunityTax = dec("-1") }, func(p *distribution.Params) { p.WithdrawAddrEnabled = false },
		func(p *distribution.Params) { p.BaseProposerReward = dec("0.1") }, func(p *distribution.Params) { p.BonusProposerReward = dec("0.1") }, //nolint:staticcheck
	} {
		p := distribution.DefaultParams()
		change(&p)
		add(fmt.Sprintf("changed distribution settings %d", i), &distribution.MsgUpdateParams{Authority: gov, Params: p})
	}
	hour, day, negative := time.Hour, 24*time.Hour, -time.Hour
	for i, change := range []func(*govv1.Params){
		func(p *govv1.Params) { p.MinDeposit = nil }, func(p *govv1.Params) { p.ExpeditedMinDeposit = p.MinDeposit }, func(p *govv1.Params) { p.MaxDepositPeriod = nil },
		func(p *govv1.Params) { p.Quorum = "" }, func(p *govv1.Params) { p.Quorum = "1.1" }, func(p *govv1.Params) { p.Quorum = "-1" },
		func(p *govv1.Params) { p.Threshold = "0" }, func(p *govv1.Params) { p.Threshold = "1.1" }, func(p *govv1.Params) { p.ExpeditedThreshold = "0.4" }, func(p *govv1.Params) { p.ExpeditedThreshold = p.Threshold },
		func(p *govv1.Params) { p.VetoThreshold = "0" }, func(p *govv1.Params) { p.VetoThreshold = "x" }, func(p *govv1.Params) { p.VotingPeriod = nil }, func(p *govv1.Params) { p.VotingPeriod = &hour }, func(p *govv1.Params) { p.VotingPeriod = &negative },
		func(p *govv1.Params) { p.VotingPeriod = &day }, func(p *govv1.Params) { p.ExpeditedVotingPeriod = &hour }, func(p *govv1.Params) { p.MinInitialDepositRatio = "1.1" }, func(p *govv1.Params) { p.MinInitialDepositRatio = "0.5" },
		func(p *govv1.Params) { p.ProposalCancelRatio = "2" }, func(p *govv1.Params) { p.ProposalCancelDest = "x" }, func(p *govv1.Params) { p.ProposalCancelDest = other }, func(p *govv1.Params) { p.MinDepositRatio = "2" },
		func(p *govv1.Params) { p.MinDepositRatio = "" }, func(p *govv1.Params) {
			p.BurnVoteQuorum = true
			p.BurnVoteVeto = false
			p.BurnProposalDepositPrevote = true
		},
	} {
		p := govv1.DefaultParams()
		change(&p)
		add(fmt.Sprintf("changed gov settings %d", i), &govv1.MsgUpdateParams{Authority: gov, Params: p})
	}
	for i, plan := range []upgrade.Plan{{}, {Name: "x"}, {Name: "x", Height: -1}, {Name: "x", Height: 99}, {Name: "x", Height: 100}, {Name: "x", Height: 101}, {Name: "x", Height: 101, Time: now}, {Name: strings.Repeat("x", 141), Height: 101}} { //nolint:staticcheck
		add(fmt.Sprintf("upgrade plan %d", i), &upgrade.MsgSoftwareUpgrade{Authority: gov, Plan: plan})
	}
	for i, m := range []bank.MsgSetSendEnabled{
		{}, {SendEnabled: []*bank.SendEnabled{{Denom: "stake"}, {Denom: "stake", Enabled: true}}}, {SendEnabled: []*bank.SendEnabled{{Denom: "1"}}}, {UseDefaultFor: []string{"1"}}, {UseDefaultFor: []string{"stake", "stake"}},
		{SendEnabled: []*bank.SendEnabled{{Denom: "stake"}}, UseDefaultFor: []string{"stake"}},
	} {
		m.Authority = gov
		add(fmt.Sprintf("send enabled %d", i), &m)
	}
	for _, v := range []string{second, sdk.ValAddress(user).String(), "x", ""} {
		for name, coins := range map[string]sdk.Coins{"some": stake(77), "two": sdk.NewCoins(coin("stake", 7), coin("other", 9)), "none": nil, "too much": stake(2000000000), "invalid": {{Denom: "stake", Amount: n(-4)}}} {
			add("reward "+name+" to "+v, &distribution.MsgDepositValidatorRewardsPool{Depositor: plain.String(), ValidatorAddress: v, Amount: coins})
		}
	}
	add("reward from nobody", &distribution.MsgDepositValidatorRewardsPool{Depositor: "x", ValidatorAddress: second, Amount: stake(7)})
	equivocation := func(change func(*evidence.Equivocation)) *evidence.MsgSubmitEvidence {
		e := &evidence.Equivocation{Height: 5, Time: now, Power: 5, ConsensusAddress: sdk.ConsAddress(key("validator").Address()).String()}
		change(e)
		msg, err := evidence.NewMsgSubmitEvidence(user, e)
		require.NoError(t, err)
		return msg
	}
	type E = evidence.Equivocation
	add("evidence", equivocation(func(*E) {}))
	add("evidence: no time", equivocation(func(e *E) { e.Time = time.Unix(0, 0) }))
	add("evidence: no height", equivocation(func(e *E) { e.Height = 0 }))
	add("evidence: no power", equivocation(func(e *E) { e.Power = 0 }))
	add("evidence: no address", equivocation(func(e *E) { e.ConsensusAddress = "" }))
	add("evidence: none", &evidence.MsgSubmitEvidence{Submitter: user.String()})
	add("evidence: no submitter", &evidence.MsgSubmitEvidence{Submitter: "x"})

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
	state := kvs(nil, base)
	out.WriteString("{")
	lines("state", len(state), func(i int) any { return state[i] })
	out.WriteString(",")
	lines("cases", len(cases), func(i int) any { return cases[i] })
	out.WriteString("}\n")
	require.NoError(t, os.WriteFile(os.Getenv("OUT"), out.Bytes(), 0o644))
}
