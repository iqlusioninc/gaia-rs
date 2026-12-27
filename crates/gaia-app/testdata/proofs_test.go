// Writes proofs.json, which src/ibc/proofs.rs reads: which proofs of what
// another chain stores Gaia accepts, and its errors for the rest. In a checkout
// of Gaia v29.2.1, put this file into a directory of its own below app/ and run
//
//	OUT=<path of proofs.json> go test -run Proofs ./app/<directory>/
//
// CASES is the number of random changes, and SEED makes others.
package clientcode

import (
	"encoding/json"
	"fmt"
	"math/rand"
	"os"
	"regexp"
	"strconv"
	"strings"
	"testing"

	dbm "github.com/cosmos/cosmos-db"
	ics23 "github.com/cosmos/ics23/go"
	"github.com/stretchr/testify/require"

	"cosmossdk.io/log"
	"cosmossdk.io/store/metrics"
	"cosmossdk.io/store/rootmulti"
	storetypes "cosmossdk.io/store/types"

	commitment "github.com/cosmos/ibc-go/v10/modules/core/23-commitment/types"
	commitmentv2 "github.com/cosmos/ibc-go/v10/modules/core/23-commitment/types/v2"
)

type proofCase struct {
	Proof []byte   `json:"proof"`
	Specs [][]byte `json:"specs"`
	Root  []byte   `json:"root"`
	Path  []string `json:"path"`
	// None to prove that there is nothing
	Value []byte `json:"value"`
	Error string `json:"error,omitempty"`
	Panic string `json:"panic,omitempty"`
}

// This error has where the proof is in Go's memory.
var proofAddress = regexp.MustCompile(`got: int at index &.*`)

