package clientcode

// Tries messages with less gas than they take. The other generators need this
// file next to them, with their package's name.

import (
	"fmt"
	"os"
	"strconv"

	errorsmod "cosmossdk.io/errors"
	storetypes "cosmossdk.io/store/types"

	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
)

// Limited is how a message fails with a limited amount of gas.
type Limited struct {
	Limit uint64 `json:"limit"`
	Error []any  `json:"error"`
	Gas   uint64 `json:"gas"`
}

// limits runs a message, which takes `gas`, with as many smaller amounts as
// GAS_STEPS says. It does not change the state.
func limits(ctx sdk.Context, gas uint64, handle func(sdk.Context) error) []Limited {
	steps, _ := strconv.ParseUint(os.Getenv("GAS_STEPS"), 10, 64)
	all := []Limited{}
	for i := range steps {
		if limit := gas * (2*i + 1) / (2 * steps); limit > 0 {
			all = append(all, limited(ctx, limit, handle))
		}
	}
	return all
}

// again decodes a message once more, as handlers can change theirs.
func again(registry codectypes.InterfaceRegistry, kind string, value []byte) (msg sdk.Msg) {
	if err := registry.UnpackAny(&codectypes.Any{TypeUrl: kind, Value: value}, &msg); err != nil {
		panic(err)
	}
	return msg
}

func limited(ctx sdk.Context, limit uint64, handle func(sdk.Context) error) (l Limited) {
	meter := storetypes.NewGasMeter(limit)
	l.Limit = limit
	cached, _ := ctx.CacheContext()
	defer func() {
		l.Gas = meter.GasConsumed()
		if caught := recover(); caught != nil {
			l.Error = []any{"undefined", 111222, fmt.Sprint(caught)}
			if out, ok := caught.(storetypes.ErrorOutOfGas); ok {
				l.Error = []any{"sdk", 11, out.Descriptor}
			}
		}
	}()
	if err := handle(cached.WithGasMeter(meter).WithEventManager(sdk.NewEventManager())); err != nil {
		space, code, _ := errorsmod.ABCIInfo(err, true)
		l.Error = []any{space, code, err.Error()}
	}
	return l
}
