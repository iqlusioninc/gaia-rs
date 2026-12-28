// Writes chains.json.gz, which src/tests.rs reads: what CometBFT v0.38.27 does with
// the blocks of random chains, and which changed blocks it refuses.
// Put this file into evidence/ in a checkout of CometBFT and run
//
//	OUT=<path of chains.json.gz> go test -run TestRecordChains ./evidence/
package evidence_test

import (
	"compress/gzip"
	"context"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"math/rand"
	"os"
	"strings"
	"testing"
	"time"

	dbm "github.com/cometbft/cometbft-db"
	"github.com/cosmos/gogoproto/proto"
	"github.com/stretchr/testify/require"

	abci "github.com/cometbft/cometbft/abci/types"
	"github.com/cometbft/cometbft/crypto"
	"github.com/cometbft/cometbft/crypto/ed25519"
	"github.com/cometbft/cometbft/crypto/merkle"
	"github.com/cometbft/cometbft/evidence"
	cmtjson "github.com/cometbft/cometbft/libs/json"
	"github.com/cometbft/cometbft/libs/log"
	"github.com/cometbft/cometbft/mempool"
	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"
	"github.com/cometbft/cometbft/proxy"
	sm "github.com/cometbft/cometbft/state"
	"github.com/cometbft/cometbft/store"
	"github.com/cometbft/cometbft/types"
)

type recordedCheck struct {
	What  string `json:"what"`
	Block string `json:"block"`
	Error string `json:"error,omitempty"`
}

type recordedEvidence struct {
	Evidence string `json:"evidence"`
	Error    string `json:"error,omitempty"`
}

type recordedBlock struct {
	Conflicts [][2]string        `json:"conflicts,omitempty"`
	Peers     []recordedEvidence `json:"peers,omitempty"`
	Commit    string             `json:"commit"` // For the last block
	Proposer  string             `json:"proposer"`
	Txs       []string           `json:"txs"`      // In the mempool
	Reaped    [2]int64           `json:"reaped"`   // Limits
	Prepare   string             `json:"prepare"`  // Request
	Prepared  []string           `json:"prepared"` // Response
	Created   string             `json:"created,omitempty"`
	Panic     string             `json:"panic,omitempty"`
	Checks    []recordedCheck    `json:"checks"`

	Block    string                       `json:"block"`
	Process  string                       `json:"process"`
	Seen     string                       `json:"seen"`
	Finalize string                       `json:"finalize"`
	Response string                       `json:"response"`
	Retain   int64                        `json:"retain"`
	Error    string                       `json:"error,omitempty"` // Then the chain ends
	State    string                       `json:"state,omitempty"`
	Pending  int                          `json:"pending"`
	Changes  map[string]map[string]string `json:"changes"` // Keys, and hashes of values
}

type recordedChain struct {
	Genesis json.RawMessage  `json:"genesis"`
	State   string           `json:"state"`
	Blocks  []*recordedBlock `json:"blocks"`
}

func b64(m interface{ Marshal() ([]byte, error) }) string {
	bz, err := m.Marshal()
	if err != nil {
		panic(err)
	}
	return base64.StdEncoding.EncodeToString(bz)
}

type pending struct {
	mempool.NopMempool
	c *chain
}

type chain struct {
	abci.BaseApplication
	t      *testing.T
	rng    *rand.Rand
	keys   []crypto.PrivKey
	params types.ConsensusParams
	state  sm.State
	states sm.Store
	blocks *store.BlockStore
	pool   *evidence.Pool
	exec   *sm.BlockExecutor
	dbs    map[string]*dbm.MemDB
	before map[string]map[string]string
	now    *recordedBlock
	commit *types.Commit
	old    []types.Evidence
}

func (c *chain) hash(what string) []byte {
	h := sha256.Sum256([]byte(fmt.Sprint(what, c.rng.Int63())))
	return h[:]
}

