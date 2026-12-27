// Writes light_client_queries.json, which src/wasm/light_client.rs reads: how
// Gaia answers the queries of light clients in CosmWasm. In a checkout of Gaia
// v29.2.1, put this file, limits_test.go, recorder_test.go, client_code_test.go and
// contract_queries_test.go into a directory of their own below app/ and run
//
//	OUT=<path of light_client_queries.json> go test -run LightClients ./app/<directory>/
package clientcode

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"strings"
	"testing"
	"time"

	"github.com/cosmos/gogoproto/proto"
	"github.com/prysmaticlabs/prysm/v5/crypto/bls"
	"github.com/stretchr/testify/require"

	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"

	ibcwasm "github.com/cosmos/ibc-go/modules/light-clients/08-wasm/v10/types"
	clientv1 "github.com/cosmos/ibc-go/v10/modules/core/02-client/types"
	connection "github.com/cosmos/ibc-go/v10/modules/core/03-connection/types"
	commitment "github.com/cosmos/ibc-go/v10/modules/core/23-commitment/types"
	commitmentv2 "github.com/cosmos/ibc-go/v10/modules/core/23-commitment/types/v2"
	tm "github.com/cosmos/ibc-go/v10/modules/light-clients/07-tendermint"
)

func TestLightClients(t *testing.T) {
	app, start := setup(t)
	gov := authtypes.NewModuleAddress("gov").String()
	clients := app.IBCKeeper.ClientKeeper
	base := func(data []byte) string { return base64.StdEncoding.EncodeToString(data) }
	const fine = `{"ok":{"messages":[],"attributes":[],"events":[],"data":null}}`
	answers := func(status string) []byte {
		return Contract{response: fine, answer: `{"ok":"` + base([]byte(`{"status":"`+status+`"}`)) + `"}`}.code()
	}
	refuses := Contract{response: `{"error":"no"}`, answer: `{"ok":"` + base([]byte(`{"status":"Active"}`)) + `"}`}.code()
	asks := asker("migrate")
	codes := [][]byte{asks, answers("Active"), answers("Frozen"), refuses}
	r := newRecorder(t, app, start)
	nothing := func(sdk.Context) {}
	for i, code := range codes {
		r.after(fmt.Sprintf("store %d", i), ibcwasm.NewMsgStoreCode(gov, code), nothing)
	}

	height := clientv1.NewHeight
	change := func(ctx sdk.Context) {
		for i, code := range codes[1:] {
			id := fmt.Sprintf("08-wasm-%d", i+1)
			clients.SetClientState(ctx, id, &ibcwasm.ClientState{Data: []byte("data"), Checksum: checksumOf(code), LatestHeight: height(1, 9)})
			clients.SetClientConsensusState(ctx, id, height(1, 9), &ibcwasm.ConsensusState{Data: []byte("consensus")})
		}
		clients.SetClientState(ctx, "08-wasm-4", &ibcwasm.ClientState{Data: []byte("data"), Checksum: checksumOf(codes[1])})
		for i, latest := range []uint64{10, 11} {
			id := fmt.Sprintf("07-tendermint-%d", i)
			clients.SetClientState(ctx, id, tm.NewClientState("chain-1", tm.DefaultTrustLevel, time.Hour, 2*time.Hour, time.Second, height(1, latest), commitment.GetSDKSpecs(), []string{"upgrade", "upgradedIBCState"}))
			clients.SetClientConsensusState(ctx, id, height(1, 10), tm.NewConsensusState(ctx.BlockTime(), commitment.NewMerkleRoot([]byte("root")), bytes.Repeat([]byte{3}, 32)))
		}
		app.IBCKeeper.ConnectionKeeper.SetConnection(ctx, "connection-0", connection.NewConnectionEnd(connection.OPEN, "07-tendermint-0", connection.NewCounterparty("07-tendermint-5", "connection-8", commitment.NewMerklePrefix([]byte("ibc"))), connection.GetCompatibleVersions(), 5))
		app.IBCKeeper.ConnectionKeeper.SetConnection(ctx, "connection-12", connection.ConnectionEnd{ClientId: "08-wasm-1"})
	}
	done := false
	ask := func(name, request string) {
		msg := ibcwasm.NewMsgMigrateContract(gov, "08-wasm-1", checksumOf(asks), []byte(request))
		r.after(name+" "+request, msg, func(ctx sdk.Context) {
			if !done {
				change(ctx)
				done = true
			}
			// Back to the first code
			clients.SetClientState(ctx, "08-wasm-1", &ibcwasm.ClientState{Data: []byte("data"), Checksum: checksumOf(codes[1]), LatestHeight: height(1, 9)})
		})
	}
	raw := func(name, path string, data []byte) {
		ask(name, `{"stargate":{"path":"`+path+`","data":"`+base(data)+`"}}`)
	}
	query := func(path string, msg proto.Message) {
		data, err := proto.Marshal(msg)
		require.NoError(t, err)
		raw(strings.ReplaceAll(fmt.Sprint(msg), "\n", " "), path, data)
	}
	const client, consensus, link, member = "/ibc.core.client.v1.Query/ClientState", "/ibc.core.client.v1.Query/ConsensusState", "/ibc.core.connection.v1.Query/Connection", "/ibc.core.client.v1.Query/VerifyMembership"

	ids := []string{"07-tendermint-0", "07-tendermint-1", "07-tendermint-2", "08-wasm-1", "08-wasm-2", "08-wasm-3", "08-wasm-4", "08-wasm-9", "09-localhost", "09-localhost-1", "06-solomachine-0", "wasm-1", "abc", "abcd", "", " ", "a/b/c/d", "07-tendermint", strings.Repeat("a", 64), strings.Repeat("a", 65), "07-tendermint-é"}
	for _, id := range ids {
		query(client, &clientv1.QueryClientStateRequest{ClientId: id})
		for _, at := range []clientv1.Height{height(1, 9), height(1, 10), height(0, 0), height(1, 0), height(0, 10)} {
			for _, latest := range []bool{false, true} {
				query(consensus, &clientv1.QueryConsensusStateRequest{ClientId: id, RevisionNumber: at.RevisionNumber, RevisionHeight: at.RevisionHeight, LatestHeight: latest})
			}
		}
		query(member, &clientv1.QueryVerifyMembershipRequest{ClientId: id, Proof: []byte("proof"), ProofHeight: height(1, 9), MerklePath: commitmentv2.NewMerklePath([]byte("ibc"), []byte("key")), Value: []byte("value"), TimeDelay: 1, BlockDelay: 2})
	}
	for _, change := range []func(*clientv1.QueryVerifyMembershipRequest){
		func(q *clientv1.QueryVerifyMembershipRequest) { q.Proof = nil },
		func(q *clientv1.QueryVerifyMembershipRequest) { q.Value = nil },
		func(q *clientv1.QueryVerifyMembershipRequest) { q.ProofHeight = height(0, 0) },
		func(q *clientv1.QueryVerifyMembershipRequest) { q.ProofHeight = height(2, 1) },
		func(q *clientv1.QueryVerifyMembershipRequest) { q.MerklePath.KeyPath = nil },
		func(q *clientv1.QueryVerifyMembershipRequest) { q.Proof = bytes.Repeat([]byte("p"), 5000) },
	} {
		q := clientv1.QueryVerifyMembershipRequest{ClientId: "08-wasm-1", Proof: []byte("proof"), ProofHeight: height(1, 9), MerklePath: commitmentv2.NewMerklePath([]byte("ibc"), []byte("key")), Value: []byte("value")}
		change(&q)
		query(member, &q)
	}
	for _, id := range []string{"connection-0", "connection-12", "connection-1", "connection-localhost", "", "x", "connection", "connection/0", strings.Repeat("c", 65), "connectioné"} {
		query(link, &connection.QueryConnectionRequest{ConnectionId: id})
	}
	for _, path := range []string{client, consensus, link, member} {
		raw("nothing", path, nil)
		raw("a cut field", path, []byte{0x0a, 5, 'a'})
		raw("a wrong type", path, []byte{0x08, 5})
		raw("an unknown field", path, []byte{0x0a, 4, 'a', 'b', 'c', 'd', 0xfa, 1, 0})
	}
	for _, path := range []string{"", "/", "/ibc.core.client.v1.Query/ClientStates", "/cosmos.bank.v1beta1.Query/Balance", "ibc.core.client.v1.Query/ClientState", "/a<b>"} {
		raw("path", path, nil)
	}
	for _, request := range []string{
		`{"bank":{"supply":{"denom":"stake"}}}`, `{"bank":{"other":{}}}`, `{"bank":null}`, `{"other":{}}`, "{}", "null", `{"stargate":null}`, `{"custom":null}`,
		`{"grpc":{"path":"` + client + `","data":""}}`, `{"wasm":{"smart":{"contract_addr":"a","msg":""}}}`, `{"ibc":{"port_id":{}}}`, `{"staking":{"bonded_denom":{}}}`,
	} {
		ask("other", request)
	}

	message := [32]byte{9}
	keys, signatures := []string{}, []bls.Signature{}
	for i := byte(1); i < 4; i++ {
		key, err := bls.SecretKeyFromBytes(append(make([]byte, 31), i))
		require.NoError(t, err)
		keys = append(keys, base(key.PublicKey().Marshal()))
		signatures = append(signatures, key.Sign(message[:]))
	}
	unbase := func(text string) []byte { data, _ := base64.StdEncoding.DecodeString(text); return data }
	first := unbase(keys[0])
	negated := append([]byte{first[0] ^ 0x20}, first[1:]...)
	infinity := append([]byte{0xc0}, make([]byte, 47)...)
	// On the curve, not in the group
	outside := []byte{}
	for i := byte(1); len(outside) == 0; i++ {
		x := append([]byte{0x80}, append(make([]byte, 46), i)...)
		if _, err := bls.PublicKeyFromBytes(x); err != nil && !strings.Contains(err.Error(), "unmarshal") {
			outside = x
		}
	}
	uncompressed := make([]byte, 96)
	signature := base(bls.AggregateSignatures(signatures).Marshal())
	lists := map[string][]string{
		"all": keys, "one": keys[:1], "two": keys[:2], "twice": {keys[0], keys[0]}, "none": {}, "negated": {keys[0], base(negated)}, "and negated": {keys[0], keys[1], base(negated)},
		"infinity": {base(infinity)}, "outside": {base(outside)}, "short": {base(first[:47])}, "long": {base(append(first, 0))}, "zeros": {base(make([]byte, 48))}, "uncompressed": {base(uncompressed)}, "empty": {""}, "no base64": {"*"}, "in lines": {keys[0][:10] + "\n" + keys[0][10:]},
	}
	names := []string{"all", "one", "two", "twice", "none", "negated", "and negated", "infinity", "outside", "short", "long", "zeros", "uncompressed", "empty", "no base64", "in lines"}
	verify := func(keys, signature, message any) string {
		text, err := json.Marshal(map[string]any{"custom": map[string]any{"aggregate_verify": map[string]any{"public_keys": keys, "signature": signature, "message": message}}})
		require.NoError(t, err)
		return string(text)
	}
	for _, name := range names {
		text, err := json.Marshal(lists[name])
		require.NoError(t, err)
		ask(name, `{"custom":{"aggregate":{"public_keys":`+string(text)+`}}}`)
		ask(name, verify(lists[name], signature, base(message[:])))
	}
	ask("of one", verify(keys[:1], base(signatures[0].Marshal()), base(message[:])))
	endless := base(append([]byte{0xc0}, make([]byte, 95)...))
	for _, signature := range []any{"", nil, 1, "*", base(first), base(make([]byte, 96)), endless, base(signatures[1].Marshal()), base(append(signatures[0].Marshal(), 0)), base(make([]byte, 192))} {
		ask("signature", verify(keys, signature, base(message[:])))
	}
	ask("infinity", verify([]string{keys[0], base(negated)}, endless, base(message[:])))
	for _, message := range []any{"", nil, 1, "*", base(message[:31]), base(make([]byte, 33)), base(make([]byte, 32)), strings.TrimSuffix(base(message[:]), "="), "CQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAB="} {
		ask("message", verify(keys, signature, message))
	}
	one := `{"public_keys":["` + keys[0] + `"]}`
	for _, query := range []string{
		"{}", "[]", "1", `"a"`, `{"other":{}}`, `{"aggregate":null}`, `{"aggregate":[]}`, `{"aggregate":1}`, `{"aggregate":{}}`, `{"aggregate":{"public_keys":null}}`, `{"aggregate":{"public_keys":[null]}}`, `{"aggregate":{"public_keys":"a"}}`, `{"aggregate":{"public_keys":[1]}}`,
		`{"aggregate":` + one + `,"aggregate_verify":{}}`, `{"aggregate":` + one + `,"aggregate_verify":1}`, `{"aggregate":` + one + `,"aggregate_verify":{"message":1}}`, `{"aggregate":` + one + `,"other":1}`, `{"aggregate_verify":null}`, `{"aggregate_verify":{}}`,
		`{"Aggregate":` + one + `}`, `{"aggregate":{"PUBLIC_KEYS":["` + keys[0] + `"]}}`, `{"aggregate":{"public_\u212aeys":["` + keys[0] + `"]}}`, `{"aggregate":` + one + `,"aggregate":null}`, `{"aggregate":` + one + `,"aggregate":{}}`, `{"aggregate":` + one + `,"aggregate":{"public_keys":[]}}`, `{"aggregate":` + one + `,"aggregate":{"public_keys":[null]}}`, `{"aggregate":` + one + `,"aggregate":{"public_keys":[""]}}`,
		`{"aggregate":{"public_keys":[` + strings.ReplaceAll(strings.Trim(fmt.Sprint(first), "[]"), " ", ",") + `]}}`, `{"aggregate":{"public_keys":[[]]}}`, `{"aggregate":{"public_keys":[[` + strings.ReplaceAll(strings.Trim(fmt.Sprint(first), "[]"), " ", ",") + `]]}}`, `{"aggregate":{"public_keys":[[256]]}}`,
		`{"aggregate_verify":{"public_keys":["` + keys[0] + `"],"signature":"` + base(signatures[0].Marshal()) + `","message":[9,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0]}}`, `{"aggregate_verify":{"public_keys":["` + keys[0] + `"],"Signature":"` + base(signatures[0].Marshal()) + `","message":"` + base(message[:]) + `"}}`,
	} {
		ask("query", `{"custom":`+query+`}`)
	}
	r.save()
}