func TestProofs(t *testing.T) {
	count, seed := 3000, int64(1)
	if n, err := strconv.Atoi(os.Getenv("CASES")); err == nil {
		count = n
	}
	if n, err := strconv.ParseInt(os.Getenv("SEED"), 10, 64); err == nil {
		seed = n
	}
	r := rand.New(rand.NewSource(seed))
	store := rootmulti.NewStore(dbm.NewMemDB(), log.NewNopLogger(), metrics.NewNoOpMetrics())
	keys := map[string]*storetypes.KVStoreKey{}
	for _, name := range []string{"a", "ibc", "x"} {
		keys[name] = storetypes.NewKVStoreKey(name)
		store.MountStoreWithDB(keys[name], storetypes.StoreTypeIAVL, nil)
	}
	require.NoError(t, store.LoadLatestVersion())
	name := func(i int) string { return fmt.Sprintf("key%02d", i) }
	for i := range 20 {
		store.GetKVStore(keys["ibc"]).Set([]byte(name(2*i)), []byte(fmt.Sprintf("value %d", i)))
	}
	store.GetKVStore(keys["a"]).Set([]byte("b"), []byte("c"))
	id := store.Commit()
	prove := func(key string) commitment.MerkleProof {
		res, err := store.Query(&storetypes.RequestQuery{Path: "/ibc/key", Data: []byte(key), Height: id.Version, Prove: true})
		require.NoError(t, err)
		proof, err := commitment.ConvertProofs(res.ProofOps)
		require.NoError(t, err)
		return proof
	}
	cases, kinds := []proofCase{}, map[string]int{}
	add := func(proof commitment.MerkleProof, specs []*ics23.ProofSpec, root []byte, path []string, value []byte) {
		bz, err := proof.Marshal()
		require.NoError(t, err)
		c := proofCase{Proof: bz, Root: root, Path: path, Value: value}
		encoded := []*ics23.ProofSpec{}
		for _, spec := range specs {
			bz, err := spec.Marshal()
			require.NoError(t, err)
			c.Specs = append(c.Specs, bz)
			again := &ics23.ProofSpec{}
			require.NoError(t, again.Unmarshal(bz))
			encoded = append(encoded, again)
		}
		var decoded commitment.MerkleProof
		require.NoError(t, decoded.Unmarshal(bz))
		func() {
			defer func() {
				if caught := recover(); caught != nil {
					c.Panic = fmt.Sprint(caught)
				}
			}()
			key := [][]byte{}
			for _, part := range path {
				key = append(key, []byte(part))
			}
			if value == nil {
				err = decoded.VerifyNonMembership(encoded, commitment.NewMerkleRoot(root), commitmentv2.NewMerklePath(key...))
			} else {
				err = decoded.VerifyMembership(encoded, commitment.NewMerkleRoot(root), commitmentv2.NewMerklePath(key...), value)
			}
			if err != nil {
				c.Error = proofAddress.ReplaceAllString(err.Error(), "got: int at index: invalid proof")
			}
		}()
		kind := c.Error
		if c.Panic != "" {
			kind = "panic: " + c.Panic
		}
		kinds[regexp.MustCompile(`[0-9A-F]{8,}|\d+`).ReplaceAllString(kind, "N")]++
		cases = append(cases, c)
	}

	number := func() int32 {
		return []int32{0, 0, 1, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 32, 33, 40, -1, 1 << 30, 100}[r.Intn(19)]
	}
	text := func(old []byte) []byte {
		switch r.Intn(6) {
		case 0:
			return nil
		case 1:
			return append(append([]byte{}, old...), byte(r.Intn(256)))
		case 2:
			if len(old) > 0 {
				return old[:len(old)-1]
			}
		case 3:
			return append([]byte{byte(r.Intn(3))}, old...)
		case 4:
			return []byte{0}
		}
		changed := append([]byte{}, old...)
		if len(changed) > 0 {
			changed[r.Intn(len(changed))] ^= 1 << r.Intn(8)
		}
		return changed
	}
	existence := func(p *ics23.ExistenceProof) {
		if p == nil {
			return
		}
		if p.Leaf == nil {
			p.Leaf = &ics23.LeafOp{}
		}
		switch r.Intn(13) {
		case 0:
			p.Key = text(p.Key)
		case 1:
			p.Value = text(p.Value)
		case 2:
			p.Leaf = nil
		case 3:
			p.Leaf.Hash = ics23.HashOp(number())
		case 4:
			p.Leaf.PrehashKey = ics23.HashOp(number())
		case 5:
			p.Leaf.PrehashValue = ics23.HashOp(number())
		case 6:
			p.Leaf.Length = ics23.LengthOp(number())
		case 7:
			p.Leaf.Prefix = text(p.Leaf.Prefix)
		case 8:
			p.Path = nil
		case 9:
			if len(p.Path) > 0 {
				for range []int{1, 1, 1, 130}[r.Intn(4)] {
					p.Path = append(p.Path, p.Path[len(p.Path)-1])
				}
			}
		default:
			if len(p.Path) > 0 {
				step := p.Path[r.Intn(len(p.Path))]
				switch r.Intn(3) {
				case 0:
					step.Prefix = text(step.Prefix)
				case 1:
					step.Suffix = text(step.Suffix)
				case 2:
					step.Hash = ics23.HashOp(number())
				}
			}
		}
	}
	absence := func(p *ics23.NonExistenceProof) {
		switch r.Intn(6) {
		case 0:
			p.Left = nil
		case 1:
			p.Right = nil
		case 2:
			p.Left, p.Right = p.Right, p.Left
		case 3:
			existence(p.Left)
		case 4:
			existence(p.Right)
		case 5:
			p.Key = text(p.Key)
		}
	}
	// A proof in a batch, which can be compressed
	batched := func(p *ics23.CommitmentProof) *ics23.CommitmentProof {
		entries := []*ics23.BatchEntry{}
		for range r.Intn(3) {
			entry := &ics23.BatchEntry{}
			if exist := p.GetExist(); exist != nil && r.Intn(6) > 0 {
				entry.Proof = &ics23.BatchEntry_Exist{Exist: exist}
			} else if absent := p.GetNonexist(); absent != nil && r.Intn(6) > 0 {
				entry.Proof = &ics23.BatchEntry_Nonexist{Nonexist: absent}
			}
			entries = append(entries, entry)
		}
		batch := &ics23.CommitmentProof{Proof: &ics23.CommitmentProof_Batch{Batch: &ics23.BatchProof{Entries: entries}}}
		if r.Intn(3) == 0 {
			return batch
		}
		compressed := &ics23.CompressedBatchProof{}
		steps := func(p *ics23.ExistenceProof) *ics23.CompressedExistenceProof {
			if p == nil {
				return nil
			}
			out := &ics23.CompressedExistenceProof{Key: p.Key, Value: p.Value, Leaf: p.Leaf}
			for _, step := range p.Path {
				out.Path = append(out.Path, int32(len(compressed.LookupInners)))
				compressed.LookupInners = append(compressed.LookupInners, step)
			}
			if len(out.Path) > 0 && r.Intn(4) == 0 {
				out.Path[r.Intn(len(out.Path))] = number()
			}
			return out
		}
		for _, entry := range entries {
			packed := &ics23.CompressedBatchEntry{}
			if exist := entry.GetExist(); exist != nil {
				packed.Proof = &ics23.CompressedBatchEntry_Exist{Exist: steps(exist)}
			} else if absent := entry.GetNonexist(); absent != nil {
				packed.Proof = &ics23.CompressedBatchEntry_Nonexist{Nonexist: &ics23.CompressedNonExistenceProof{Key: absent.Key, Left: steps(absent.Left), Right: steps(absent.Right)}}
			}
			compressed.Entries = append(compressed.Entries, packed)
		}
		return &ics23.CommitmentProof{Proof: &ics23.CommitmentProof_Compressed{Compressed: compressed}}
	}
	spec := func(s *ics23.ProofSpec) {
		if s.LeafSpec == nil || s.InnerSpec == nil {
			return
		}
		switch r.Intn(14) {
		case 0:
			s.LeafSpec = nil
		case 1:
			s.InnerSpec = nil
		case 2:
			s.LeafSpec.Prefix = text(s.LeafSpec.Prefix)
		case 3:
			s.LeafSpec.PrehashKey = ics23.HashOp(number())
		case 4:
			s.LeafSpec.Length = ics23.LengthOp(number())
		case 5:
			s.InnerSpec.ChildOrder = [][]int32{nil, {0}, {1, 0}, {0, 1, 2}, {0, 0}, {5, 6}}[r.Intn(6)]
		case 6:
			s.InnerSpec.ChildSize = number()
		case 7:
			s.InnerSpec.MinPrefixLength = number()
		case 8:
			s.InnerSpec.MaxPrefixLength = number()
		case 9:
			s.InnerSpec.EmptyChild = text(s.InnerSpec.EmptyChild)
		case 10:
			s.InnerSpec.Hash = ics23.HashOp(number())
		case 11:
			s.MaxDepth = number()
		case 12:
			s.MinDepth = number()
		case 13:
			s.PrehashKeyBeforeComparison = true
		}
	}
	for i := range count {
		n := r.Intn(42)
		key := name(n)
		proof := prove(key)
		var value []byte
		if n%2 == 0 && n < 40 {
			value = []byte(fmt.Sprintf("value %d", n/2))
		}
		specs := []*ics23.ProofSpec{}
		for _, s := range commitment.GetSDKSpecs() {
			bz, err := s.Marshal()
			require.NoError(t, err)
			again := &ics23.ProofSpec{}
			require.NoError(t, again.Unmarshal(bz))
			specs = append(specs, again)
		}
		root, path := id.Hash, []string{"ibc", key}
		changes := 1 + r.Intn(2)
		if i < 100 {
			changes = 0
		}
		for range changes {
			at := r.Intn(2)
			if at >= len(proof.Proofs) || at >= len(specs) {
				continue
			}
			switch r.Intn(12) {
			case 0, 1, 2, 3:
				if exist := proof.Proofs[at].GetExist(); exist != nil {
					existence(exist)
				} else if absent := proof.Proofs[at].GetNonexist(); absent != nil {
					absence(absent)
				}
			case 4, 5:
				spec(specs[at])
			case 6:
				proof.Proofs[at] = batched(proof.Proofs[at])
			case 7:
				if len(path) == 0 {
					continue
				}
				path[at%len(path)] = []string{"", "a", "ibc", "key01", "key02", "key039", "\xff", "z"}[r.Intn(8)]
			case 8:
				// The other kind of proof
				if value == nil {
					value = [][]byte{{}, []byte("value 1")}[r.Intn(2)]
				} else {
					value = nil
				}
			case 9:
				root = text(root)
			case 10:
				switch r.Intn(6) {
				case 0:
					proof.Proofs = proof.Proofs[:at]
				case 1:
					specs = specs[:at]
				case 2:
					path = path[:at]
				case 3:
					path = append(path, "more")
				case 4:
					proof.Proofs, specs = proof.Proofs[:1], specs[:1]
				case 5:
					proof.Proofs[at] = &ics23.CommitmentProof{}
				}
			case 11:
				// That of another key
				proof.Proofs[at] = prove(name(r.Intn(42))).Proofs[at]
			}
		}
		for i := range path {
			// JSON has only text
			path[i] = strings.ToValidUTF8(path[i], "é")
		}
		add(proof, specs, root, path, value)
	}
	for kind, n := range kinds {
		fmt.Println(n, kind)
	}
	bz, err := json.Marshal(cases)
	require.NoError(t, err)
	require.NoError(t, os.WriteFile(os.Getenv("OUT"), append(bz, '\n'), 0o600))
}