// Limits do not matter to a mempool in a test.
func (p *pending) ReapMaxBytesMaxGas(maxBytes, maxGas int64) types.Txs {
	c := p.c
	c.now.Reaped = [2]int64{maxBytes, maxGas}
	var txs types.Txs
	c.now.Txs = nil
	for range c.rng.Intn(5) {
		tx := make([]byte, 1+c.rng.Intn(60))
		c.rng.Read(tx)
		inner := append([]byte{0x0a, byte(len(tx))}, tx...)
		switch c.rng.Intn(12) {
		case 0: // What Celestia takes for a wrapper of tx
			tx = append(inner, "\x1a\x04INDX"...)
		case 1:
			tx = append(inner, "\x1a\x04BLOB"...)
		case 2:
			tx = make([]byte, 70_000)
		case 3:
			tx = nil
		}
		txs = append(txs, tx)
		c.now.Txs = append(c.now.Txs, base64.StdEncoding.EncodeToString(tx))
	}
	return txs
}

func (c *chain) PrepareProposal(_ context.Context, req *abci.RequestPrepareProposal) (*abci.ResponsePrepareProposal, error) {
	c.now.Prepare = b64(req)
	txs := req.Txs
	if len(txs) > 0 && c.rng.Intn(4) == 0 {
		txs = txs[1:]
	}
	if c.rng.Intn(5) == 0 {
		txs = append(txs, []byte("of the application"))
	}
	if req.MaxTxBytes < 40000 && c.rng.Intn(4) == 0 { // All that fits, or one byte more
		left := req.MaxTxBytes - types.ComputeProtoSizeForTxs(types.ToTxs(txs))
		if size := left - 4 + int64(c.rng.Intn(2)); size > 200 {
			txs = append(txs, make([]byte, size))
		}
	}
	c.now.Prepared = nil
	for _, tx := range txs {
		c.now.Prepared = append(c.now.Prepared, base64.StdEncoding.EncodeToString(tx))
	}
	return &abci.ResponsePrepareProposal{Txs: txs}, nil
}

func (c *chain) ProcessProposal(_ context.Context, req *abci.RequestProcessProposal) (*abci.ResponseProcessProposal, error) {
	c.now.Process = b64(req)
	return &abci.ResponseProcessProposal{Status: abci.ResponseProcessProposal_ACCEPT}, nil
}

func (c *chain) events() (events []abci.Event) {
	for range c.rng.Intn(3) {
		events = append(events, abci.Event{Type: "kind", Attributes: []abci.EventAttribute{{Key: "k", Value: fmt.Sprint(c.rng.Intn(9)), Index: c.rng.Intn(2) == 0}}})
	}
	return
}

func (c *chain) FinalizeBlock(_ context.Context, req *abci.RequestFinalizeBlock) (*abci.ResponseFinalizeBlock, error) {
	c.now.Finalize = b64(req)
	res := &abci.ResponseFinalizeBlock{Events: c.events(), AppHash: c.hash("app")}
	if c.rng.Intn(4) == 0 {
		res.AppHash = c.state.AppHash
	}
	for range req.Txs {
		res.TxResults = append(res.TxResults, &abci.ExecTxResult{
			Code: uint32(c.rng.Intn(2)), Data: c.hash("data")[:c.rng.Intn(9)], Log: "log", GasWanted: c.rng.Int63n(99), GasUsed: c.rng.Int63n(99), Events: c.events(), Codespace: "space",
		})
	}
	if len(res.TxResults) > 0 && c.rng.Intn(60) == 0 {
		res.TxResults = res.TxResults[1:]
	}
	if c.rng.Intn(3) == 0 {
		key := c.keys[c.rng.Intn(len(c.keys))].PubKey()
		power := int64(c.rng.Intn(40))
		if c.rng.Intn(40) == 0 {
			power = -1
		}
		if power == 0 && !c.state.NextValidators.HasAddress(key.Address()) && c.rng.Intn(10) > 0 {
			power = 7
		}
		res.ValidatorUpdates = []abci.ValidatorUpdate{abci.Ed25519ValidatorUpdate(key.Bytes(), power)}
	}
	if c.rng.Intn(3) == 0 {
		p := c.state.ConsensusParams
		switch c.rng.Intn(28) {
		case 0:
			p.Block.MaxBytes = types.MaxBlockSizeBytes + 1
		case 1:
			p.Block.MaxBytes, p.Evidence.MaxBytes = -1, types.MaxBlockSizeBytes+1
		case 2, 3, 4:
			p.Block.MaxBytes = -1
		case 5, 6:
			p.Block.MaxBytes = types.MaxBlockSizeBytes
		case 7, 8:
			p.Block.MaxBytes, p.Evidence.MaxBytes = int64(3355+c.rng.Intn(20000)), 1000
		case 9, 10, 11:
			p.Version.App++
		case 12, 13:
			p.Evidence.MaxAgeNumBlocks++
		case 14, 15, 24, 25, 26, 27:
			p.Evidence.MaxBytes = int64(c.rng.Intn(900))
			if len(c.old) > 0 { // Just enough for some evidence, or not
				data := types.EvidenceData{Evidence: types.EvidenceList{c.old[c.rng.Intn(len(c.old))]}}
				p.Evidence.MaxBytes = data.ByteSize() - int64(c.rng.Intn(2))
			}
		case 16:
			p.Block.MaxGas = 5
		}
		updates := p.ToProto()
		res.ConsensusParamUpdates = &updates
	}
	c.now.Response = b64(res)
	return res, nil
}

