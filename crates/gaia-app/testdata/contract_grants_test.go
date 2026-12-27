// Writes contract_grants.json, which src/wasm/authz.rs reads: what Gaia does with
// grants for storing contracts' code, and with MsgExec that has messages of
// contracts among others. In a checkout of Gaia v29.2.1, put this file, limits_test.go,
// recorder_test.go, client_code_test.go and contract_queries_test.go into a
// directory of their own below app/ and run
//
//	OUT=<path of contract_grants.json> go test -run Grants ./app/<directory>/
package clientcode

import (
	"bytes"
	"compress/gzip"
	"fmt"
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/require"

	wasm "github.com/CosmWasm/wasmd/x/wasm/types"

	"cosmossdk.io/math"

	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	"github.com/cosmos/cosmos-sdk/x/authz"
	bank "github.com/cosmos/cosmos-sdk/x/bank/types"
	govv1 "github.com/cosmos/cosmos-sdk/x/gov/types/v1"
	staking "github.com/cosmos/cosmos-sdk/x/staking/types"
)

func TestGrants(t *testing.T) {
	recorded = append(recorded, "wasm")
	app, start := setup(t)
	module := func(name string) sdk.AccAddress { return authtypes.NewModuleAddress(name) }
	user, bot, other := module("user"), module("bot"), module("other")
	coin := func(amount int64) sdk.Coins { return sdk.NewCoins(sdk.NewInt64Coin("stake", amount)) }
	for _, address := range []sdk.AccAddress{user, bot} {
		require.NoError(t, app.BankKeeper.MintCoins(start, "mint", coin(1000000)))
		require.NoError(t, app.BankKeeper.SendCoinsFromModuleToAccount(start, "mint", address, coin(1000000)))
	}
	validators, err := app.StakingKeeper.GetAllValidators(start)
	require.NoError(t, err)
	validator := validators[0].OperatorAddress

	r := newRecorder(t, app, start)
	nothing := func(sdk.Context) {}
	add := func(name string, msg sdk.Msg) { r.after(name, msg, nothing) }
	const fine = `{"ok":{"messages":[],"attributes":[{"key":"a","value":"b"}],"events":[],"data":"AQ=="}}`
	first, second := asker("execute"), Contract{response: fine}.code()
	add("store", &wasm.MsgStoreCode{Sender: user.String(), WASMByteCode: first})
	add("instantiate", &wasm.MsgInstantiateContract{Sender: user.String(), Admin: user.String(), CodeID: 1, Label: "a", Msg: []byte("{}")})
	var contract string
	app.WasmKeeper.IterateContractInfo(r.ctx, func(address sdk.AccAddress, _ wasm.ContractInfo) bool {
		contract = address.String()
		return false
	})

	exec := func(name string, by sdk.AccAddress, msgs ...sdk.Msg) {
		msg := authz.NewMsgExec(by, msgs)
		add("exec: "+name, &msg)
	}
	grant := func(name string, authorization authz.Authorization) {
		until := r.ctx.BlockTime().Add(time.Hour)
		msg, err := authz.NewMsgGrant(user, bot, authorization, &until)
		require.NoError(t, err)
		add("grant: "+name, msg)
	}
	call := func(from sdk.AccAddress, funds int64) sdk.Msg {
		return &wasm.MsgExecuteContract{Sender: from.String(), Contract: contract, Msg: []byte(`{"bank":{"supply":{"denom":"stake"}}}`), Funds: coin(funds)}
	}
	send := func(from sdk.AccAddress, amount int64) sdk.Msg { return bank.NewMsgSend(from, other, coin(amount)) }
	delegate := func(from sdk.AccAddress, amount int64) sdk.Msg {
		return staking.NewMsgDelegate(from.String(), validator, sdk.NewInt64Coin("stake", amount))
	}
	vote := govv1.NewMsgVote(user, 9, govv1.OptionYes, "")

	// Messages of contracts among others
	exec("own", bot, send(bot, 1), call(bot, 2), delegate(bot, 3))
	exec("not granted", bot, send(bot, 1), call(user, 2))
	exec("not granted first", bot, send(user, 1), call(bot, 2))
	grant("send", bank.NewSendAuthorization(coin(100), nil))
	exec("send granted only", bot, send(user, 1), call(user, 2))
	grant("call", wasm.NewContractExecutionAuthorization(wasm.ContractGrant{Contract: contract, Limit: must(codectypes.NewAnyWithValue(wasm.NewMaxFundsLimit(coin(50)...))), Filter: must(codectypes.NewAnyWithValue(wasm.NewAllowAllMessagesFilter()))}))
	limit := math.NewInt(500)
	allowed, err := staking.NewStakeAuthorization([]sdk.ValAddress{mustAddress(validator)}, nil, staking.AuthorizationType_AUTHORIZATION_TYPE_DELEGATE, &sdk.Coin{Denom: "stake", Amount: limit})
	require.NoError(t, err)
	grant("delegate", allowed)
	exec("all granted", bot, call(user, 5), delegate(user, 6), send(user, 7))
	exec("in another order", bot, send(user, 7), delegate(user, 6), call(user, 5), send(bot, 1), call(bot, 1))
	exec("too much", bot, delegate(user, 6), call(user, 41))
	exec("all of it", bot, delegate(user, 480), call(user, 40), send(user, 86))
	exec("after that", bot, delegate(user, 1), call(user, 1))
	exec("an invalid message", bot, call(bot, 1), send(bot, 0))
	exec("an invalid call", bot, send(bot, 1), &wasm.MsgExecuteContract{Sender: bot.String(), Contract: "x", Msg: []byte("{}")})
	exec("a call that is no JSON", bot, send(bot, 1), &wasm.MsgExecuteContract{Sender: bot.String(), Contract: contract, Msg: []byte("{")})
	exec("a vote", user, call(user, 1), vote)
	exec("too poor", bot, call(bot, 1), send(bot, 100000000))
	inner := authz.NewMsgExec(bot, []sdk.Msg{send(bot, 1), call(bot, 1)})
	exec("nested", bot, call(bot, 1), &inner, send(bot, 2))
	add("exec: by nobody", &authz.MsgExec{Msgs: inner.Msgs})
	add("exec: by a wrong address", &authz.MsgExec{Grantee: "cosmos1", Msgs: inner.Msgs})

	// Storing code
	access := func(kind wasm.AccessType, addresses ...string) *wasm.AccessConfig {
		return &wasm.AccessConfig{Permission: kind, Addresses: addresses}
	}
	hash := func(code []byte) []byte { return checksumOf(code) }
	code := func(hash []byte, access *wasm.AccessConfig) wasm.CodeGrant {
		return wasm.CodeGrant{CodeHash: hash, InstantiatePermission: access}
	}
	everybody, nobody := wasm.AccessTypeEverybody, wasm.AccessTypeNobody
	some := wasm.AccessTypeAnyOfAddresses
	folded := func(changes func(int, byte) byte) []byte {
		out := bytes.Clone(hash(second))
		for i, b := range out {
			out[i] = changes(i, b)
		}
		return out
	}
	zipped := bytes.Buffer{}
	w := gzip.NewWriter(&zipped)
	_, err = w.Write(second)
	require.NoError(t, err)
	require.NoError(t, w.Close())
	stores := map[string]*wasm.MsgStoreCode{}
	names := []string{}
	for name, access := range map[string]*wasm.AccessConfig{"": nil, " for everybody": access(everybody), " for nobody": access(nobody), " for the bot": access(some, bot.String()), " for both": access(some, bot.String(), user.String()), " for another": access(some, other.String())} {
		stores["the code"+name] = &wasm.MsgStoreCode{Sender: user.String(), WASMByteCode: second, InstantiatePermission: access}
	}
	for name, code := range map[string][]byte{"other code": first, "zipped": zipped.Bytes(), "short": []byte("\x00as"), "no code": []byte("what is this"), "broken": []byte("\x00asm1234"), "zipped badly": zipped.Bytes()[:20]} {
		stores[name] = &wasm.MsgStoreCode{Sender: user.String(), WASMByteCode: code}
	}
	for _, name := range []string{"the code", "the code for everybody", "the code for nobody", "the code for the bot", "the code for both", "the code for another", "other code", "zipped", "short", "no code", "broken", "zipped badly"} {
		names = append(names, name)
	}
	invalid := func(b byte) byte {
		if b >= 0x80 {
			return 0xff
		}
		return b
	}
	for _, g := range []struct {
		name   string
		grants []wasm.CodeGrant
		tries  bool
	}{
		{"nothing", nil, false},
		{"no hash", []wasm.CodeGrant{code(nil, nil)}, false},
		{"any code", []wasm.CodeGrant{code([]byte("*"), nil)}, true},
		{"any code for nobody", []wasm.CodeGrant{code([]byte("*"), access(nobody))}, true},
		{"any code twice", []wasm.CodeGrant{code([]byte("*"), nil), code([]byte("*"), nil)}, false},
		{"any and another", []wasm.CodeGrant{code([]byte("a"), nil), code([]byte("*"), nil)}, false},
		{"the code", []wasm.CodeGrant{code(hash(second), nil)}, true},
		{"the code for everybody", []wasm.CodeGrant{code(hash(second), access(everybody))}, true},
		{"the code for the bot", []wasm.CodeGrant{code(hash(second), access(some, bot.String()))}, true},
		{"two codes", []wasm.CodeGrant{code(hash(first), access(everybody)), code(hash(second), nil)}, true},
		{"the same twice", []wasm.CodeGrant{code(hash(second), nil), code(hash(second), access(nobody))}, false},
		{"the same but for invalid bytes", []wasm.CodeGrant{code(hash(second), nil), code(folded(func(_ int, b byte) byte { return invalid(b) }), nil)}, false},
		{"similar", []wasm.CodeGrant{code(folded(func(_ int, b byte) byte { return invalid(b) }), nil)}, true},
		{"in other cases", []wasm.CodeGrant{code(folded(func(_ int, b byte) byte { return bytes.ToUpper([]byte{b})[0] }), nil)}, true},
		{"in capitals and not", []wasm.CodeGrant{code([]byte("ABÉİK"), nil), code([]byte("abéik"), nil)}, false},
		{"other invalid bytes", []wasm.CodeGrant{code([]byte("a\xff"), nil), code([]byte("a\xfe"), nil)}, false},
		{"an odd access", []wasm.CodeGrant{code([]byte("a"), access(9))}, false},
		{"no access", []wasm.CodeGrant{code([]byte("a"), access(0))}, false},
		{"access of none", []wasm.CodeGrant{code([]byte("a"), access(some))}, false},
		{"access of a wrong address", []wasm.CodeGrant{code([]byte("a"), nil), code([]byte("b"), access(some, "x"))}, false},
	} {
		grant(g.name, &wasm.StoreCodeAuthorization{Grants: g.grants})
		if g.tries {
			for _, name := range names {
				exec(fmt.Sprintf("store %s with %s", name, g.name), bot, stores[name])
			}
		}
	}
	exec("store among others", bot, send(bot, 1), stores["the code"], call(bot, 1))

	// Which messages a filter by keys allows
	add("store another", &wasm.MsgStoreCode{Sender: user.String(), WASMByteCode: second})
	var id uint64
	app.WasmKeeper.IterateCodeInfos(r.ctx, func(last uint64, _ wasm.CodeInfo) bool {
		id = max(id, last)
		return false
	})
	add("instantiate another", &wasm.MsgInstantiateContract{Sender: user.String(), CodeID: id, Label: "b", Msg: []byte("{}")})
	app.WasmKeeper.IterateContractInfo(r.ctx, func(address sdk.AccAddress, info wasm.ContractInfo) bool {
		if info.CodeID == id {
			contract = address.String()
		}
		return false
	})
	filter := must(codectypes.NewAnyWithValue(wasm.NewAcceptedMessageKeysFilter("run", "é", "a\ufffd")))
	grant("two keys", wasm.NewContractExecutionAuthorization(wasm.ContractGrant{Contract: contract, Limit: must(codectypes.NewAnyWithValue(wasm.NewMaxCallsLimit(1000))), Filter: filter}))
	deep := func(n int) string {
		return `{"run":` + strings.Repeat("[", n) + strings.Repeat("]", n) + "}"
	}
	for i, text := range []string{
		`{"run":{}}`, ` { "run" : null } `, `{"\u0072un":1}`, `{"é":1}`, `{"\u00e9":1}`, `{"stop":1}`, `{"Run":1}`, `{"run":1,"stop":1}`, `{"run":1,"run":2}`,
		`{}`, `[]`, `["run"]`, `"run"`, `null`, `1`, `true`, `{"run":}`, `{"run":1}x`,
		`{"run":1e308}`, `{"run":1e309}`, `{"run":-1e309}`, `{"run":1e-999}`, `{"run":[{"a":1e999}]}`, `{"run":1.7976931348623157e308}`, `{"run":1.7976931348623159e308}`, `{"run":` + strings.Repeat("9", 400) + `}`,
		`{"run":0e999999999999}`, `{"run":-0}`, `{"run":01}`, `{"run":123456789012345678901234567890}`, `{"stop":1e999}`, `1e999`,
		`{"run":"\ud800"}`, `{"a\ud800":1}`, `{"run":"\ud83d\ude00"}`, "{\"run\":\"\xff\"}", "{\"a\xff\":1}", "{\"a\ufffd\":1}",
		deep(100), deep(130), deep(600), deep(9998), deep(9999), deep(10000),
	} {
		exec(fmt.Sprintf("key %d: %.40s", i, text), bot, &wasm.MsgExecuteContract{Sender: user.String(), Contract: contract, Msg: []byte(text)})
	}
	r.save()
}

func must[T any](value T, err error) T {
	if err != nil {
		panic(err)
	}
	return value
}

func mustAddress(text string) sdk.ValAddress { return must(sdk.ValAddressFromBech32(text)) }
