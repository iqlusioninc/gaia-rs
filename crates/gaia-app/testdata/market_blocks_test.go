// Writes market_blocks.json, which src/feemarket.rs reads: how Gaia updates the
// fee market at the end of blocks. In a checkout of Gaia v29.2.1, put this file,
// recorder_test.go and what that needs into a directory of their own below app/
// and run
//
//	OUT=<path of market_blocks.json> go test -run MarketBlocks ./app/<directory>/
//
// CASES is the number of random settings, and SEED makes others.
package clientcode

import (
	"fmt"
	"math/rand"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"

	"cosmossdk.io/math"

	sdk "github.com/cosmos/cosmos-sdk/types"

	feemarket "github.com/skip-mev/feemarket/x/feemarket/types"
)

func TestMarketBlocks(t *testing.T) {
	recorded = []string{"feemarket"}
	app, start := setup(t)
	r := newRecorder(t, app, start)
	rng := rand.New(rand.NewSource(int64(number("SEED", 1))))
	one := func(all ...string) math.LegacyDec {
		return math.LegacyMustNewDecFromStr(all[rng.Intn(len(all))])
	}
	least, huge := "0.000000000000000001", "1"+strings.Repeat("0", 57)
	// Mostly usual numbers, or the calculations always fail.
	odd := func(usual ...string) math.LegacyDec {
		if rng.Intn(12) == 0 {
			return one("0", "-1", "1", least, "-"+least, huge, "-"+huge)
		}
		return one(usual...)
	}
	amount := func(most uint64) uint64 {
		switch rng.Intn(12) {
		case 0:
			return 1<<64 - 1
		case 1:
			return rng.Uint64()
		case 2, 3, 4:
			return 0
		case 5, 6:
			return most
		case 7:
			return most / 2
		}
		if most == 0 {
			return 0
		}
		return rng.Uint64() % most
	}
	for i := range number("CASES", 600) {
		most := []uint64{0, 1, 2, 3, 100, 30000000, 30000000, 30000001, 75000000, 1<<64 - 1}[rng.Intn(10)]
		params := feemarket.NewParams(0, odd("0", "0.025", "0.1"), odd("0.95", "0.5", "1"), odd("0.25", "0", "0.5"), odd("0", "0.000000000000001", "0.5"), most,
			odd("0.005", "0", "1"), odd("0.01", "0.125"), odd("0.125", "0.5"), "stake", rng.Intn(20) > 0)
		window := make([]uint64, []int{0, 1, 1, 2, 3, 8, 8, 100}[rng.Intn(8)])
		for i := range window {
			window[i] = amount(most)
		}
		state := feemarket.State{Window: window, BaseGasPrice: odd("0.005", "0.0123456789", "1", "7.5"), LearningRate: odd("0.01", "0.125", "0.3")}
		if len(window) > 0 {
			state.Index = uint64(rng.Intn(len(window)))
		}
		if rng.Intn(12) == 0 {
			state.Index = []uint64{uint64(len(window)), 7, 1<<64 - 1}[rng.Intn(3)]
		}
		r.run(fmt.Sprintf("%d: %v of %d", i, state, most), "FeeMarket", []byte{}, func(ctx sdk.Context) {
			require.NoError(t, app.FeeMarketKeeper.SetParams(ctx, params))
			require.NoError(t, app.FeeMarketKeeper.SetState(ctx, state))
		}, func(ctx sdk.Context) (*sdk.Result, error) {
			err := app.FeeMarketKeeper.EndBlock(ctx)
			return &sdk.Result{Events: ctx.EventManager().ABCIEvents()}, err
		})
		r.reset()
	}
	r.save()
}