func (c *chain) Commit(context.Context, *abci.RequestCommit) (*abci.ResponseCommit, error) {
	c.now.Retain = 0
	if c.rng.Intn(3) == 0 {
		c.now.Retain = max(0, c.state.LastBlockHeight+1-int64(c.rng.Intn(4)))
	}
	return &abci.ResponseCommit{RetainHeight: c.now.Retain}, nil
}

func (c *chain) key(address []byte) crypto.PrivKey {
	for _, key := range c.keys {
		if string(key.PubKey().Address()) == string(address) {
			return key
		}
	}
	panic("no key")
}

func (c *chain) vote(vals *types.ValidatorSet, i int, height int64, round int32, id types.BlockID, at time.Time) *types.Vote {
	address, _ := vals.GetByIndex(int32(i))
	v := &types.Vote{Type: cmtproto.PrecommitType, Height: height, Round: round, BlockID: id, Timestamp: at, ValidatorAddress: address, ValidatorIndex: int32(i)}
	sig, err := c.key(address).Sign(types.VoteSignBytes(c.state.ChainID, v.ToProto()))
	require.NoError(c.t, err)
	v.Signature = sig
	return v
}

// A commit by more than 2/3, or by all for no reason.
func (c *chain) sign(vals *types.ValidatorSet, height int64, id types.BlockID, after time.Time) *types.Commit {
	commit := &types.Commit{Height: height, Round: int32(c.rng.Intn(3)), BlockID: id}
	for {
		commit.Signatures = nil
		power := int64(0)
		for i, val := range vals.Validators {
			at := after.Add(time.Duration(1+c.rng.Intn(4)) * time.Second)
			if c.rng.Intn(3) == 0 {
				at = at.Add(time.Duration(c.rng.Int63n(1e9)))
			}
			switch c.rng.Intn(8) {
			case 0:
				commit.Signatures = append(commit.Signatures, types.NewCommitSigAbsent())
			case 1, 2:
				commit.Signatures = append(commit.Signatures, c.vote(vals, i, height, commit.Round, types.BlockID{}, at).CommitSig())
			default:
				commit.Signatures = append(commit.Signatures, c.vote(vals, i, height, commit.Round, id, at).CommitSig())
				power += val.VotingPower
			}
		}
		if power*3 > vals.TotalVotingPower()*2 {
			return fresh(commit)
		}
	}
}

// A copy that has not remembered its hash.
func fresh(commit *types.Commit) *types.Commit {
	return &types.Commit{Height: commit.Height, Round: commit.Round, BlockID: commit.BlockID, Signatures: commit.Signatures}
}

func (c *chain) randomID() types.BlockID {
	return types.BlockID{Hash: c.hash("block"), PartSetHeader: types.PartSetHeader{Total: 1, Hash: c.hash("parts")}}
}

// Two votes for an earlier height or the current one.
func (c *chain) conflict(height int64) (a, b *types.Vote, vals *types.ValidatorSet) {
	vals = c.state.Validators
	if height <= c.state.LastBlockHeight {
		var err error
		if vals, err = c.states.LoadValidators(height); err != nil {
			return nil, nil, nil
		}
	}
	i, round := c.rng.Intn(vals.Size()), int32(c.rng.Intn(2))
	at := c.state.LastBlockTime
	return c.vote(vals, i, height, round, c.randomID(), at), c.vote(vals, i, height, round, c.randomID(), at), vals
}

