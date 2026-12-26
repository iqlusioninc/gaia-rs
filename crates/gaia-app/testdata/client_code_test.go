// Writes client_code.json, which src/wasm/light_client/code.rs reads: what Gaia
// does with messages about the code of light clients. In a checkout of Gaia
// v29.2.1, put this file into a directory of its own below app/ and run
//
//	OUT=<path of client_code.json> go test ./app/<directory>/
package clientcode

import (
	"bytes"
	"compress/gzip"
	"crypto/sha256"
	"encoding/binary"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/require"

	"cosmossdk.io/core/header"
	errorsmod "cosmossdk.io/errors"
	storetypes "cosmossdk.io/store/types"

	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"
	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	"github.com/cosmos/gogoproto/proto"
	ibcwasm "github.com/cosmos/ibc-go/modules/light-clients/08-wasm/v10/types"
	clientv1 "github.com/cosmos/ibc-go/v10/modules/core/02-client/types"
	commitment "github.com/cosmos/ibc-go/v10/modules/core/23-commitment/types"
	solomachine "github.com/cosmos/ibc-go/v10/modules/light-clients/06-solomachine"
	tm "github.com/cosmos/ibc-go/v10/modules/light-clients/07-tendermint"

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
}

var stores = []string{"acc", "bank", "distribution", "staking", "slashing", "ibc", "transfer", "tokenfactory", "liquid", "authz", "feegrant", "gov", "mint", "upgrade", "feemarket", "08-wasm"}

// Contract is a small contract in WebAssembly. All its entry points return the
// response, and "migrate" may write to its store first.
type Contract struct {
	response   string
	key        string
	value      []byte
	deletes    bool
	crashes    bool
	migrate    string // Another name for the entry point
	parameters int    // of the entry point, instead of two
	extra      []byte // Sections at the end
}

func leb(n int) (out []byte) {
	for {
		b := byte(n & 0x7f)
		n >>= 7
		if n == 0 {
			return append(out, b)
		}
		out = append(out, b|0x80)
	}
}

// i32 is the instruction for a constant.
func i32(n int) []byte {
	out := []byte{0x41}
	for {
		b := byte(n & 0x7f)
		n >>= 7
		if n == 0 && b&0x40 == 0 {
			return append(out, b)
		}
		out = append(out, b|0x80)
	}
}

func join(parts ...[]byte) []byte { return bytes.Join(parts, nil) }

func sized(b []byte) []byte { return append(leb(len(b)), b...) }

func vector(items ...[]byte) []byte { return append(leb(len(items)), join(items...)...) }

func section(id byte, items ...[]byte) []byte { return append([]byte{id}, sized(vector(items...))...) }

func (c Contract) code() []byte {
	const i = 0x7f
	kind := func(parameters int, results int) []byte {
		return join([]byte{0x60}, sized(bytes.Repeat([]byte{i}, parameters)), sized(bytes.Repeat([]byte{i}, results)))
	}
	types := [][]byte{kind(0, 0), kind(1, 0), kind(1, 1), kind(2, 1), kind(3, 1), kind(2, 0)}
	host := func(name string, kind byte) []byte {
		return join(sized([]byte("env")), sized([]byte(name)), []byte{0, kind})
	}
	body := func(code ...[]byte) []byte { return sized(join([]byte{0}, join(code...), []byte{0x0b})) }
	const response, key, value = 16, 32, 48
	migrate := []byte{}
	if c.crashes {
		migrate = []byte{0}
	} else if c.deletes {
		migrate = join(i32(key), []byte{0x10, 1})
	} else if c.key != "" {
		migrate = join(i32(key), i32(value), []byte{0x10, 0})
	}
	// Returns the global and adds the size and 12 to it, after it has written
	// the region there.
	allocate := sized(join([]byte{1, 1, i, 0x23, 0, 0x21, 1},
		[]byte{0x20, 1, 0x20, 1}, i32(12), []byte{0x6a, 0x36, 2, 0},
		[]byte{0x20, 1, 0x20, 0, 0x36, 2, 4},
		[]byte{0x20, 1, 0x20, 0, 0x6a}, i32(12), []byte{0x6a, 0x24, 0},
		[]byte{0x20, 1, 0x0b}))
	parameters := byte(3)
	if c.parameters == 3 {
		parameters = 4
	}
	name := "migrate"
	if c.migrate != "" {
		name = c.migrate
	}
	export := func(name string, function byte) []byte { return append(sized([]byte(name)), 0, function) }
	at := 1024
	data := [][]byte{}
	for _, part := range []struct {
		region int
		bytes  []byte
	}{{response, []byte(c.response)}, {key, []byte(c.key)}, {value, c.value}} {
		region := []byte{}
		for _, n := range []int{at, len(part.bytes), len(part.bytes)} {
			region = binary.LittleEndian.AppendUint32(region, uint32(n))
		}
		for offset, b := range map[int][]byte{part.region: region, at: part.bytes} {
			data = append(data, join([]byte{0}, i32(offset), []byte{0x0b}, sized(b)))
		}
		at += len(part.bytes)
	}
	sort.Slice(data, func(i, j int) bool { return bytes.Compare(data[i], data[j]) < 0 })
	return join([]byte("\x00asm\x01\x00\x00\x00"),
		section(1, types...),
		section(2, host("db_write", 5), host("db_remove", 1)),
		section(3, []byte{0}, []byte{1}, []byte{2}, []byte{4}, []byte{parameters}, []byte{3}, []byte{3}),
		section(5, []byte{0, 2}),
		section(6, join([]byte{i, 1}, i32(65536), []byte{0x0b})),
		section(7, append(sized([]byte("memory")), 2, 0), export("interface_version_8", 2), export("deallocate", 3),
			export("allocate", 4), export("instantiate", 5), export(name, 6), export("query", 7), export("sudo", 8)),
		section(10, body(), body(), allocate, body(i32(response)), body(migrate, i32(response)), body(i32(response)), body(i32(response))),
		section(11, data...),
		c.extra)
}

