// Writes simulations.json, which src/go_cases.rs reads: what Gaia tells wallets
// that transactions would do. In a checkout of Gaia v29.2.1, put this file,
// signed_test.go, limits_test.go, recorder_test.go and client_code_test.go into
// a directory of their own below app/ and run
//
//	OUT=<path of simulations.json> go test -run Simulations ./app/<directory>/
package clientcode

import (
	"fmt"
	"maps"
	"slices"
	"testing"

	"github.com/stretchr/testify/require"

	upgrade "cosmossdk.io/x/upgrade/types"

	wasm "github.com/CosmWasm/wasmd/x/wasm/types"
	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"

	sdk "github.com/cosmos/cosmos-sdk/types"
	"github.com/cosmos/cosmos-sdk/types/tx"
	bank "github.com/cosmos/cosmos-sdk/x/bank/types"
)

func TestSimulations(t *testing.T) {
	recorded = append(recorded, "wasm")
	r := newSignedRecorder(t, "Simulate")
	r.signed(40)
	r.estimated()
	r.save()
}

// estimated runs what wallets send before anyone signs, and more than a block
// can take.
func (r signedRecorder) estimated() {
	t, app := r.t, r.app
	send := func(from signer, amount string) sdk.Msg {
		return &bank.MsgSend{FromAddress: from.address().String(), ToAddress: r.dave.address().String(), Amount: coinsOf(t, amount)}
	}
	known := func(s signer) func(sdk.Context) {
		return func(ctx sdk.Context) {
			account := app.AccountKeeper.GetAccount(ctx, s.address())
			require.NoError(t, account.SetPubKey(s.public()))
			app.AccountKeeper.SetAccount(ctx, account)
		}
	}
	unsigned := func(s spec, signature ...byte) spec {
		s.signed = func(raw *tx.TxRaw) {
			for i := range raw.Signatures {
				raw.Signatures[i] = signature
			}
		}
		return s
	}
	limit := func(gas int64) func(sdk.Context) {
		return func(ctx sdk.Context) {
			params, err := app.ConsensusParamsKeeper.ParamsStore.Get(ctx)
			require.NoError(t, err)
			params.Block = &cmtproto.BlockParams{MaxBytes: params.Block.MaxBytes, MaxGas: gas}
			require.NoError(t, app.ConsensusParamsKeeper.ParamsStore.Set(ctx, params))
		}
	}
	for i, s := range []signer{r.alice, r.edwards, r.r1} {
		for _, fee := range []*tx.Fee{{}, {GasLimit: 1000}, {Amount: coinsOf(t, "5stake")}, {Amount: coinsOf(t, "5other")}, {Amount: coinsOf(t, "5other,5stake")}} {
			one := spec{fee: fee, signers: []signer{s}}
			one.body.Messages = pack(t, send(s, "5stake"))
			for _, noKey := range []bool{false, true} {
				one.signers[0].noKey = noKey
				what := fmt.Sprintf("estimate for %d, %s, %d gas, no key %t", i, fee.Amount, fee.GasLimit, noKey)
				r.once(what, unsigned(one), nil)
				r.once(what+", known key", unsigned(one), known(s))
				r.once(what+", a wrong signature", unsigned(one, 1, 2), known(s))
			}
		}
	}
	two := spec{fee: &tx.Fee{}, signers: []signer{r.alice, r.bob}}
	two.body.Messages = pack(t, send(r.alice, "5stake"), send(r.bob, "5stake"))
	r.once("estimate for two", unsigned(two), nil)
	plain := spec{fee: &tx.Fee{}, signers: []signer{r.alice}}
	plain.body.Messages = pack(t, send(r.alice, "5stake"), send(r.alice, "6stake"))
	r.once("no limit of blocks", unsigned(plain), limit(-1))
	for gas := int64(1000); gas < 160_000; gas += 4000 {
		r.once(fmt.Sprintf("blocks of %d gas", gas), unsigned(plain), limit(gas))
	}
	later := plain
	later.signers = []signer{r.alice}
	later.signers[0].sequence = 1
	r.once("a later sequence", unsigned(later), nil)
	// Nobody can sign for governance, but anybody can simulate it.
	authority := "cosmos10d07y265gmmuvt4z0w9aw880jnsr700j6zn9kn"
	govern := spec{fee: &tx.Fee{}, signers: []signer{r.alice}}
	govern.body.Messages = pack(t, &upgrade.MsgSoftwareUpgrade{Authority: authority, Plan: upgrade.Plan{Name: "next", Height: 1000}})
	r.once("a message of governance", unsigned(govern), nil)

	// Code is not kept, so that nothing can use it afterwards.
	from := r.alice.address().String()
	code := Contract{response: `{"ok":{"messages":[],"attributes":[],"events":[],"data":null}}`}.code()
	store := &wasm.MsgStoreCode{Sender: from, WASMByteCode: code}
	cases := map[string][]sdk.Msg{
		"":                       {},
		" twice":                 {store},
		" and instantiate it":    {&wasm.MsgInstantiateContract{Sender: from, CodeID: 1, Label: "a", Msg: []byte("{}")}},
		" and instantiate it 2":  {&wasm.MsgInstantiateContract2{Sender: from, CodeID: 1, Label: "a", Msg: []byte("{}"), Salt: []byte("a")}},
		" and instantiate other": {&wasm.MsgInstantiateContract{Sender: from, CodeID: 2, Label: "a", Msg: []byte("{}")}},
	}
	for _, name := range slices.Sorted(maps.Keys(cases)) {
		messages := cases[name]
		one := spec{fee: &tx.Fee{}, signers: []signer{r.alice}}
		one.body.Messages = pack(t, append([]sdk.Msg{store}, messages...)...)
		r.once("store code"+name, unsigned(one), nil)
	}
}