func (c *chain) someHeight() int64 {
	return max(c.state.InitialHeight, c.state.LastBlockHeight-int64(c.rng.Intn(6)))
}

func (c *chain) someEvidence() types.Evidence {
	if len(c.old) > 0 && c.rng.Intn(3) == 0 {
		return c.old[c.rng.Intn(len(c.old))]
	}
	height := c.someHeight()
	meta := c.blocks.LoadBlockMeta(height)
	if meta == nil {
		return nil
	}
	if c.rng.Intn(4) == 0 {
		return c.attack(height, meta)
	}
	a, b, vals := c.conflict(height)
	if a == nil {
		return nil
	}
	ev, err := types.NewDuplicateVoteEvidence(a, b, meta.Header.Time, vals)
	require.NoError(c.t, err)
	switch c.rng.Intn(10) {
	case 0:
		ev.Timestamp = ev.Timestamp.Add(1)
	case 1:
		ev.ValidatorPower++
	case 2:
		ev.TotalVotingPower++
	case 3:
		ev.VoteB.Signature[3]++
	case 4:
		ev.VoteA.Round++
	}
	c.old = append(c.old, ev)
	return ev
}

// Another block of the same height, signed by enough.
func (c *chain) attack(height int64, meta *types.BlockMeta) types.Evidence {
	vals, err := c.states.LoadValidators(height)
	commit := c.blocks.LoadBlockCommit(height)
	if err != nil || commit == nil {
		return nil
	}
	header := meta.Header
	header.DataHash = c.hash("data")
	if c.rng.Intn(4) == 0 {
		header.AppHash = c.hash("app") // Then the validators are not the same
	}
	id := c.randomID()
	id.Hash = header.Hash()
	conflicting := c.sign(vals, height, id, header.Time)
	if c.rng.Intn(2) == 0 {
		conflicting.Round = commit.Round
		for i, sig := range conflicting.Signatures {
			if sig.BlockIDFlag != types.BlockIDFlagAbsent {
				conflicting.Signatures[i] = c.vote(vals, i, height, commit.Round, sig.BlockID(id), sig.Timestamp).CommitSig()
			}
		}
	}
	ev := &types.LightClientAttackEvidence{
		ConflictingBlock: &types.LightBlock{SignedHeader: &types.SignedHeader{Header: &header, Commit: conflicting}, ValidatorSet: vals},
		CommonHeight:     height, TotalVotingPower: vals.TotalVotingPower(), Timestamp: meta.Header.Time,
	}
	ev.ByzantineValidators = ev.GetByzantineValidators(vals, &types.SignedHeader{Header: &meta.Header, Commit: commit})
	if c.rng.Intn(6) == 0 && len(ev.ByzantineValidators) > 0 {
		ev.ByzantineValidators = ev.ByzantineValidators[1:]
	}
	pb, err := types.EvidenceToProto(ev)
	require.NoError(c.t, err)
	sent, err := types.EvidenceFromProto(pb)
	if err != nil {
		return nil
	}
	c.old = append(c.old, sent)
	return sent
}

func attempt(f func() error) (text string) {
	defer func() {
		if r := recover(); r != nil {
			text = fmt.Sprint("panic: ", r)
		}
	}()
	if err := f(); err != nil {
		return err.Error()
	}
	return ""
}

