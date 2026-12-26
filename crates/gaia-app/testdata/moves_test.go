// Writes moves.json, which a test in src/ibc/recover.rs repeats: what Gaia does
// with messages that upgrade light clients, or recover one with another, if
// some of them are in CosmWasm. In a checkout of Gaia v29.2.1, put this file, limits_test.go,
// recorder_test.go and client_code_test.go into a directory of their own below
// app/ and run
//
//	OUT=<path of moves.json> go test -run Moves ./app/<directory>/
package clientcode

import (
	"bytes"
	"encoding/base64"
	"encoding/binary"
	"fmt"
	"testing"
	"time"

	"github.com/cosmos/gogoproto/proto"
	"github.com/stretchr/testify/require"

	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	ibcwasm "github.com/cosmos/ibc-go/modules/light-clients/08-wasm/v10/types"
	clientv1 "github.com/cosmos/ibc-go/v10/modules/core/02-client/types"
	commitment "github.com/cosmos/ibc-go/v10/modules/core/23-commitment/types"
	tm "github.com/cosmos/ibc-go/v10/modules/light-clients/07-tendermint"
)

// Code assembles a contract that answers a query with what it has at "status",
// and does some steps in "sudo".
type Code struct {
	regions int
	at      int
	data    [][]byte
	steps   []byte
}

// region puts a string into the memory and gives the instruction for it.
func (c *Code) region(text string) []byte {
	if c.at == 0 {
		c.at = 8192
	}
	c.regions++
	place := 16 * c.regions
	region := []byte{}
	for _, n := range []int{c.at, len(text), len(text)} {
		region = binary.LittleEndian.AppendUint32(region, uint32(n))
	}
	for _, part := range []struct {
		offset int
		bytes  []byte
	}{{place, region}, {c.at, []byte(text)}} {
		c.data = append(c.data, join([]byte{0}, i32(part.offset), []byte{0x0b}, sized(part.bytes)))
	}
	c.at += len(text)
	return i32(place)
}

func (c *Code) write(key, value string) *Code {
	c.steps = join(c.steps, c.region(key), c.region(value), []byte{0x10, 0})
	return c
}

func (c *Code) remove(key string) *Code {
	c.steps = join(c.steps, c.region(key), []byte{0x10, 1})
	return c
}

// message writes the message to a key.
func (c *Code) message(key string) *Code {
	c.steps = join(c.steps, c.region(key), []byte{0x20, 1, 0x10, 0})
	return c
}

// duplicate writes what is at a key, or "nothing", to another key.
func (c *Code) duplicate(from, to string) *Code {
	c.steps = join(c.steps, c.region(from), []byte{0x10, 2, 0x22, 2, 0x04, 0x40},
		c.region(to), []byte{0x20, 2, 0x10, 0, 0x05}, c.region(to), c.region("nothing"), []byte{0x10, 0, 0x0b})
	return c
}

// scan writes the next entries of an iterator to keys. No bound is "-".
func (c *Code) scan(start, end string, order, entries int, to string) *Code {
	bound := func(text string) []byte {
		if text == "-" {
			return i32(0)
		}
		return c.region(text)
	}
	c.steps = join(c.steps, bound(start), bound(end), i32(order), []byte{0x10, 3, 0x21, 2})
	for n := range entries {
		c.steps = join(c.steps, c.region(fmt.Sprintf("%s/%d", to, n)), []byte{0x20, 2, 0x10, 4, 0x10, 0})
	}
	return c
}

