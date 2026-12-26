// Writes contract_creation.json, which src/wasm/manage.rs reads: which labels
// Gaia accepts for a contract, and what becomes of an account that is already at
// its address. In a checkout of Gaia v29.2.1, put this file, recorder_test.go,
// limits_test.go and client_code_test.go into a directory of their own below
// app/ and run
//
//	OUT=<path of contract_creation.json> go test -run ContractCreation ./app/<directory>/
package clientcode

import (
	"fmt"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"

	wasmkeeper "github.com/CosmWasm/wasmd/x/wasm/keeper"
	wasm "github.com/CosmWasm/wasmd/x/wasm/types"

	"cosmossdk.io/math"

	"github.com/cosmos/cosmos-sdk/crypto/keys/secp256k1"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	vesting "github.com/cosmos/cosmos-sdk/x/auth/vesting/types"
)

func TestContractCreation(t *testing.T) {
	recorded = append(recorded, "wasm")
	app, start := setup(t)
	user := authtypes.NewModuleAddress("user")
	r := newRecorder(t, app, start)
	nothing := func(sdk.Context) {}
	code := Contract{response: `{"ok":{"messages":[],"attributes":[],"events":[],"data":null}}`}.code()
	r.after("store", &wasm.MsgStoreCode{Sender: user.String(), WASMByteCode: code}, nothing)

	salt := []byte("salt")
	create := func(name, label string, funds sdk.Coins, change func(sdk.Context)) {
		r.after(name, &wasm.MsgInstantiateContract2{Sender: user.String(), CodeID: 1, Label: label, Msg: []byte("{}"), Funds: funds, Salt: salt}, change)
	}

	// Labels, each for the messages that have one
	r.after("contract", &wasm.MsgInstantiateContract{Sender: user.String(), Admin: user.String(), CodeID: 1, Label: "a", Msg: []byte("{}")}, nothing)
	contract := ""
	app.WasmKeeper.IterateContractInfo(r.ctx, func(address sdk.AccAddress, _ wasm.ContractInfo) bool {
		contract = address.String()
		return false
	})
	labels := []string{"", " ", "a ", " a", "a b", "a\tb", "a\x7fb", "a\x00", strings.Repeat("a", 128), strings.Repeat("a", 129), strings.Repeat("é", 64), strings.Repeat("é", 65), "\xff", "a\xc3", "a\xed\xa0\x80b"}
	for _, c := range []rune{
		0x80, 0x85, 0xa0, 0xa1, 0xad, 0xe9, 0x300, 0x378, 0x600, 0x1680, 0x180e, 0x2003, 0x200b, 0x200d, 0x2014, 0x2028, 0x202e, 0x202f, 0x2060, 0x20ac, 0x3000, 0x4e2d,
		0xe000, 0xfe0f, 0xfeff, 0xfffd, 0xffff, 0x1f600, 0x1f680, 0x1fae8, 0x10ffff, 0xe0001,
		// Of later versions of Unicode
		0x1c89, 0x2427, 0x2ffc, 0x31e4, 0xa7cb, 0xa7da, 0x105c0, 0x10d40, 0x11380, 0x16d40, 0x1ccd6, 0x1cc00, 0x1fae9, 0x1fac6, 0x2ebf0, 0x323b0,
	} {
		labels = append(labels, string(c), "a"+string(c)+"b", "a"+string(c))
	}
	for i, label := range labels {
		salt = []byte(fmt.Sprint(i))
		create(fmt.Sprintf("create %q", label), label, nil, nothing)
		r.after(fmt.Sprintf("rename %q", label), &wasm.MsgUpdateContractLabel{Sender: user.String(), Contract: contract, NewLabel: label}, nothing)
	}

	// Accounts at the address of the next contract
	coins := func(atoms, others int64) sdk.Coins {
		return sdk.NewCoins(sdk.NewInt64Coin("stake", atoms), sdk.NewInt64Coin("other", others))
	}
	n := 0
	at := func(name string, held, funds sdk.Coins, account func(*authtypes.BaseAccount) sdk.AccountI) {
		n++
		salt = []byte(fmt.Sprintf("account %d", n))
		address := wasmkeeper.BuildContractAddressPredictable(checksumOf(code), user, salt, []byte{})
		create(fmt.Sprintf("%s with %s, sent %s", name, held, funds), "a", funds, func(ctx sdk.Context) {
			require.NoError(t, app.BankKeeper.MintCoins(ctx, "mint", held.Add(funds...)))
			require.NoError(t, app.BankKeeper.SendCoinsFromModuleToAccount(ctx, "mint", user, funds))
			require.NoError(t, app.BankKeeper.SendCoinsFromModuleToAccount(ctx, "mint", address, held))
			base := app.AccountKeeper.GetAccount(ctx, address)
			if base == nil {
				base = app.AccountKeeper.NewAccountWithAddress(ctx, address)
			}
			if it := account(base.(*authtypes.BaseAccount)); it != nil {
				app.AccountKeeper.SetAccount(ctx, it)
			}
		})
	}
	now := start.BlockTime().Unix()
	must := func(account sdk.AccountI, err error) sdk.AccountI {
		require.NoError(t, err)
		return account
	}
	type Base = *authtypes.BaseAccount
	kinds := map[string]func(Base, sdk.Coins) sdk.AccountI{
		"delayed": func(b Base, c sdk.Coins) sdk.AccountI { return must(vesting.NewDelayedVestingAccount(b, c, now+100)) },
		"delayed until before": func(b Base, c sdk.Coins) sdk.AccountI {
			return must(vesting.NewDelayedVestingAccount(b, c, now-100))
		},
		"continuous": func(b Base, c sdk.Coins) sdk.AccountI {
			return must(vesting.NewContinuousVestingAccount(b, c, now-100, now+100))
		},
		"periodic": func(b Base, c sdk.Coins) sdk.AccountI {
			return must(vesting.NewPeriodicVestingAccount(b, c, now-100, vesting.Periods{{Length: 200, Amount: c}}))
		},
		"locked": func(b Base, c sdk.Coins) sdk.AccountI { return must(vesting.NewPermanentLockedAccount(b, c)) },
	}
	for _, name := range []string{"delayed", "delayed until before", "continuous", "periodic", "locked"} {
		for _, original := range []sdk.Coins{coins(5, 0), coins(0, 5), coins(5, 7)} {
			for _, held := range []sdk.Coins{{}, coins(5, 0), coins(3, 0), coins(9, 9), coins(0, 9), coins(5, 7)} {
				for _, funds := range []sdk.Coins{nil, coins(2, 0)} {
					at(fmt.Sprintf("%s %s", name, original), held, funds, func(b Base) sdk.AccountI { return kinds[name](b, original) })
				}
			}
		}
	}
	key := secp256k1.GenPrivKeyFromSecret([]byte("key")).PubKey()
	for _, held := range []sdk.Coins{{}, coins(9, 0)} {
		at("base", held, nil, func(b Base) sdk.AccountI { return b })
		at("no account", held, coins(1, 1), func(b Base) sdk.AccountI { return nil })
		at("used", held, nil, func(b Base) sdk.AccountI { b.Sequence = 1; return b })
		at("with key", held, nil, func(b Base) sdk.AccountI { require.NoError(t, b.SetPubKey(key)); return b })
		at("module", held, nil, func(b Base) sdk.AccountI { return authtypes.NewModuleAccount(b, "some", "burner") })
		at("used delayed", held, nil, func(b Base) sdk.AccountI { b.Sequence = 1; return kinds["delayed"](b, coins(5, 0)) })
		at("delayed with key", held, nil, func(b Base) sdk.AccountI {
			account := kinds["delayed"](b, coins(5, 0))
			require.NoError(t, account.SetPubKey(key))
			return account
		})
		at("delayed that delegated", held, nil, func(b Base) sdk.AccountI {
			account := kinds["delayed"](b, coins(5, 0)).(*vesting.DelayedVestingAccount)
			account.DelegatedVesting, account.DelegatedFree = coins(3, 0), coins(1, 0)
			return account
		})
	}
	huge := sdk.NewCoins(sdk.NewCoin("stake", math.NewIntWithDecimal(1, 30)))
	at("huge", coins(5, 0), nil, func(b Base) sdk.AccountI { return kinds["delayed"](b, huge) })
	r.save()
}