// What a proposer may send instead. All hashes in the header are right unless they
// are what is changed.
func (c *chain) change(good *types.Block) (string, *types.Block) {
	pb, err := good.ToProto()
	require.NoError(c.t, err)
	block, err := types.BlockFromProto(pb)
	require.NoError(c.t, err)
	h := &block.Header
	first := h.Height == c.state.InitialHeight
	remake := func(commit *types.Commit, evidence []types.Evidence) *types.Block {
		b, err := c.state.MakeBlock(h.Height, block.Txs, commit, evidence, h.ProposerAddress)
		require.NoError(c.t, err)
		return b
	}
	what := c.rng.Intn(27)
	switch what {
	case 0:
		h.Version.App++
	case 1:
		h.Version.Block++
	case 2:
		h.ChainID += "x"
	case 3:
		h.Height++
	case 4:
		h.LastBlockID = c.randomID()
	case 5:
		h.AppHash = c.hash("")
	case 6:
		h.ConsensusHash = c.hash("")
	case 7:
		h.LastResultsHash = c.hash("")
	case 8:
		h.ValidatorsHash = c.hash("")
	case 9:
		h.NextValidatorsHash = c.hash("")
	case 10:
		h.ProposerAddress = c.keys[c.rng.Intn(len(c.keys))].PubKey().Address()
	case 11:
		h.ProposerAddress = h.ProposerAddress[1:]
	case 12:
		h.Time = h.Time.Add(time.Duration(c.rng.Intn(3)-1) * time.Second)
	case 13:
		h.DataHash = c.hash("")
	case 14:
		h.EvidenceHash = c.hash("")
	case 15:
		h.LastCommitHash = c.hash("")
	case 16, 17, 18, 19: // Another commit, with the new or old median time
		if first {
			return "", nil
		}
		block = remake(c.sign(c.state.LastValidators, h.Height-1, c.state.LastBlockID, c.state.LastBlockTime), nil)
		if what > 17 {
			block.Time, err = sm.MedianTimeLegacy(block.LastCommit, c.state.LastValidators)
			require.NoError(c.t, err)
		}
	case 20: // Too late
		if first {
			return "", nil
		}
		block = remake(c.sign(c.state.LastValidators, h.Height-1, c.state.LastBlockID, time.Date(2200, 1, 1, 0, 0, 0, 0, time.UTC)), nil)
	case 21: // Too early
		if first {
			return "", nil
		}
		block = remake(c.sign(c.state.LastValidators, h.Height-1, c.state.LastBlockID, c.state.LastBlockTime.Add(-time.Hour)), nil)
	case 22: // A wrong commit
		commit := block.LastCommit
		if first {
			commit = c.sign(c.state.Validators, h.Height-1, c.randomID(), h.Time)
		} else {
			i := c.rng.Intn(len(commit.Signatures))
			switch c.rng.Intn(5) {
			case 0:
				commit.Signatures = commit.Signatures[1:]
			case 1:
				commit.Signatures[i] = types.NewCommitSigAbsent()
			case 2:
				commit.Round++
			case 3:
				commit.Signatures[i].Timestamp = commit.Signatures[i].Timestamp.Add(1)
			case 4:
				if len(commit.Signatures[i].ValidatorAddress) > 0 {
					commit.Signatures[i].ValidatorAddress = c.state.LastValidators.Validators[0].Address
				}
			}
		}
		block.LastCommit = fresh(commit)
		h.LastCommitHash = block.LastCommit.Hash()
		if !first {
			if at, err := sm.MedianTime(block.LastCommit, c.state.LastValidators); err == nil {
				h.Time = at
			}
		}
	default: // Evidence
		var evs []types.Evidence
		for range 1 + c.rng.Intn(2) {
			if ev := c.someEvidence(); ev != nil {
				evs = append(evs, ev)
			}
		}
		if len(evs) == 0 {
			return "", nil
		}
		if c.rng.Intn(5) == 0 {
			evs = append(evs, evs[0])
		}
		block = remake(block.LastCommit, evs)
	}
	return fmt.Sprint(what), block
}

func (c *chain) check(what string, block *types.Block) bool {
	pb, err := block.ToProto()
	if err != nil {
		return false
	}
	bz, err := pb.Marshal()
	require.NoError(c.t, err)
	text := attempt(func() error {
		var again cmtproto.Block
		if err := proto.Unmarshal(bz, &again); err != nil {
			return err
		}
		block, err := types.BlockFromProto(&again)
		if err != nil {
			return err
		}
		return c.exec.ValidateBlock(c.state, block)
	})
	c.now.Checks = append(c.now.Checks, recordedCheck{what, base64.StdEncoding.EncodeToString(bz), text})
	return text == ""
}

func (c *chain) changes() map[string]map[string]string {
	all := map[string]map[string]string{}
	for name, db := range c.dbs {
		now, changed := map[string]string{}, map[string]string{}
		it, err := db.Iterator(nil, nil)
		require.NoError(c.t, err)
		for ; it.Valid(); it.Next() {
			key, sum := hex.EncodeToString(it.Key()), sha256.Sum256(it.Value())
			now[key] = hex.EncodeToString(sum[:6])
			if c.before[name][key] != now[key] {
				changed[key] = now[key]
			}
		}
		it.Close()
		for key := range c.before[name] {
			if now[key] == "" {
				changed[key] = ""
			}
		}
		c.before[name], all[name] = now, changed
	}
	return all
}

