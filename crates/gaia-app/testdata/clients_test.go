// Writes clients.json, which a test in src/ibc/upgrade.rs repeats: what Gaia
// does with messages for light clients of a made-up chain, with real
// signatures and proofs. In a checkout of Gaia v29.2.1, put this file and limits_test.go into a directory of its own below
// app/ and run
//
//	OUT=<path of clients.json> go test ./app/<directory>/
package clients

import (
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"sort"
	"strings"
	"testing"
	"time"

	dbm "github.com/cosmos/cosmos-db"
	"github.com/cosmos/gogoproto/proto"
	"github.com/stretchr/testify/require"

	errorsmod "cosmossdk.io/errors"
	"cosmossdk.io/log"
	"cosmossdk.io/store/metrics"
	"cosmossdk.io/store/rootmulti"
	storetypes "cosmossdk.io/store/types"

	"github.com/cometbft/cometbft/crypto/tmhash"
	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"
	cmtversion "github.com/cometbft/cometbft/proto/tendermint/version"
	cmttypes "github.com/cometbft/cometbft/types"

	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"

	client "github.com/cosmos/ibc-go/v10/modules/core/02-client/types"
	connection "github.com/cosmos/ibc-go/v10/modules/core/03-connection/types"
	commitment "github.com/cosmos/ibc-go/v10/modules/core/23-commitment/types"
	"github.com/cosmos/ibc-go/v10/modules/core/exported"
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
	Changes []KV    `json:"changes"`
	// Whether the state goes back to the start afterwards.
	Reset bool `json:"reset"`
	// What happens with less gas than it takes
	Limits []Limited `json:"limits,omitempty"`
}

const (
	chain = "other-1"
	now   = 1700000000
)