// contracts are those that come with wasmvm.
func contracts(t *testing.T) string {
	dir, err := exec.Command("go", "list", "-m", "-f", "{{.Dir}}", "github.com/CosmWasm/wasmvm/v2").Output()
	require.NoError(t, err)
	return filepath.Join(strings.TrimSpace(string(dir)), "testdata")
}

func TestFixtures(t *testing.T) {
	app := helpers.Setup(t)
	ctx := app.BaseApp.NewUncachedContext(false, cmtproto.Header{Height: 100, Time: time.Unix(1700000000, 0).UTC(), ChainID: "gaia-app", NextValidatorsHash: bytes.Repeat([]byte{7}, 32)})
	ctx = ctx.WithHeaderInfo(header.Info{Height: 100, Time: ctx.BlockTime(), ChainID: "gaia-app"})
	module := func(name string) sdk.AccAddress { return authtypes.NewModuleAddress(name) }
	user, gov := module("user").String(), module("gov").String()
	clients := app.IBCKeeper.ClientKeeper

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
		kind := "/" + proto.MessageName(msg)
		cached, _ := ctx.CacheContext()
		change(cached)
		before := dump(cached)
		c := Case{Name: name, Type: kind, Value: value, Events: [][]any{}, Before: kvs(base, before), Reset: true}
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
		}()
		cases = append(cases, c)
	}
	add := func(name string, msg proto.Message) { after(name, msg, func(sdk.Context) {}) }

	sum := func(code []byte) []byte { sum := sha256.Sum256(code); return sum[:] }
	allow := func(ctx sdk.Context, codes ...[]byte) {
		for _, code := range codes {
			require.NoError(t, app.WasmClientKeeper.GetChecksums().Set(ctx, sum(code)))
		}
	}
	const fine = `{"ok":{"messages":[],"attributes":[],"events":[],"data":null}}`
	plain := Contract{response: fine}.code()
	other := Contract{response: `{"ok":{"messages":[],"attributes":[],"events":[],"data":"AQ=="}}`}.code()

	// Storing code
	pack := func(code []byte, change func(*gzip.Writer)) []byte {
		out := bytes.Buffer{}
		w := gzip.NewWriter(&out)
		change(w)
		_, err := w.Write(code)
		require.NoError(t, err)
		require.NoError(t, w.Close())
		return out.Bytes()
	}
	zip := func(code []byte) []byte { return pack(code, func(*gzip.Writer) {}) }
	store := func(name string, code []byte) {
		add("store "+name, ibcwasm.NewMsgStoreCode(gov, code))
	}
	zipped := zip(plain)
	store("plain", plain)
	store("other", other)
	store("zipped", zipped)
	named := pack(plain, func(w *gzip.Writer) { w.Name, w.Comment, w.Extra = "a.wasm", "no", []byte("ab") })
	store("zipped with a name", named)
	store("zipped twice", append(append([]byte{}, zipped...), zipped...))
	store("zipped with more", append(append([]byte{}, zipped...), "more"...))
	store("zipped inside", zip(zipped))
	for _, n := range []int{3, 9, 10, 11, 100, len(zipped) - 9, len(zipped) - 8, len(zipped) - 7, len(zipped) - 1} {
		store(fmt.Sprintf("cut at %d", n), zipped[:n])
	}
	for _, n := range []int{10, 12, 14, 18, 20} {
		store(fmt.Sprintf("with a name, cut at %d", n), named[:n])
	}
	for _, n := range []int{1, 4, 5, 8} {
		changed := append([]byte{}, zipped...)
		changed[len(changed)-n] ^= 1
		store(fmt.Sprintf("with another end %d", n), changed)
	}
	store("nothing", nil)
	store("zipped nothing", zip(nil))
	store("too large", zip(make([]byte, ibcwasm.MaxWasmSize+1)))
	store("much too large", zip(make([]byte, 3*ibcwasm.MaxWasmSize)))
	for i, code := range [][]byte{{0}, []byte("\x00as"), []byte("\x00asm"), []byte("text"), []byte("\x00asm\x01\x00\x00\x00"), []byte("\x00asm\x02\x00\x00\x00"), []byte("\x00asm\x01\x00\x00\x00\x01"), plain[:len(plain)-1], plain[:200]} {
		store(fmt.Sprintf("bad %d", i), code)
		store(fmt.Sprintf("bad %d zipped", i), zip(code))
	}
	rename := func(from, to string) []byte { return bytes.Replace(plain, []byte(from), []byte(to), 1) }
	store("without a version", rename("interface_version_8", "interface_version_x"))
	store("with an old version", rename("interface_version_8", "interface_version_7"))
	store("without allocate", rename("allocate", "allocatx"))
	store("with another import", rename("db_write", "db_wrote"))
	store("with imports from elsewhere", rename("env", "enw"))
	store("without migrate", Contract{response: fine, migrate: "migratx"}.code())
	for _, capability := range []string{"iterator", "stargate", "cosmwasm_2_2", "cosmwasm_3_0", "osmosis"} {
		store("that requires "+capability, Contract{response: fine, migrate: "requires_" + capability}.code())
	}
	names := []string{"hackatom.wasm", "floaty_2.0.wasm", "cyberpunk.wasm", "ibc_reflect.wasm"}
	real := map[string][]byte{}
	for _, name := range names {
		code, err := os.ReadFile(filepath.Join(contracts(t), name))
		require.NoError(t, err)
		real[name] = code
		store(name, zip(code))
	}
	after("store again", ibcwasm.NewMsgStoreCode(gov, plain), func(ctx sdk.Context) { allow(ctx, plain) })
	after("store zipped again", ibcwasm.NewMsgStoreCode(gov, zipped), func(ctx sdk.Context) { allow(ctx, plain) })
	for _, signer := range []string{user, "", "x", sdk.ValAddress(module("gov")).String()} {
		add("store by "+signer, ibcwasm.NewMsgStoreCode(signer, plain))
		add("store nothing by "+signer, ibcwasm.NewMsgStoreCode(signer, nil))
	}

	// Removing it
	hash := sum(plain)
	remove := func(name, signer string, checksum []byte) {
		after("remove "+name, ibcwasm.NewMsgRemoveChecksum(signer, checksum), func(ctx sdk.Context) { allow(ctx, plain, other) })
	}
	for _, signer := range []string{gov, user, "", "x"} {
		remove("by "+signer, signer, hash)
		remove("nothing by "+signer, signer, nil)
	}
	for _, checksum := range [][]byte{hash[:31], append(append([]byte{}, hash...), 1), sum(nil), sum(other)} {
		remove(fmt.Sprintf("%x", checksum), gov, checksum)
	}
	// Code that never came to the VM
	after("remove unknown", ibcwasm.NewMsgRemoveChecksum(gov, sum([]byte("x"))), func(ctx sdk.Context) { allow(ctx, []byte("x")) })

	// Moving a client to other code
	const id = "08-wasm-1"
	set := func(ctx sdk.Context, height clientv1.Height) {
		clients.SetClientState(ctx, id, &ibcwasm.ClientState{Data: []byte("data"), Checksum: sum(other), LatestHeight: height})
	}
	migrate := func(name string, msg *ibcwasm.MsgMigrateContract, codes ...[]byte) {
		after("migrate "+name, msg, func(ctx sdk.Context) {
			set(ctx, clientv1.NewHeight(1, 9))
			allow(ctx, codes...)
		})
	}
	to := func(code []byte, message string) *ibcwasm.MsgMigrateContract {
		return ibcwasm.NewMsgMigrateContract(gov, id, sum(code), []byte(message))
	}
	migrate("plain", to(plain, "{}"), plain, other)
	migrate("plain with a text", to(plain, "no JSON"), plain)
	migrate("to the same", to(other, "{}"), other)
	migrate("to what is not stored", to(plain, "{}"), other)
	migrate("to the same, not stored", to(other, "{}"))
	migrate("without a message", to(plain, ""), plain)
	for _, client := range []string{"08-wasm-2", "08-wasm", "08-wasm-", "08-wasm-x", "08-wasmx-1", "08-wasm-99999999999999999999", "07-tendermint-0", "wasm-1", "09-localhost", "", "a/b-1"} {
		msg := to(plain, "{}")
		msg.ClientId = client
		migrate("client "+client, msg, plain)
	}
	for _, signer := range []string{user, "", "x"} {
		msg := to(plain, "{}")
		msg.Signer = signer
		migrate("by "+signer, msg, plain)
	}
	for _, n := range []int{0, 31, 33} {
		msg := to(plain, "{}")
		msg.Checksum = make([]byte, n)
		migrate(fmt.Sprintf("checksum of %d bytes", n), msg, plain)
	}
	after("migrate without a height", to(plain, "{}"), func(ctx sdk.Context) {
		set(ctx, clientv1.ZeroHeight())
		allow(ctx, plain)
	})

	// Code has to be stored before clients can use it, also in the VM.
	both := func(name string, contract Contract) {
		code := contract.code()
		store("for "+name, code)
		migrate(name, to(code, "{}"), code)
	}
	for i, response := range []string{
		`{"error":"no"}`,
		`{"error":"100% of \u00e9 <no>"}`,
		`{"ok":{"messages":[{"id":1,"msg":{"custom":{}},"gas_limit":null,"reply_on":"never"}],"attributes":[],"events":[],"data":null}}`,
		`{"ok":{"messages":[],"attributes":[{"key":"a","value":"b"}],"events":[],"data":null}}`,
		`{"ok":{"messages":[],"attributes":[],"events":[{"type":"a","attributes":[]}],"data":null}}`,
		`{"ok":{"messages":[],"attributes":[{"key":"a","value":"b"}],"events":[{"type":"a","attributes":[]}],"data":null}}`,
	} {
		both(fmt.Sprintf("response %d", i), Contract{response: response})
	}
	both("without the entry point", Contract{response: fine, migrate: "migratx"})
	both("with more parameters", Contract{response: fine, parameters: 3})
	both("that crashes", Contract{response: fine, crashes: true})
	both("that writes", Contract{response: fine, key: "key", value: []byte("value")})
	both("that deletes nothing", Contract{response: fine, key: "key", deletes: true})
	both("that deletes the client", Contract{response: fine, key: "clientState", deletes: true})
	anyState := func(state proto.Message) []byte {
		packed, err := codectypes.NewAnyWithValue(state)
		require.NoError(t, err)
		value, err := proto.Marshal(packed)
		require.NoError(t, err)
		return value
	}
	for name, state := range map[string]proto.Message{
		"a new state":              &ibcwasm.ClientState{Data: []byte("new"), Checksum: sum(nil), LatestHeight: clientv1.NewHeight(3, 4)},
		"an empty state":           &ibcwasm.ClientState{},
		"a state of Tendermint":    tm.NewClientState("a-1", tm.DefaultTrustLevel, time.Hour, 2*time.Hour, time.Minute, clientv1.NewHeight(1, 1), commitment.GetSDKSpecs(), nil),
		"a state of a solo client": &solomachine.ClientState{Sequence: 1, ConsensusState: &solomachine.ConsensusState{}},
	} {
		both("that writes "+name, Contract{response: fine, key: "clientState", value: anyState(state)})
	}
	// Without a height, which Go adds
	short, err := proto.Marshal(&codectypes.Any{TypeUrl: "/ibc.lightclients.wasm.v1.ClientState", Value: []byte{10, 1, 'a'}})
	require.NoError(t, err)
	both("that writes a short state", Contract{response: fine, key: "clientState", value: short})

	untyped, err := proto.Marshal(&codectypes.Any{Value: []byte{10, 1, 'a'}})
	require.NoError(t, err)
	both("that writes a state without a type", Contract{response: fine, key: "clientState", value: untyped})
	hackatom := real["hackatom.wasm"]
	config := func(ctx sdk.Context) {
		set(ctx, clientv1.NewHeight(1, 9))
		allow(ctx, hackatom)
		clients.ClientStore(ctx, id).Set([]byte("config"), []byte(`{"verifier":"a","beneficiary":"b","funder":"c"}`))
	}
	after("migrate to hackatom", to(hackatom, `{"verifier":"`+user+`"}`), config)
	after("migrate to hackatom with something else", to(hackatom, `{}`), config)
	migrate("to hackatom without its state", to(hackatom, `{"verifier":"`+user+`"}`), hackatom)
	migrate("to floaty", to(real["floaty_2.0.wasm"], `{}`), real["floaty_2.0.wasm"])

	for _, kind := range []string{"Store", "Remove", "Migrate"} {
		ok := 0
		for _, c := range cases {
			if strings.Contains(c.Type, kind) && c.Error == nil {
				ok++
			}
		}
		fmt.Println(kind, "succeeds", ok)
	}
	fmt.Println(len(cases), "cases")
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