func (c *Code) code(response string) []byte {
	const i = 0x7f
	kind := func(parameters int, results int) []byte {
		return join([]byte{0x60}, sized(bytes.Repeat([]byte{i}, parameters)), sized(bytes.Repeat([]byte{i}, results)))
	}
	host := func(name string, kind byte) []byte {
		return join(sized([]byte("env")), sized([]byte(name)), []byte{0, kind})
	}
	body := func(code ...[]byte) []byte {
		return sized(join([]byte{1, 1, i}, join(code...), []byte{0x0b}))
	}
	// As in Contract
	allocate := sized(join([]byte{1, 1, i, 0x23, 0, 0x21, 1},
		[]byte{0x20, 1, 0x20, 1}, i32(12), []byte{0x6a, 0x36, 2, 0},
		[]byte{0x20, 1, 0x20, 0, 0x36, 2, 4},
		[]byte{0x20, 1, 0x20, 0, 0x6a}, i32(12), []byte{0x6a, 0x24, 0},
		[]byte{0x20, 1, 0x0b}))
	export := func(name string, function byte) []byte { return append(sized([]byte(name)), 0, function) }
	result, status := c.region(response), c.region("status")
	return join([]byte("\x00asm\x01\x00\x00\x00"),
		section(1, kind(0, 0), kind(1, 0), kind(1, 1), kind(2, 1), kind(3, 1), kind(2, 0)),
		section(2, host("db_write", 5), host("db_remove", 1), host("db_read", 2), host("db_scan", 4), host("db_next", 2)),
		section(3, []byte{0}, []byte{1}, []byte{2}, []byte{4}, []byte{3}, []byte{3}, []byte{3}),
		section(5, []byte{0, 2}),
		section(6, join([]byte{i, 1}, i32(65536), []byte{0x0b})),
		section(7, append(sized([]byte("memory")), 2, 0), export("interface_version_8", 5), export("deallocate", 6),
			export("allocate", 7), export("instantiate", 8), export("migrate", 9), export("query", 10), export("sudo", 11)),
		section(10, body(), body(), allocate, body(result), body(result), body(status, []byte{0x10, 2}), body(c.steps, result)),
		section(11, c.data...))
}