func TestFixtures(t *testing.T) {
	app := helpers.Setup(t)
	header := cmtproto.Header{Height: 100, Time: time.Unix(now, 0).UTC(), ChainID: "gaia-app"}
	start := app.BaseApp.NewUncachedContext(false, header)
	signer := authtypes.NewModuleAddress("relayer").String()
	governance := authtypes.NewModuleAddress("gov").String()
	at := func(ago time.Duration) time.Time { return time.Unix(now, 0).UTC().Add(-ago) }
	day := 24 * time.Hour

	validators := func(n int, power int64) (*cmttypes.ValidatorSet, map[string]cmttypes.PrivValidator) {
		keys := map[string]cmttypes.PrivValidator{}
		all := []*cmttypes.Validator{}
		for i := 0; i < n; i++ {
			key := cmttypes.NewMockPV()
			public, err := key.GetPubKey()
			require.NoError(t, err)
			keys[public.Address().String()] = key
			all = append(all, cmttypes.NewValidator(public, power))
		}
		return cmttypes.NewValidatorSet(all), keys
	}
	vals, keys := validators(3, 10)
	others, otherKeys := validators(2, 10)

	// The old chain's store, with what it upgrades to.
	upgraded := func(change func(*tm.ClientState)) *tm.ClientState {
		state := tm.NewClientState("other-2", tm.DefaultTrustLevel, 1, 14*day, 1, client.NewHeight(2, 1),
			commitment.GetSDKSpecs(), []string{"upgrade", "upgradedIBCState"})
		change(state)
		return state
	}
	plain := upgraded(func(*tm.ClientState) {})
	plainConsensus := &tm.ConsensusState{Timestamp: at(day), NextValidatorsHash: vals.Hash()}
	variants := map[string]*tm.ClientState{
		"longer":     upgraded(func(s *tm.ClientState) { s.UnbondingPeriod = 30 * day }),
		"odd":        upgraded(func(s *tm.ClientState) { s.UnbondingPeriod = 14*day + 7 }),
		"no id":      upgraded(func(s *tm.ClientState) { s.ChainId = " " }),
		"revision":   upgraded(func(s *tm.ClientState) { s.ChainId = "other-3" }),
		"no specs":   upgraded(func(s *tm.ClientState) { s.ProofSpecs = nil }),
		"no path":    upgraded(func(s *tm.ClientState) { s.UpgradePath = nil }),
		"empty path": upgraded(func(s *tm.ClientState) { s.UpgradePath = []string{" "} }),
		"tiny":       upgraded(func(s *tm.ClientState) { s.UnbondingPeriod = 1 }),
		"zero":       upgraded(func(s *tm.ClientState) { s.UnbondingPeriod = 0 }),
	}
	type stored struct {
		root          []byte
		client, state []byte
	}
	commit := func(state *tm.ClientState) stored {
		store := rootmulti.NewStore(dbm.NewMemDB(), log.NewNopLogger(), metrics.NewNoOpMetrics())
		key := storetypes.NewKVStoreKey("upgrade")
		store.MountStoreWithDB(key, storetypes.StoreTypeIAVL, nil)
		require.NoError(t, store.LoadLatestVersion())
		names := []string{"upgradedIBCState/50/upgradedClient", "upgradedIBCState/50/upgradedConsState"}
		bz, err := app.AppCodec().MarshalInterface(state.ZeroCustomFields())
		require.NoError(t, err)
		store.GetKVStore(key).Set([]byte(names[0]), bz)
		bz, err = app.AppCodec().MarshalInterface(plainConsensus)
		require.NoError(t, err)
		store.GetKVStore(key).Set([]byte(names[1]), bz)
		store.GetKVStore(key).Set([]byte("other"), []byte("value"))
		id := store.Commit()
		proofs := [][]byte{}
		for _, name := range names {
			res, err := store.Query(&storetypes.RequestQuery{Path: "/upgrade/key", Data: []byte(name), Height: id.Version, Prove: true})
			require.NoError(t, err)
			proof, err := commitment.ConvertProofs(res.ProofOps)
			require.NoError(t, err)
			bz, err := app.AppCodec().Marshal(&proof)
			require.NoError(t, err)
			proofs = append(proofs, bz)
		}
		return stored{id.Hash, proofs[0], proofs[1]}
	}

	pack := func(msg proto.Message) *codectypes.Any {
		any, err := codectypes.NewAnyWithValue(msg)
		require.NoError(t, err)
		return any
	}
	signed := func(id string, height int64, when time.Time, app []byte, set *cmttypes.ValidatorSet, keys map[string]cmttypes.PrivValidator) *tm.Header {
		hash := tmhash.Sum([]byte{0})
		h := cmttypes.Header{
			Version: cmtversion.Consensus{Block: 11}, ChainID: id, Height: height, Time: when,
			LastBlockID:    cmttypes.BlockID{Hash: hash, PartSetHeader: cmttypes.PartSetHeader{Total: 1, Hash: hash}},
			LastCommitHash: hash, DataHash: hash, ValidatorsHash: set.Hash(), NextValidatorsHash: set.Hash(),
			ConsensusHash: hash, AppHash: app, LastResultsHash: hash, EvidenceHash: hash, ProposerAddress: set.Proposer.Address,
		}
		blockID := cmttypes.BlockID{Hash: h.Hash(), PartSetHeader: cmttypes.PartSetHeader{Total: 3, Hash: hash}}
		votes := cmttypes.NewVoteSet(id, height, 1, cmtproto.PrecommitType, set)
		signers := []cmttypes.PrivValidator{}
		for _, v := range set.Validators {
			signers = append(signers, keys[v.Address.String()])
		}
		commit, err := cmttypes.MakeExtCommit(blockID, height, 1, votes, signers, when, false)
		require.NoError(t, err)
		valSet, err := set.ToProto()
		require.NoError(t, err)
		valSet.TotalVotingPower = set.TotalVotingPower()
		trusted, err := vals.ToProto()
		require.NoError(t, err)
		trusted.TotalVotingPower = vals.TotalVotingPower()
		return &tm.Header{
			SignedHeader: &cmtproto.SignedHeader{Header: h.ToProto(), Commit: commit.ToCommit().ToProto()},
			ValidatorSet: valSet, TrustedHeight: client.NewHeight(1, 50), TrustedValidators: trusted,
		}
	}

	dump := func(ctx sdk.Context) map[string][]byte {
		all := map[string][]byte{}
		for _, name := range []string{"ibc"} {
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
			store, key, _ := strings.Cut(k, "|")
			out = append(out, KV{store, []byte(key), v})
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
	base := dump(start)
	ctx, _ := start.CacheContext()
	cases := []Case{}
	run := func(name string, msg sdk.Msg) {
		bz, err := proto.Marshal(msg)
		require.NoError(t, err)
		url := "/" + proto.MessageName(msg)
		var decoded sdk.Msg
		require.NoError(t, app.InterfaceRegistry().UnpackAny(&codectypes.Any{TypeUrl: url, Value: bz}, &decoded), name)
		c := Case{Name: name, Type: url, Value: bz, Events: [][]any{}}
		before := dump(ctx)
		cached, write := ctx.CacheContext()
		cached = cached.WithGasMeter(storetypes.NewInfiniteGasMeter())
		func() {
			defer func() {
				if r := recover(); r != nil {
					c.Error = []any{"undefined", 111222, fmt.Sprint(r)}
				}
			}()
			res, err := app.MsgServiceRouter().Handler(decoded)(cached, decoded)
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
			c.Limits = limits(ctx, c.Gas, func(ctx sdk.Context) error {
				_, err := app.MsgServiceRouter().Handler(decoded)(ctx, decoded)
				return err
			})
			write()
		}()
		c.Changes = kvs(before, dump(ctx))
		cases = append(cases, c)
	}
	reset := func() {
		cases[len(cases)-1].Reset = true
		ctx, _ = start.CacheContext()
	}
	create := func(name string, root []byte, change func(*tm.ClientState)) {
		state := tm.NewClientState(chain, tm.DefaultTrustLevel, 14*day, 21*day, 10*time.Second, client.NewHeight(1, 50),
			commitment.GetSDKSpecs(), []string{"upgrade", "upgradedIBCState"})
		change(state)
		consensus := tm.NewConsensusState(at(2*day), commitment.NewMerkleRoot(root), vals.Hash())
		run(name, &client.MsgCreateClient{ClientState: pack(state), ConsensusState: pack(consensus), Signer: signer})
	}
	same := func(*tm.ClientState) {}
	const id = "07-tendermint-0"
	upgrade := func(name, id string, state *tm.ClientState, consensus *tm.ConsensusState, proofs stored) {
		run(name, &client.MsgUpgradeClient{ClientId: id, ClientState: pack(state), ConsensusState: pack(consensus),
			ProofUpgradeClient: proofs.client, ProofUpgradeConsensusState: proofs.state, Signer: signer})
	}

	normal := commit(plain)
	create("create", normal.root, same)
	upgrade("upgrade: no client", "07-tendermint-9", plain, plainConsensus, normal)
	upgrade("upgrade: id", "x", plain, plainConsensus, normal)
	upgrade("upgrade: no proof", id, plain, plainConsensus, stored{nil, nil, normal.state})
	upgrade("upgrade: no consensus proof", id, plain, plainConsensus, stored{nil, normal.client, nil})
	upgrade("upgrade: unreadable proof", id, plain, plainConsensus, stored{nil, []byte{1}, normal.state})
	upgrade("upgrade: unreadable consensus proof", id, plain, plainConsensus, stored{nil, normal.client, []byte{1}})
	upgrade("upgrade: other proof", id, plain, plainConsensus, stored{nil, normal.state, normal.client})
	upgrade("upgrade: other consensus proof", id, plain, plainConsensus, stored{nil, normal.client, normal.client})
	upgrade("upgrade: other client", id, variants["longer"], plainConsensus, normal)
	upgrade("upgrade: other consensus", id, plain, &tm.ConsensusState{Timestamp: at(0), NextValidatorsHash: vals.Hash()}, normal)
	upgrade("upgrade: low", id, upgraded(func(s *tm.ClientState) { s.LatestHeight = client.NewHeight(1, 50) }), plainConsensus, normal)
	run("upgrade: signer", &client.MsgUpgradeClient{ClientId: id, ClientState: pack(plain), ConsensusState: pack(plainConsensus),
		ProofUpgradeClient: normal.client, ProofUpgradeConsensusState: normal.state, Signer: "x"})
	custom := upgraded(func(s *tm.ClientState) {
		s.TrustingPeriod = 5
		s.MaxClockDrift = 5
		s.FrozenHeight = client.NewHeight(0, 1)
	})
	upgrade("upgrade", id, custom, plainConsensus, normal)
	upgrade("upgrade: again", id, plain, plainConsensus, normal)
	reset()
	names := []string{}
	for name := range variants {
		names = append(names, name)
	}
	sort.Strings(names)
	for _, name := range names {
		proofs := commit(variants[name])
		create("create: "+name, proofs.root, same)
		upgrade("upgrade: "+name, id, variants[name], plainConsensus, proofs)
		reset()
	}
	create("create: cannot upgrade", normal.root, func(s *tm.ClientState) { s.UpgradePath = nil })
	upgrade("upgrade: cannot", id, plain, plainConsensus, normal)
	upgrade("upgrade: cannot, low", id, upgraded(func(s *tm.ClientState) { s.LatestHeight = client.NewHeight(1, 1) }), plainConsensus, normal)
	reset()
	create("create: short", normal.root, func(s *tm.ClientState) { s.TrustingPeriod = day })
	reset()

	for i, change := range []func(*tm.ClientState){
		func(s *tm.ClientState) { s.TrustLevel = tm.Fraction{Numerator: 1, Denominator: 4} },
		func(s *tm.ClientState) { s.TrustLevel = tm.Fraction{Numerator: 1, Denominator: 0} },
		func(s *tm.ClientState) { s.ChainId = "" },
		func(s *tm.ClientState) { s.ChainId = strings.Repeat("a", 51) },
		func(s *tm.ClientState) { s.TrustingPeriod = 0 },
		func(s *tm.ClientState) { s.UnbondingPeriod = 0 },
		func(s *tm.ClientState) { s.TrustingPeriod = 21 * day },
		func(s *tm.ClientState) { s.MaxClockDrift = 0 },
		func(s *tm.ClientState) { s.LatestHeight = client.NewHeight(2, 50) },
		func(s *tm.ClientState) { s.LatestHeight = client.NewHeight(1, 0) },
		func(s *tm.ClientState) { s.ProofSpecs = nil },
		func(s *tm.ClientState) { s.UpgradePath = []string{"a", ""} },
		func(s *tm.ClientState) { s.FrozenHeight = client.NewHeight(0, 1) },
	} {
		create(fmt.Sprintf("create: invalid %d", i), normal.root, change)
		reset()
	}

	update := func(name string, message exported.ClientMessage) {
		run("update: "+name, &client.MsgUpdateClient{ClientId: id, ClientMessage: pack(message.(proto.Message)), Signer: signer})
	}
	submit := func(name string, message exported.ClientMessage) {
		run("submit: "+name, &client.MsgSubmitMisbehaviour{ClientId: id, Misbehaviour: pack(message.(proto.Message)), Signer: signer}) //nolint:staticcheck
	}
	root := tmhash.Sum([]byte("a"))
	root2 := tmhash.Sum([]byte("b"))
	good := func(height int64, ago time.Duration, root []byte) *tm.Header {
		return signed(chain, height, at(ago), root, vals, keys)
	}
	two := func(a, b *tm.Header) *tm.Misbehaviour {
		return &tm.Misbehaviour{ClientId: id, Header1: a, Header2: b} //nolint:staticcheck
	}
	first := good(60, day, root)
	fork := good(60, day, root2)
	early := good(70, day+time.Hour, root)
	broken := good(61, day, root)
	broken.SignedHeader.Commit.Signatures[0].Signature[3] ^= 1
	for _, send := range []func(string, exported.ClientMessage){update, submit} {
		create("create", normal.root, same)
		send("header", first)
		send("header again", first)
		send("past header", good(55, day+time.Hour, root))
		send("other chain", signed("third-1", 61, at(day), root, vals, keys))
		send("other revision", signed("other-2", 61, at(day), root, vals, keys))
		send("other validators", signed(chain, 61, at(day), root, others, otherKeys))
		send("broken signature", broken)
		send("future", good(61, -time.Minute, root))
		send("not after the trusted time", good(61, 2*day, root))
		send("not after the trusted height", good(50, day, root))
		send("no such height", func() *tm.Header { h := good(61, day, root); h.TrustedHeight = client.NewHeight(1, 51); return h }())
		send("other trusted validators", func() *tm.Header {
			h := good(61, day, root)
			set, err := others.ToProto()
			require.NoError(t, err)
			set.TotalVotingPower = others.TotalVotingPower()
			h.TrustedValidators = set
			return h
		}())
		send("no trusted validators", func() *tm.Header { h := good(61, day, root); h.TrustedValidators = nil; return h }())
		send("no header", &tm.Header{})
		send("same header twice", two(first, first))
		send("in time order", two(good(70, day-time.Hour, root), first))
		send("wrong order", two(first, good(70, day, root)))
		send("other chain in the second", two(first, signed("third-1", 60, at(day), root2, vals, keys)))
		send("other validators in the second", two(first, signed(chain, 60, at(day), root2, others, otherKeys)))
		send("only one header", two(first, nil))
		send("no client id", &tm.Misbehaviour{Header1: first, Header2: fork})
		send("fork", two(first, fork))
		send("frozen", good(61, day, root))
		reset()
		create("create", normal.root, same)
		send("time", two(early, first))
		upgrade("upgrade: frozen", id, plain, plainConsensus, normal)
		reset()
		create("create", normal.root, same)
		send("header", first)
		send("another header for the height", fork)
		reset()
		create("create", normal.root, same)
		send("header", good(60, day, root))
		send("later header with an earlier time", early)
		reset()
		create("create", normal.root, same)
		send("higher header", good(80, day, root))
		send("lower header with a later time", good(70, time.Hour, root))
		reset()
	}
	freeze := func() {
		create("create", normal.root, same)
		submit("freeze", two(first, fork))
	}
	recover := func(name, subject, substitute, signer string) {
		run("recover: "+name, client.NewMsgRecoverClient(signer, subject, substitute))
	}
	higher := func(change func(*tm.ClientState)) func(*tm.ClientState) {
		return func(s *tm.ClientState) { s.LatestHeight = client.NewHeight(1, 90); change(s) }
	}
	const other = "07-tendermint-1"
	freeze()
	recover("signer", id, other, signer)
	recover("no signer", id, other, "")
	recover("no substitute", id, other, governance)
	recover("not Tendermint", id, "08-wasm-0", governance)
	recover("local substitute", id, "09-localhost", governance)
	recover("local", "09-localhost", id, governance)
	recover("no subject", other, id, governance)
	create("create: same height", normal.root, same)
	recover("same height", id, other, governance)
	create("create: longer drift", normal.root, higher(func(s *tm.ClientState) { s.MaxClockDrift = 11 * time.Second }))
	recover("not matching", id, "07-tendermint-2", governance)
	create("create: matching", normal.root, higher(func(s *tm.ClientState) { s.TrustingPeriod = 15 * day }))
	recover("active", "07-tendermint-3", id, governance)
	recover("matching", id, "07-tendermint-3", governance)
	recover("again", id, "07-tendermint-3", governance)
	reset()
	freeze()
	create("create: other chain", normal.root, func(s *tm.ClientState) {
		s.ChainId = "other-3"
		s.LatestHeight = client.NewHeight(3, 1)
	})
	recover("other chain", id, other, governance)
	reset()
	create("create", normal.root, same)
	run("submit: signer", &client.MsgSubmitMisbehaviour{ClientId: id, Misbehaviour: pack(two(first, fork)), Signer: "x"})                      //nolint:staticcheck
	run("submit: no client", &client.MsgSubmitMisbehaviour{ClientId: "07-tendermint-9", Misbehaviour: pack(two(first, fork)), Signer: signer}) //nolint:staticcheck
	fifty := strings.Repeat("a", 50)
	for i, bad := range []string{"", "    ", "abc", "abcd", "abcd-1", "a/b-1", "a b-1", "a%b-1", "07-tendermint-x", "07-tendermint--1",
		"07-tendermint-99999999999999999999", "06-solomachine-0", "08-other-0", "08-wasm-0/", fifty + "-1", fifty + "-123456789012345", "09-localhost"} {
		name := fmt.Sprintf("identifier %d", i)
		run(name+": update", &client.MsgUpdateClient{ClientId: bad, ClientMessage: pack(first), Signer: signer})
		upgrade(name+": upgrade", bad, plain, plainConsensus, normal)
		run(name+": inside", &client.MsgUpdateClient{ClientId: id, Signer: signer,
			ClientMessage: pack(&tm.Misbehaviour{ClientId: bad, Header1: first, Header2: first})}) //nolint:staticcheck
		counterparty := connection.NewCounterparty("07-tendermint-0", "", commitment.NewMerklePrefix([]byte("ibc")))
		run(name+": connection", connection.NewMsgConnectionOpenInit(bad, counterparty.ClientId, counterparty.Prefix, nil, 0, signer))
		run(name+": connection to", connection.NewMsgConnectionOpenInit(id, bad, counterparty.Prefix, nil, 0, signer))
		recovery := client.NewMsgRecoverClient(governance, bad, id)
		if len(bad) < 9 {
			run(name+": recover", recovery)
			run(name+": recover with", client.NewMsgRecoverClient(governance, id, bad))
			run(name+": recover itself", client.NewMsgRecoverClient(governance, bad, bad))
		}
	}
	run("submit: nothing", &client.MsgSubmitMisbehaviour{ClientId: id, Signer: signer}) //nolint:staticcheck
	run("update: nothing", &client.MsgUpdateClient{ClientId: id, Signer: signer})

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
