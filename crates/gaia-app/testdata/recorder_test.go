// Runs messages in Gaia and writes down what they do. connections_test.go,
// moves_test.go, queries_test.go and contract_queries_test.go use it.
// With GAS_STEPS, it also tries less gas than a message takes.
package clientcode

import (
	"bytes"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"os"
	"sort"
	"strings"
	"testing"
	"time"

	"github.com/cosmos/gogoproto/proto"
	"github.com/stretchr/testify/require"

	"cosmossdk.io/core/header"
	errorsmod "cosmossdk.io/errors"
	storetypes "cosmossdk.io/store/types"

	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"

	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	sdk "github.com/cosmos/cosmos-sdk/types"

	gaia "github.com/cosmos/gaia/v29/app"
	"github.com/cosmos/gaia/v29/app/helpers"
)

const now = 1700000000

var recorded = append([]string{"icahost", "icacontroller", "ratelimit"}, stores...)

func checksumOf(code []byte) []byte {
	sum := sha256.Sum256(code)
	return sum[:]
}

type Recorder struct {
	t          *testing.T
	app        *gaia.GaiaApp
	start, ctx sdk.Context
	base       map[string][]byte
	cases      []Case
	// The gas that each message has, or zero for any amount
	limit uint64
}

func setup(t *testing.T) (*gaia.GaiaApp, sdk.Context) {
	app := helpers.Setup(t)
	start := app.BaseApp.NewUncachedContext(false, cmtproto.Header{Height: 100, Time: time.Unix(now, 0).UTC(), ChainID: "gaia-app", NextValidatorsHash: bytes.Repeat([]byte{7}, 32)})
	return app, start.WithHeaderInfo(header.Info{Height: 100, Time: start.BlockTime(), ChainID: "gaia-app"})
}

// newRecorder starts from what is stored now.
func newRecorder(t *testing.T, app *gaia.GaiaApp, start sdk.Context) *Recorder {
	r := &Recorder{t: t, app: app, start: start}
	r.base = r.dump(start)
	r.ctx, _ = start.CacheContext()
	return r
}

func (r *Recorder) dump(ctx sdk.Context) map[string][]byte {
	all := map[string][]byte{}
	for _, name := range recorded {
		it := ctx.KVStore(r.app.GetKey(name)).Iterator(nil, nil)
		for ; it.Valid(); it.Next() {
			all[name+"|"+string(it.Key())] = append([]byte{}, it.Value()...)
		}
		it.Close()
	}
	return all
}

func kvs(from, to map[string][]byte) []KV {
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

// after runs a message after a change. The state stays unless it is reset.
func (r *Recorder) after(name string, msg proto.Message, change func(sdk.Context)) {
	value, err := proto.Marshal(msg)
	require.NoError(r.t, err)
	r.bytes(name, "/"+proto.MessageName(msg), value, false, change)
}

// bytes is the same for a message with any encoding. If it is from a
// transaction, Go looks for who has to sign it first, which can change it.
func (r *Recorder) bytes(name, kind string, value []byte, isSigned bool, change func(sdk.Context)) {
	r.run(name, kind, value, change, func(ctx sdk.Context) (*sdk.Result, error) {
		var decoded sdk.Msg
		require.NoError(r.t, r.app.InterfaceRegistry().UnpackAny(&codectypes.Any{TypeUrl: kind, Value: value}, &decoded), name)
		if isSigned {
			_, _, err := r.app.AppCodec().GetMsgV1Signers(decoded)
			require.NoError(r.t, err, name)
		}
		return r.app.MsgServiceRouter().Handler(decoded)(ctx, decoded)
	})
}

// run is the same for anything that Gaia does.
func (r *Recorder) run(name, kind string, value []byte, change func(sdk.Context), handle func(sdk.Context) (*sdk.Result, error)) {
	previous := r.dump(r.ctx)
	change(r.ctx)
	before := r.dump(r.ctx)
	c := Case{Name: name, Type: kind, Value: value, Events: [][]any{}, Before: kvs(previous, before)}
	only := func(ctx sdk.Context) error {
		_, err := handle(ctx)
		return err
	}
	cached, write := r.ctx.CacheContext()
	meter := storetypes.NewInfiniteGasMeter()
	if c.Limit = r.limit; r.limit > 0 {
		meter = storetypes.NewGasMeter(r.limit)
	}
	cached = cached.WithGasMeter(meter).WithEventManager(sdk.NewEventManager())
	func() {
		defer func() {
			if caught := recover(); caught != nil {
				c.Error = []any{"undefined", 111222, fmt.Sprint(caught)}
				if r.limit > 0 {
					l := limited(r.ctx, r.limit, only)
					c.Error, c.Gas = l.Error, l.Gas
				}
			}
		}()
		res, err := handle(cached)
		c.Gas = meter.GasConsumed()
		if err != nil {
			space, code, _ := errorsmod.ABCIInfo(err, true)
			c.Error = []any{space, code, err.Error()}
			return
		}
		if strings.HasSuffix(kind, ".MsgModuleQuerySafe") {
			c.Data = res.MsgResponses[0].Value
		}
		for _, e := range res.Events {
			attributes := [][]string{}
			for _, a := range e.Attributes {
				attributes = append(attributes, []string{a.Key, a.Value})
			}
			c.Events = append(c.Events, []any{e.Type, attributes})
		}
		if r.limit == 0 {
			c.Limits = limits(r.ctx, c.Gas, only)
		}
		write()
	}()
	c.Changes = kvs(before, r.dump(r.ctx))
	r.cases = append(r.cases, c)
}

func (r *Recorder) reset() {
	r.cases[len(r.cases)-1].Reset = true
	r.ctx, _ = r.start.CacheContext()
}

// save writes the state at the start and the cases.
func (r *Recorder) save() {
	ok := map[string]int{}
	for _, c := range r.cases {
		if c.Error == nil {
			ok[c.Type]++
		}
	}
	fmt.Println(len(r.cases), "cases, that succeed:", ok)
	var out bytes.Buffer
	lines := func(name string, n int, line func(int) any) {
		fmt.Fprintf(&out, "%q:[", name)
		for i := 0; i < n; i++ {
			if i > 0 {
				out.WriteString(",")
			}
			out.WriteString("\n")
			bz, err := json.Marshal(line(i))
			require.NoError(r.t, err)
			out.Write(bz)
		}
		out.WriteString("\n]")
	}
	state := kvs(nil, r.base)
	out.WriteString("{")
	lines("state", len(state), func(i int) any { return state[i] })
	out.WriteString(",")
	lines("cases", len(r.cases), func(i int) any { return r.cases[i] })
	out.WriteString("}\n")
	require.NoError(r.t, os.WriteFile(os.Getenv("OUT"), out.Bytes(), 0o644))
}