func TestMoves(t *testing.T) {
	app, start := setup(t)
	module := func(name string) sdk.AccAddress { return authtypes.NewModuleAddress(name) }
	user, gov := module("user").String(), module("gov").String()
	clients := app.IBCKeeper.ClientKeeper
	const fine = `{"ok":{"messages":[],"attributes":[],"events":[],"data":null}}`
	height := func(n uint64) clientv1.Height { return clientv1.NewHeight(0, n) }
	status := func(ctx sdk.Context, id, status string) {
		text := base64.StdEncoding.EncodeToString([]byte(fmt.Sprintf(`{"status":%q}`, status)))
		clients.ClientStore(ctx, id).Set([]byte("status"), []byte(`{"ok":"`+text+`"}`))
	}
	const subject, substitute = "08-wasm-0", "08-wasm-1"
	hash := bytes.Repeat([]byte{1}, 32)

	encoded := func(state *ibcwasm.ClientState) string {
		bz, err := clientv1.MarshalClientState(app.AppCodec(), state)
		require.NoError(t, err)
		return string(bz)
	}
	tendermint := tm.NewClientState("other-0", tm.DefaultTrustLevel, 14*24*time.Hour, 21*24*time.Hour, time.Minute, height(50), commitment.GetSDKSpecs(), []string{"upgrade", "upgradedIBCState"})
	other, err := clientv1.MarshalClientState(app.AppCodec(), tendermint)
	require.NoError(t, err)
	codes := []struct {
		name string
		code []byte
	}{
		{"writes the message", new(Code).message("message").message("subject/message").code(fine)},
		{"takes over the state", new(Code).duplicate("substitute/clientState", "subject/clientState").duplicate("substitute/consensusStates/0-60", "subject/consensusStates/0-60").
			duplicate("substitute/status", "subject/status").code(fine)},
		{"touches other keys", new(Code).write("substitute/a", "1").write("a", "2").write("subject", "3").write("subject/a", "5").
			remove("substitute/clientState").remove("b").remove("subject/b").
			duplicate("a", "subject/1").duplicate("subject/a", "subject/2").duplicate("substitute/b", "subject/3").duplicate("substitute/c", "subject/4").duplicate("", "subject/5").
			duplicate("substitute/subject/b", "subject/6").duplicate("subject", "subject/7").code(fine)},
		{"writes an empty key", new(Code).write("", "1").write("subject/a", "1").code(fine)},
		{"writes only a prefix", new(Code).write("subject/", "1").code(fine)},
		{"reads and removes empty keys", new(Code).write("a", "1").duplicate("", "a").duplicate("subject/", "subject/a").remove("").remove("subject/").code(fine)},
		{"scans", new(Code).scan("subject/", "subject/~", 1, 3, "subject/s1").scan("subject/", "subject/~", 2, 3, "subject/s2").
			scan("substitute/a", "substitute/z", 1, 5, "subject/s3").scan("substitute/a", "substitute/z", 2, 5, "subject/s4").code(fine)},
		{"scans what it may not", new(Code).scan("-", "-", 1, 2, "subject/s1").scan("subject/a", "-", 1, 2, "subject/s2").scan("-", "subject/z", 2, 2, "subject/s3").
			scan("subject/", "subject0", 1, 2, "subject/s4").scan("subject/a", "substitute/z", 2, 2, "subject/s5").scan("a", "z", 1, 2, "subject/s6").code(fine)},
		{"scans the wrong way", new(Code).scan("substitute/z", "substitute/a", 1, 2, "subject/s1").scan("substitute/a", "substitute/a", 2, 2, "subject/s2").code(fine)},
		{"scans up to nothing", new(Code).scan("substitute/a", "substitute/", 1, 2, "subject/s1").code(fine)},
		{"scans everything", new(Code).scan("-", "-", 1, 6, "s").scan("-", "b", 2, 3, "t").scan("c", "-", 1, 3, "u").code(fine)},
		{"deletes the state", new(Code).remove("clientState").remove("subject/clientState").code(fine)},
		{"writes another type", new(Code).write("clientState", string(other)).write("subject/clientState", string(other)).code(fine)},
		{"writes another checksum", new(Code).write("clientState", encoded(&ibcwasm.ClientState{Data: []byte("x"), Checksum: hash, LatestHeight: height(70)})).
			write("subject/clientState", encoded(&ibcwasm.ClientState{Data: []byte("x"), Checksum: hash, LatestHeight: height(70)})).code(fine)},
		{"fails", new(Code).write("subject/a", "1").code(`{"error":"no such <proof>"}`)},
		{"sends messages", new(Code).code(`{"ok":{"messages":[{"id":1,"msg":{"custom":{}},"gas_limit":null,"reply_on":"never","payload":""}],"attributes":[],"events":[],"data":null}}`)},
		{"has attributes", new(Code).code(`{"ok":{"messages":[],"attributes":[{"key":"a","value":"b"}],"events":[],"data":null}}`)},
		{"returns data", new(Code).write("a", "1").write("subject/a", "1").code(`{"ok":{"messages":[],"attributes":[],"events":[],"data":"AQ=="}}`)},
	}
	client := func(ctx sdk.Context, id string, code []byte, at uint64, is string) {
		clients.SetClientState(ctx, id, &ibcwasm.ClientState{Data: []byte("data of " + id), Checksum: checksumOf(code), LatestHeight: height(at)})
		store := clients.ClientStore(ctx, id)
		for _, key := range []string{"b", "consensusStates/0-60", "d"} {
			store.Set([]byte(key), []byte(key+" of "+id))
		}
		if is != "" {
			status(ctx, id, is)
		}
	}
	for _, c := range codes {
		require.NoError(t, app.WasmClientKeeper.GetChecksums().Set(start, checksumOf(c.code)))
	}
	client(start, subject, codes[0].code, 50, "Expired")
	client(start, substitute, codes[0].code, 60, "Active")
	set := func(ctx sdk.Context, id string, at uint64, latest *tm.ClientState, age time.Duration) {
		state := *latest
		state.LatestHeight = height(at)
		clients.SetClientState(ctx, id, &state)
		clients.SetClientConsensusState(ctx, id, height(at), tm.NewConsensusState(start.BlockTime().Add(-age), commitment.NewMerkleRoot(hash), hash))
		store := clients.ClientStore(ctx, id)
		tm.SetProcessedTime(store, height(at), uint64(now-5)*1e9)
		tm.SetProcessedHeight(store, height(at), height(99))
		tm.SetIterationKey(store, height(at))
	}
	set(start, "07-tendermint-0", 50, tendermint, 10*time.Second)
	set(start, "07-tendermint-1", 40, tendermint, 1000*time.Hour)
	set(start, "07-tendermint-2", 70, tendermint, 10*time.Second)

	r := newRecorder(t, app, start)
	nothing := func(sdk.Context) {}
	once := func(name string, msg proto.Message, change func(sdk.Context)) { r.after(name, msg, change); r.reset() }
	for _, c := range codes {
		once("store: "+c.name, ibcwasm.NewMsgStoreCode(gov, c.code), func(ctx sdk.Context) {
			require.NoError(t, app.WasmClientKeeper.GetChecksums().Remove(ctx, checksumOf(c.code)))
		})
	}
	recovery := clientv1.NewMsgRecoverClient(gov, subject, substitute)
	pack := func(state proto.Message) *codectypes.Any {
		value, err := codectypes.NewAnyWithValue(state)
		require.NoError(t, err)
		return value
	}
	raw := func(kind string, value []byte) *codectypes.Any { return &codectypes.Any{TypeUrl: kind, Value: value} }
	const wasmClient, wasmConsensus = "/ibc.lightclients.wasm.v1.ClientState", "/ibc.lightclients.wasm.v1.ConsensusState"
	newState := &ibcwasm.ClientState{Data: []byte("new"), Checksum: hash, LatestHeight: height(80)}
	newConsensus := &ibcwasm.ConsensusState{Data: []byte("newer")}
	upgrade := func(id string, state, consensus *codectypes.Any) *clientv1.MsgUpgradeClient {
		return &clientv1.MsgUpgradeClient{ClientId: id, ClientState: state, ConsensusState: consensus, ProofUpgradeClient: []byte("<p>"), ProofUpgradeConsensusState: []byte("q"), Signer: user}
	}
	plain := upgrade(subject, pack(newState), pack(newConsensus))
	for _, c := range codes {
		both := func(ctx sdk.Context) {
			client(ctx, subject, c.code, 50, "Expired")
			client(ctx, substitute, c.code, 60, "Active")
		}
		r.after("recover: "+c.name, recovery, both)
		r.after("recover again: "+c.name, recovery, nothing)
		r.reset()
		once("upgrade: "+c.name, plain, func(ctx sdk.Context) { client(ctx, subject, c.code, 50, "Active") })
	}
	for i, is := range []string{"Active", "Frozen", "Expired", "Unknown", "Unauthorized", ""} {
		name := fmt.Sprintf("status %d", i)
		once("recover: "+name, recovery, func(ctx sdk.Context) {
			client(ctx, subject, codes[1].code, 50, is)
			client(ctx, substitute, codes[1].code, 60, "Active")
		})
		once("recover with: "+name, recovery, func(ctx sdk.Context) { client(ctx, substitute, codes[1].code, 60, is) })
		once("upgrade: "+name, plain, func(ctx sdk.Context) { client(ctx, subject, codes[1].code, 50, is) })
	}
	for _, at := range []uint64{0, 49, 50, 51} {
		once(fmt.Sprintf("recover with height %d", at), recovery, func(ctx sdk.Context) { client(ctx, substitute, codes[0].code, at, "Active") })
		state := *newState
		state.LatestHeight = height(at)
		once(fmt.Sprintf("upgrade to height %d", at), upgrade(subject, pack(&state), pack(newConsensus)), func(ctx sdk.Context) { status(ctx, subject, "Active") })
	}
	once("recover: other code", recovery, func(ctx sdk.Context) { client(ctx, substitute, codes[1].code, 60, "Active") })
	once("recover: code is not stored", recovery, func(ctx sdk.Context) {
		require.NoError(t, app.WasmClientKeeper.GetChecksums().Remove(ctx, checksumOf(codes[0].code)))
	})
	once("recover: code of the subject is not stored", recovery, func(ctx sdk.Context) {
		client(ctx, subject, codes[1].code, 50, "Active")
		require.NoError(t, app.WasmClientKeeper.GetChecksums().Remove(ctx, checksumOf(codes[1].code)))
	})
	once("recover: signer", clientv1.NewMsgRecoverClient(user, subject, substitute), nothing)
	ids := []string{subject, substitute, "08-wasm-9", "07-tendermint-0", "07-tendermint-1", "07-tendermint-2", "07-tendermint-9", "09-localhost", "06-solomachine-0", "abcdefghi", "08-wasm"}
	for _, a := range ids {
		for _, b := range ids {
			once("recover "+a+" with "+b, clientv1.NewMsgRecoverClient(gov, a, b), nothing)
		}
	}
	only := func(allowed ...string) func(sdk.Context) {
		return func(ctx sdk.Context) {
			clients.SetParams(ctx, clientv1.NewParams(allowed...))
			status(ctx, substitute, "Active")
		}
	}
	for _, kind := range []string{"07-tendermint", "08-wasm"} {
		once("recover, only "+kind, recovery, only(kind))
		once("recover Tendermint, only "+kind, clientv1.NewMsgRecoverClient(gov, "07-tendermint-1", "07-tendermint-2"), only(kind))
		once("upgrade, only "+kind, upgrade(substitute, pack(newState), pack(newConsensus)), only(kind))
	}

	active := func(ctx sdk.Context) { status(ctx, subject, "Active") }
	tmConsensus := tm.NewConsensusState(start.BlockTime(), commitment.NewMerkleRoot(hash), hash)
	states := []struct {
		name  string
		state *codectypes.Any
	}{
		{"wasm", pack(newState)},
		{"no data", pack(&ibcwasm.ClientState{Checksum: hash, LatestHeight: height(80)})},
		{"empty data", raw(wasmClient, []byte{0x0a, 0, 0x1a, 2, 0x10, 80})},
		{"only a height", raw(wasmClient, []byte{0x1a, 2, 0x10, 80})},
		{"data twice", raw(wasmClient, []byte{0x0a, 1, 'a', 0x0a, 1, 'b', 0x1a, 2, 0x10, 80})},
		{"nothing", raw(wasmClient, nil)},
		{"odd data", pack(&ibcwasm.ClientState{Data: []byte{0xff, 0, 0xc3}, LatestHeight: height(80)})},
		{"a fraction", pack(&ibcwasm.ClientState{Data: []byte("other-0"), Checksum: []byte{8, 1, 16, 3}, LatestHeight: height(80)})},
		{"a long time", pack(&ibcwasm.ClientState{Data: []byte("other-0"), LatestHeight: clientv1.NewHeight(1<<62, 80)})},
		{"Tendermint", pack(tendermint)},
		{"later Tendermint", pack(func() *tm.ClientState { s := *tendermint; s.LatestHeight = height(80); return &s }())},
		{"odd Tendermint", pack(func() *tm.ClientState { s := *tendermint; s.ChainId = "a\xffb"; return &s }())},
		{"empty Tendermint", pack(&tm.ClientState{})},
		{"none", nil},
	}
	consensus := []struct {
		name  string
		state *codectypes.Any
	}{
		{"wasm", pack(newConsensus)},
		{"empty", pack(&ibcwasm.ConsensusState{})},
		{"empty data", raw(wasmConsensus, []byte{0x0a, 0})},
		{"a time", pack(&ibcwasm.ConsensusState{Data: []byte{8, 1}})},
		{"no time", pack(&ibcwasm.ConsensusState{Data: []byte{8, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f}})},
		{"Tendermint", pack(tmConsensus)},
		{"none", nil},
	}
	for _, id := range []string{subject, "07-tendermint-0"} {
		for _, a := range states {
			for _, b := range consensus {
				once("upgrade "+id+" to "+a.name+", "+b.name, upgrade(id, a.state, b.state), active)
			}
		}
	}
	for _, id := range append(ids, "", "a/b-1") {
		once("upgrade "+id, upgrade(id, pack(newState), pack(newConsensus)), active)
		once("upgrade "+id+" to Tendermint", upgrade(id, pack(tendermint), pack(tmConsensus)), active)
	}
	edit := func(name string, change func(*clientv1.MsgUpgradeClient)) {
		msg := *plain
		change(&msg)
		once("upgrade: "+name, &msg, active)
	}
	edit("no client proof", func(m *clientv1.MsgUpgradeClient) { m.ProofUpgradeClient = nil })
	edit("no consensus proof", func(m *clientv1.MsgUpgradeClient) { m.ProofUpgradeConsensusState = nil })
	edit("no signer", func(m *clientv1.MsgUpgradeClient) { m.Signer = "" })
	edit("odd signer", func(m *clientv1.MsgUpgradeClient) { m.Signer = "x" })
	r.save()
}