func (c *chain) next() bool {
	c.now = &recordedBlock{Commit: b64(c.commit.ToProto())}
	height := c.state.LastBlockHeight + 1
	if c.state.LastBlockHeight == 0 {
		height = c.state.InitialHeight
	}
	for range c.rng.Intn(3) {
		a, b, _ := c.conflict(height - int64(c.rng.Intn(3)))
		if a != nil && a.Height >= c.state.InitialHeight {
			c.pool.ReportConflictingVotes(a, b)
			c.now.Conflicts = append(c.now.Conflicts, [2]string{b64(a.ToProto()), b64(b.ToProto())})
		}
	}
	for range c.rng.Intn(3) {
		if ev := c.someEvidence(); ev != nil {
			pb, err := types.EvidenceToProto(ev)
			require.NoError(c.t, err)
			ev, err = types.EvidenceFromProto(pb) // Not the same: empty lists are not nil
			require.NoError(c.t, err)
			c.now.Peers = append(c.now.Peers, recordedEvidence{b64(pb), attempt(func() error { return c.pool.AddEvidence(ev) })})
		}
	}

	proposer := c.state.Validators.Validators[c.rng.Intn(c.state.Validators.Size())].Address
	c.now.Proposer = hex.EncodeToString(proposer)
	var block *types.Block
	c.now.Panic = attempt(func() (err error) {
		block, err = c.exec.CreateProposalBlock(context.Background(), height, c.state, c.commit.WrappedExtendedCommit(), proposer)
		return
	})
	var err error
	if block != nil {
		pb, err := block.ToProto()
		require.NoError(c.t, err)
		c.now.Created = b64(pb)
	}
	// CometBFT proposes an attack that just expired, and then refuses the block.
	if block == nil || !c.check("good", block) {
		block, err = c.state.MakeBlock(height, nil, c.commit, nil, proposer)
		require.NoError(c.t, err)
		require.True(c.t, c.check("empty", block))
	}
	good := block
	for range 9 {
		what, changed := c.change(good)
		if changed != nil && c.check(what, changed) && c.rng.Intn(3) == 0 {
			block = changed
		}
	}

	parts, err := block.MakePartSet(types.BlockPartSizeBytes)
	require.NoError(c.t, err)
	id := types.BlockID{Hash: block.Hash(), PartSetHeader: parts.Header()}
	ok, err := c.exec.ProcessProposal(block, c.state)
	require.NoError(c.t, err)
	require.True(c.t, ok)
	seen := c.sign(c.state.Validators, height, id, block.Time)
	pb, err := block.ToProto()
	require.NoError(c.t, err)
	c.now.Block, c.now.Seen = b64(pb), b64(seen.ToProto())
	c.blocks.SaveBlock(block, parts, seen)
	var state sm.State
	c.now.Error = attempt(func() (err error) {
		state, err = c.exec.ApplyVerifiedBlock(c.state, id, block)
		return
	})
	c.now.Pending = int(c.pool.Size())
	c.now.Changes = c.changes()
	if c.now.Error != "" {
		return false
	}
	c.old = append(c.old, block.Evidence.Evidence...)
	c.state, c.commit = state, seen
	statePB, err := state.ToProto()
	require.NoError(c.t, err)
	c.now.State = b64(statePB)
	return true
}

func record(t *testing.T, seed int64) *recordedChain {
	c := &chain{t: t, rng: rand.New(rand.NewSource(seed)), before: map[string]map[string]string{}, dbs: map[string]*dbm.MemDB{}}
	for i := range 9 {
		c.keys = append(c.keys, ed25519.GenPrivKeyFromSecret([]byte(fmt.Sprint(seed, i))))
	}
	params := types.DefaultConsensusParams()
	params.Evidence.MaxAgeNumBlocks = int64(1 + c.rng.Intn(4))
	params.Evidence.MaxAgeDuration = time.Duration(1+c.rng.Intn(12)) * time.Second
	params.Evidence.MaxBytes = int64(500 + c.rng.Intn(6000))
	if c.rng.Intn(2) == 0 { // About the size of one
		params.Evidence.MaxBytes = int64(780 + c.rng.Intn(12))
	}
	if c.rng.Intn(3) == 0 {
		params.Block.MaxBytes = int64(20000 + c.rng.Intn(10000))
	}
	params.Version.App = uint64(c.rng.Intn(3))
	doc := &types.GenesisDoc{
		GenesisTime: time.Date(2023, 5, 6, 7, 8, 9, c.rng.Intn(1e9), time.UTC), ChainID: fmt.Sprint("chain-", seed),
		InitialHeight: 1, ConsensusParams: params, AppHash: c.hash("genesis"),
	}
	if c.rng.Intn(4) == 0 {
		doc.InitialHeight = 1 + int64(c.rng.Intn(9))
	}
	for _, key := range c.keys[:1+c.rng.Intn(6)] {
		doc.Validators = append(doc.Validators, types.GenesisValidator{PubKey: key.PubKey(), Power: 1 + int64(c.rng.Intn(30))})
	}
	require.NoError(t, doc.ValidateAndComplete())
	state, err := sm.MakeGenesisState(doc)
	require.NoError(t, err)
	// As Handshaker.ReplayBlocks does if InitChain changes nothing.
	state.Version.Consensus.App = params.Version.App
	state.LastResultsHash = merkle.HashFromByteSlices(nil)

	for _, name := range []string{"blocks", "states", "evidence"} {
		c.dbs[name] = dbm.NewMemDB()
	}
	c.state, c.commit = state, &types.Commit{}
	c.states = sm.NewStore(c.dbs["states"], sm.StoreOptions{})
	c.blocks = store.NewBlockStore(c.dbs["blocks"])
	require.NoError(t, c.states.Save(state))
	c.pool, err = evidence.NewPool(c.dbs["evidence"], c.states, c.blocks)
	require.NoError(t, err)
	conns := proxy.NewAppConns(proxy.NewLocalClientCreator(c), proxy.NopMetrics())
	require.NoError(t, conns.Start())
	defer conns.Stop() //nolint:errcheck
	c.exec = sm.NewBlockExecutor(c.states, log.NewNopLogger(), conns.Consensus(), &pending{c: c}, c.pool, c.blocks, sm.BlockExecutorWithBlockTimeTolerance(time.Minute))

	genesis, err := cmtjson.Marshal(doc)
	require.NoError(t, err)
	pb, err := state.ToProto()
	require.NoError(t, err)
	run := &recordedChain{Genesis: genesis, State: b64(pb)}
	c.changes()
	for more := true; more && len(run.Blocks) < 10; {
		more = c.next()
		run.Blocks = append(run.Blocks, c.now)
	}
	return run
}

func TestRecordChains(t *testing.T) {
	first, count := 1, 14
	if s := os.Getenv("SEEDS"); s != "" {
		_, err := fmt.Sscanf(s, "%d+%d", &first, &count)
		require.NoError(t, err)
	}
	seen := map[string]int{}
	var runs []*recordedChain
	for seed := first; seed < first+count; seed++ {
		run := record(t, int64(seed))
		runs = append(runs, run)
		note := func(kind, text string) {
			if text == "" {
				text = "valid"
			}
			seen[kind+": "+strings.Map(func(r rune) rune {
				if strings.ContainsRune("0123456789", r) {
					return -1
				}
				return r
			}, text[:min(60, len(text))])]++
		}
		for _, b := range run.Blocks {
			seen["blocks"]++
			seen["conflicts"] += len(b.Conflicts)
			for _, check := range b.Checks {
				note("check", check.Error)
			}
			for _, ev := range b.Peers {
				note("peer", ev.Error)
			}
			if b.Panic != "" {
				note("create", b.Panic)
			}
			if b.Error != "" {
				note("apply", b.Error)
			}
			if b.Retain > 0 {
				seen["retain"]++
			}
		}
	}
	summary, _ := json.MarshalIndent(seen, "", " ")
	fmt.Println(string(summary))
	bz, err := json.Marshal(runs)
	require.NoError(t, err)
	file, err := os.Create(os.Getenv("OUT"))
	require.NoError(t, err)
	w, _ := gzip.NewWriterLevel(file, gzip.BestCompression)
	_, err = w.Write(bz)
	require.NoError(t, err)
	require.NoError(t, w.Close())
	require.NoError(t, file.Close())
}
