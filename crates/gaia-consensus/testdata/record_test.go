// Writes rounds.json.gz and restarts.json.gz, which src/tests.rs reads: what the consensus state of
// CometBFT v0.38.27 does with random messages and timeouts, many of them wrong.
// In a checkout of CometBFT, let types/time.Now return *Fixed if that is set
// ("var Fixed *time.Time"), put this file into consensus/ and run
//
//	OUT=<path of rounds.json.gz> go test -run TestRecordRounds ./consensus/
//	OUT=<path of restarts.json.gz> go test -run TestRecordRestarts ./consensus/
package consensus

import (
	"bytes"
	"compress/gzip"
	"context"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math/rand"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	dbm "github.com/cometbft/cometbft-db"
	"github.com/cosmos/gogoproto/proto"
	"github.com/stretchr/testify/require"

	abci "github.com/cometbft/cometbft/abci/types"
	cfg "github.com/cometbft/cometbft/config"
	cstypes "github.com/cometbft/cometbft/consensus/types"
	"github.com/cometbft/cometbft/crypto"
	"github.com/cometbft/cometbft/crypto/ed25519"
	"github.com/cometbft/cometbft/libs/log"
	cmtquery "github.com/cometbft/cometbft/libs/pubsub/query"
	"github.com/cometbft/cometbft/p2p"
	"github.com/cometbft/cometbft/privval"
	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"
	sm "github.com/cometbft/cometbft/state"
	"github.com/cometbft/cometbft/types"
	cmttime "github.com/cometbft/cometbft/types/time"
)

type recordedTimeout struct {
	Duration int64  `json:"duration"`
	Height   int64  `json:"height"`
	Round    int32  `json:"round"`
	Step     uint32 `json:"step"`
}

type recordedMajority struct {
	Round int32  `json:"round"`
	Type  int32  `json:"type"`
	Block string `json:"block"` // A CanonicalBlockID's message: BlockID
}

type recordedChain struct {
	Height         int64  `json:"height"`
	Validators     string `json:"validators"`
	LastValidators string `json:"last_validators"`
	Params         string `json:"params"`
}

type recordedStep struct {
	Now      [2]int64          `json:"now"`
	Refuse   bool              `json:"refuse,omitempty"` // The signer refuses to sign
	Message  *int              `json:"message,omitempty"`
	Peer     string            `json:"peer,omitempty"`
	Timeout  *recordedTimeout  `json:"timeout,omitempty"`
	Majority *recordedMajority `json:"majority,omitempty"`
	Txs      bool              `json:"txs,omitempty"`
	Proof    bool              `json:"proof,omitempty"` // needProofBlock, before

	// Results
	Added   bool           `json:"added,omitempty"`
	Error   string         `json:"error,omitempty"`
	Panic   string         `json:"panic,omitempty"`
	Trace   []string       `json:"trace,omitempty"`
	Events  []string       `json:"events,omitempty"`
	Sent    []int          `json:"sent,omitempty"`
	Created string         `json:"created,omitempty"` // The block that the node made
	Chain   *recordedChain `json:"chain,omitempty"`   // After a commit
	State   string         `json:"state"`
}

type recordedRun struct {
	Name     string          `json:"name"`
	Config   map[string]any  `json:"config"`
	Key      string          `json:"key"` // Seed of the node's key
	Initial  int64           `json:"initial"`
	Chain    recordedChain   `json:"chain"`
	Now      [2]int64        `json:"now"`
	Messages []string        `json:"messages"`
	Invalid  []string        `json:"invalid"` // Hashes of blocks that ValidateBlock refuses
	Steps    []*recordedStep `json:"steps"`
}

func b64(m proto.Message) string {
	bz, err := proto.Marshal(m)
	if err != nil {
		panic(err)
	}
	return base64.StdEncoding.EncodeToString(bz)
}

func at(t time.Time) [2]int64 { return [2]int64{t.Unix(), int64(t.Nanosecond())} }

// An application whose validators change, and that refuses some blocks.
type recordedApp struct {
	abci.BaseApplication
	r *rounds
}

func (a *recordedApp) PrepareProposal(_ context.Context, req *abci.RequestPrepareProposal) (*abci.ResponsePrepareProposal, error) {
	a.r.note("create")
	a.r.created, a.r.unsigned = append(a.r.created, -1), true
	return &abci.ResponsePrepareProposal{Txs: a.r.txs(req.Height)}, nil
}

func (a *recordedApp) ProcessProposal(_ context.Context, req *abci.RequestProcessProposal) (*abci.ResponseProcessProposal, error) {
	a.r.note("process")
	for _, tx := range req.Txs {
		if bytes.HasPrefix(tx, []byte("bad")) {
			return &abci.ResponseProcessProposal{Status: abci.ResponseProcessProposal_REJECT}, nil
		}
	}
	return &abci.ResponseProcessProposal{Status: abci.ResponseProcessProposal_ACCEPT}, nil
}

func (a *recordedApp) FinalizeBlock(_ context.Context, req *abci.RequestFinalizeBlock) (*abci.ResponseFinalizeBlock, error) {
	a.r.note("apply")
	res := &abci.ResponseFinalizeBlock{AppHash: []byte(fmt.Sprintf("app hash %d", req.Height/3))}
	for _, tx := range req.Txs {
		res.TxResults = append(res.TxResults, &abci.ExecTxResult{})
		var i int
		var power int64
		if n, _ := fmt.Sscanf(string(tx), "power %d %d", &i, &power); n == 2 {
			res.ValidatorUpdates = []abci.ValidatorUpdate{abci.Ed25519ValidatorUpdate(a.r.keys[i].PubKey().Bytes(), power)}
		}
	}
	return res, nil
}

type recordedStore struct {
	sm.BlockStore
	r *rounds
}

func (s recordedStore) SaveBlock(block *types.Block, parts *types.PartSet, seen *types.Commit) {
	bz, _ := seen.ToProto().Marshal()
	s.r.note("save %X %X", block.Hash(), crypto.Sha256(bz))
	s.r.point()
	s.BlockStore.SaveBlock(block, parts, seen)
	s.r.point()
}

type recordedWAL struct {
	nilWAL
	r *rounds
}

func (w recordedWAL) Write(m WALMessage) error {
	if _, ok := m.(types.EventDataRoundState); ok {
		w.r.note("step")
	}
	if w.r.wal != nil {
		require.NoError(w.r.t, w.r.wal.Write(m))
		w.r.point()
	}
	return nil
}
func (w recordedWAL) WriteSync(m WALMessage) error {
	if end, ok := m.(EndHeightMessage); ok {
		w.r.note("end %d", end.Height)
	}
	if w.r.wal != nil {
		require.NoError(w.r.t, w.r.wal.WriteSync(m))
		w.r.point()
	}
	return nil
}
func (w recordedWAL) FlushAndSync() error {
	w.r.note("sync")
	if w.r.wal != nil {
		require.NoError(w.r.t, w.r.wal.FlushAndSync())
		w.r.point()
	}
	return nil
}
func (w recordedWAL) SearchForEndHeight(height int64, options *WALSearchOptions) (io.ReadCloser, bool, error) {
	return w.r.wal.SearchForEndHeight(height, options)
}

type recordedTicker struct {
	mockTicker
	r *rounds
}

func (t *recordedTicker) ScheduleTimeout(ti timeoutInfo) {
	t.r.note("schedule %d %d %d %d", ti.Duration, ti.Height, ti.Round, ti.Step)
	t.r.timeouts = append(t.r.timeouts, ti)
}
func (t *recordedTicker) SetLogger(log.Logger) {}

func (r *rounds) ReportConflictingVotes(a, b *types.Vote) {
	r.note("conflict %X %X", a.Signature, b.Signature)
}

type recordedSigner struct {
	types.PrivValidator
	r *rounds
}

func (s recordedSigner) SignVote(chain string, v *cmtproto.Vote) error {
	if s.r.refuse {
		return errors.New("refused")
	}
	defer s.r.point()
	return s.PrivValidator.SignVote(chain, v)
}
func (s recordedSigner) SignProposal(chain string, p *cmtproto.Proposal) error {
	if s.r.refuse {
		return errors.New("refused")
	}
	defer s.r.point()
	err := s.PrivValidator.SignProposal(chain, p)
	if err == nil {
		if s.r.unsigned {
			s.r.created[len(s.r.created)-1] = s.r.proposals
		}
		s.r.proposals++
	}
	s.r.unsigned = false
	return err
}

type recordedLogger struct{ r *rounds }

func (l recordedLogger) Debug(string, ...any)   {}
func (l recordedLogger) Info(string, ...any)    {}
func (l recordedLogger) With(...any) log.Logger { return l }
func (l recordedLogger) Error(msg string, kv ...any) {
	if msg == "failed to process message" {
		l.r.step.Error = fmt.Sprint(kv[len(kv)-1])
	}
}

type candidate struct {
	block *types.Block // nil if the parts are not one
	parts *types.PartSet
	id    types.BlockID
}

type rounds struct {
	t          *testing.T
	rng        *rand.Rand
	cs         *State
	keys       []crypto.PrivKey
	me         int
	run        *recordedRun
	step       *recordedStep
	index      map[string]int
	events     types.Subscription
	bus        *types.EventBus
	now        time.Time
	timeouts   []timeoutInfo
	inbox      []Message
	refuse     bool
	pool       []candidate // Blocks of this height
	last       []types.BlockID
	big        int
	chaos      float64
	delays     []time.Duration
	old        []Message
	burst      []func() bool   // What comes next
	claims     []types.BlockID // For precommits of this height
	lastClaims []types.BlockID
	stuck      int

	// To crash
	wal     *BaseWAL
	dir     string
	db      *dbm.MemDB
	config  *cfg.Config
	crashAt int // Points until then
	// Blocks that were made: which proposal of the node has it, or -1
	created   []int
	proposals int
	unsigned  bool
	late      bool // Crash after a precommit of this node
	crash     *crash
}

func (r *rounds) note(format string, args ...any) {
	r.step.Trace = append(r.step.Trace, fmt.Sprintf(format, args...))
}

func (r *rounds) txs(height int64) [][]byte {
	txs := [][]byte{[]byte(fmt.Sprintf("tx %d %d", height, r.rng.Intn(1000)))}
	if r.rng.Intn(4) == 0 {
		txs = append(txs, []byte(fmt.Sprintf("power %d %d", r.rng.Intn(len(r.keys)), 1+r.rng.Intn(9))))
	}
	if r.big > 0 && r.rng.Intn(5) == 0 {
		r.big--
		txs = append(txs, make([]byte, 65_000+r.rng.Intn(80_000)))
	}
	return txs
}

func (r *rounds) message(m Message) int {
	p, err := MsgToProto(m)
	require.NoError(r.t, err)
	s := b64(p.(p2p.Wrapper).Wrap())
	i, ok := r.index[s]
	if !ok {
		i = len(r.run.Messages)
		r.index[s] = i
		r.run.Messages = append(r.run.Messages, s)
	}
	return i
}

func bitsOf(vs *types.VoteSet) string {
	s := ""
	for i := 0; i < vs.Size(); i++ {
		if vs.BitArray().GetIndex(i) {
			s += "x"
		} else {
			s += "_"
		}
	}
	if id, ok := vs.TwoThirdsMajority(); ok {
		s += fmt.Sprintf(":%.6X/%d.%.6X", id.Hash.Bytes(), id.PartSetHeader.Total, id.PartSetHeader.Hash.Bytes())
	}
	return s
}

func chainOf(state sm.State) *recordedChain {
	vals := func(v *types.ValidatorSet) string {
		if v.IsNilOrEmpty() {
			return ""
		}
		p, err := v.ToProto()
		if err != nil {
			panic(err)
		}
		return b64(p)
	}
	params := state.ConsensusParams.ToProto()
	return &recordedChain{state.LastBlockHeight, vals(state.Validators), vals(state.LastValidators), b64(&params)}
}

func (r *rounds) state() string {
	rs := &r.cs.RoundState
	hash := func(b *types.Block) string {
		if b == nil {
			return "-"
		}
		return fmt.Sprintf("%.6X", b.Hash().Bytes())
	}
	header := func(p *types.PartSet) string {
		if p == nil {
			return "-"
		}
		return fmt.Sprintf("%d.%.6X", p.Header().Total, p.Header().Hash.Bytes())
	}
	parts := header(rs.ProposalBlockParts)
	if p := rs.ProposalBlockParts; p != nil {
		parts += ":"
		for i := 0; i < int(p.Total()); i++ {
			if p.BitArray().GetIndex(i) {
				parts += "x"
			} else {
				parts += "_"
			}
		}
	}
	proposal := "-"
	if rs.Proposal != nil {
		proposal = fmt.Sprintf("%.6X", rs.Proposal.Signature)
	}
	last := "-"
	if rs.LastCommit != nil {
		last = bitsOf(rs.LastCommit)
	}
	votes := ""
	for i := int32(0); i < 20; i++ {
		if pv := rs.Votes.Prevotes(i); pv != nil {
			votes += fmt.Sprintf(" %d(%s %s)", i, bitsOf(pv), bitsOf(rs.Votes.Precommits(i)))
		}
	}
	return fmt.Sprintf("%d/%d/%d start %d.%d commit %d.%d proposal %s %s %s locked %d %s %s valid %d %s %s votes%s commit %d %s %t proposer %.6X",
		rs.Height, rs.Round, rs.Step, rs.StartTime.Unix(), rs.StartTime.Nanosecond(), rs.CommitTime.Unix(), rs.CommitTime.Nanosecond(),
		proposal, hash(rs.ProposalBlock), parts,
		rs.LockedRound, hash(rs.LockedBlock), header(rs.LockedBlockParts),
		rs.ValidRound, hash(rs.ValidBlock), header(rs.ValidBlockParts),
		votes, rs.CommitRound, last, rs.TriggeredTimeoutPrecommit, rs.Validators.GetProposer().Address.Bytes())
}

// do runs one input, and records what comes of it. It returns whether the node
// still runs.
func (r *rounds) do(step *recordedStep, f func()) (ok bool) {
	r.now = r.now.Add(r.delays[r.rng.Intn(len(r.delays))] + time.Duration(r.rng.Intn(1_000_000)))
	cmttime.Fixed = &r.now
	step.Now = at(r.now)
	r.refuse = r.rng.Intn(60) == 0
	step.Refuse = r.refuse
	step.Proof = r.cs.needProofBlock(r.cs.Height)
	step.Trace = nil
	r.step = step
	if step.Message == nil && step.Timeout == nil && r.wal != nil {
		return true // This is not logged
	}
	r.run.Steps = append(r.run.Steps, step)
	height := r.cs.Height
	func() {
		defer func() {
			if e := recover(); e != nil {
				step.Panic = fmt.Sprint(e)
			}
		}()
		f()
	}()
	require.NoError(r.t, r.bus.Publish("Sentinel", types.EventDataString("end")))
	for {
		msg := <-r.events.Out()
		if _, end := msg.Data().(types.EventDataString); end {
			break
		}
		name := msg.Events()[types.EventTypeKey][0]
		switch data := msg.Data().(type) {
		case types.EventDataVote:
			name = fmt.Sprintf("Vote %X", data.Vote.Signature)
		case types.EventDataNewBlock, types.EventDataNewBlockHeader, types.EventDataNewBlockEvents, types.EventDataTx, types.EventDataValidatorSetUpdates:
			continue
		}
		step.Events = append(step.Events, name)
	}
	if step.Panic != "" {
		// The deferred functions of Go do more before it stops.
		step.Trace, step.Events = nil, nil
		return false
	}
	for len(r.cs.statsMsgQueue) > 0 {
		<-r.cs.statsMsgQueue
		step.Added = true
	}
	var parts []byte
	proposed := false
	for len(r.cs.internalMsgQueue) > 0 {
		m := (<-r.cs.internalMsgQueue).Msg
		step.Sent = append(step.Sent, r.message(m))
		r.inbox = append(r.inbox, m)
		switch m := m.(type) {
		case *ProposalMessage:
			proposed = true
		case *BlockPartMessage:
			parts = append(parts, m.Part.Bytes...)
		}
	}
	created := false
	for _, note := range step.Trace {
		created = created || note == "create"
	}
	if created && !proposed && !r.refuse {
		r.t.Fatal("a block that was not proposed")
	}
	if created && proposed {
		step.Created = base64.StdEncoding.EncodeToString(parts)
		r.add(parts)
	}
	if r.cs.Height != height {
		step.Chain = chainOf(r.cs.state)
		r.last, r.lastClaims, r.claims, r.burst = nil, r.claims, nil, nil
		for _, c := range r.pool {
			r.last = append(r.last, c.id)
		}
		r.pool, r.timeouts = nil, r.timeouts[len(r.timeouts)-1:]
		r.propose()
		if len(r.lastClaims) > 0 && r.rng.Intn(2) == 0 { // Late votes that conflict
			for _, i := range r.rng.Perm(r.cs.LastValidators.Size())[:1] {
				i, id := int32(i), r.lastClaims[r.rng.Intn(len(r.lastClaims))]
				r.burst = append(r.burst, func() bool {
					return r.deliver(&VoteMessage{r.vote(i, r.cs.LastValidators, r.cs.Height-1, r.cs.LastCommit.GetRound(), cmtproto.PrecommitType, id)}, r.peer())
				})
			}
		}
	}
	step.State = r.state()
	return true
}

// add puts the encoding of a block of this height into the pool.
func (r *rounds) add(bz []byte) candidate {
	c := candidate{parts: types.NewPartSetFromData(bz, types.BlockPartSizeBytes)}
	c.id = types.BlockID{Hash: crypto.Sha256(bz), PartSetHeader: c.parts.Header()}
	var pb cmtproto.Block
	if err := pb.Unmarshal(bz); err == nil {
		if block, err := types.BlockFromProto(&pb); err == nil {
			c.block, c.id.Hash = block, block.Hash()
			if err := r.cs.blockExec.ValidateBlock(r.cs.state, block); err != nil {
				r.run.Invalid = append(r.run.Invalid, fmt.Sprintf("%X", block.Hash()))
			}
		}
	}
	r.pool = append(r.pool, c)
	return c
}

// propose makes blocks of others for this height, good ones first.
func (r *rounds) propose() {
	cs := r.cs
	lastCommit := &types.Commit{}
	if cs.LastCommit != nil {
		lastCommit = cs.LastCommit.MakeExtendedCommit(cs.state.ConsensusParams.ABCI).ToCommit()
	}
	make := func(change func(*types.Block), txs ...string) []byte {
		var list []types.Tx
		for _, tx := range r.txs(cs.Height) {
			list = append(list, tx)
		}
		for _, tx := range txs {
			list = append(list, types.Tx(tx))
		}
		_, val := cs.Validators.GetByIndex(int32(r.rng.Intn(cs.Validators.Size())))
		block, err := cs.state.MakeBlock(cs.Height, list, lastCommit, nil, val.Address)
		require.NoError(r.t, err)
		if change != nil {
			change(block)
		}
		pb, err := block.ToProto()
		require.NoError(r.t, err)
		bz, err := pb.Marshal()
		require.NoError(r.t, err)
		return bz
	}
	r.add(make(nil))
	r.add(make(nil))
	r.add(make(nil, "bad"))
	r.add(make(func(b *types.Block) { b.AppHash = []byte("another") }))
	r.add(make(func(b *types.Block) { b.Time = b.Time.Add(time.Second) }))
	r.add(make(func(b *types.Block) { b.DataHash = crypto.Sha256([]byte("other")) }))
	if r.rng.Intn(3) == 0 {
		r.add([]byte("not a block"))
	}
	// The fields that Celestia added to the data of blocks, which others ignore.
	for _, true_ := range []bool{true, false} {
		var pb cmtproto.Block
		require.NoError(r.t, pb.Unmarshal(make(nil)))
		hash := pb.Header.DataHash
		if !true_ {
			pb.Data.Txs[0] = []byte("another")
		}
		data, err := pb.Data.Marshal()
		require.NoError(r.t, err)
		data = append(append(append(data, 5<<3, 4), 6<<3|2, byte(len(hash))), hash...)
		header, err := pb.Header.Marshal()
		require.NoError(r.t, err)
		evidence, err := pb.Evidence.Marshal()
		require.NoError(r.t, err)
		commit, err := pb.LastCommit.Marshal()
		require.NoError(r.t, err)
		var bz []byte
		for i, field := range [][]byte{header, data, evidence, commit} {
			bz = append(bz, byte((i+1)<<3|2))
			bz = append(bz, proto.EncodeVarint(uint64(len(field)))...)
			bz = append(bz, field...)
		}
		r.add(bz)
	}
}

func (r *rounds) deliver(m Message, peer string) bool {
	if m.ValidateBasic() != nil {
		return true
	}
	// The node must not share memory with this test.
	p, err := MsgToProto(m)
	require.NoError(r.t, err)
	bz, err := proto.Marshal(p)
	require.NoError(r.t, err)
	require.NoError(r.t, proto.Unmarshal(bz, p))
	m, err = MsgFromProto(p)
	require.NoError(r.t, err)
	if peer != "" && r.rng.Intn(5) == 0 {
		r.old = append(r.old, m)
	}
	i := r.message(m)
	mi := msgInfo{m, p2p.ID(peer)}
	return r.do(&recordedStep{Message: &i, Peer: peer}, func() {
		if peer == "" {
			if vote, ok := m.(*VoteMessage); ok && r.late && r.crashAt > 1 && r.crashAt < 90 && vote.Vote.Type == cmtproto.PrecommitType && !vote.Vote.BlockID.IsZero() {
				r.crashAt = 1 // It may be the last one that a commit needs
			}
			_ = r.cs.wal.WriteSync(mi)
		} else {
			_ = r.cs.wal.Write(mi)
		}
		r.cs.handleMsg(mi)
	})
}

func (r *rounds) keyOf(address []byte) crypto.PrivKey {
	for _, k := range r.keys {
		if bytes.Equal(k.PubKey().Address(), address) {
			return k
		}
	}
	panic("no key")
}

func (r *rounds) vote(i int32, vals *types.ValidatorSet, height int64, round int32, kind cmtproto.SignedMsgType, id types.BlockID) *types.Vote {
	_, val := vals.GetByIndex(i)
	v := &types.Vote{
		Type: kind, Height: height, Round: round, BlockID: id, ValidatorIndex: i, ValidatorAddress: val.Address,
		Timestamp: r.now.Add(time.Duration(r.rng.Intn(3000)-1000) * time.Millisecond),
	}
	v.Signature, _ = r.keyOf(val.Address).Sign(types.VoteSignBytes(r.cs.state.ChainID, v.ToProto()))
	return v
}

func (r *rounds) proposal(key crypto.PrivKey, round, pol int32, id types.BlockID) *types.Proposal {
	p := types.NewProposal(r.cs.Height, round, pol, id)
	p.Signature, _ = key.Sign(types.ProposalSignBytes(r.cs.state.ChainID, p.ToProto()))
	return p
}

func (r *rounds) peer() string { return fmt.Sprintf("peer%d", r.rng.Intn(4)) }

func (r *rounds) anyID() types.BlockID {
	switch n := r.rng.Intn(10); {
	case n < 3:
		return types.BlockID{}
	case n == 3:
		return types.BlockID{Hash: crypto.Sha256([]byte("x")), PartSetHeader: types.PartSetHeader{Total: 1 + uint32(r.rng.Intn(3)), Hash: crypto.Sha256([]byte("y"))}}
	case n == 4:
		id := r.pool[r.rng.Intn(len(r.pool))].id
		id.PartSetHeader = r.pool[r.rng.Intn(len(r.pool))].id.PartSetHeader
		return id
	case n < 8:
		return r.pool[r.rng.Intn(2)].id
	default:
		return r.pool[r.rng.Intn(len(r.pool))].id
	}
}

func (r *rounds) kind() cmtproto.SignedMsgType {
	return cmtproto.SignedMsgType(1 + r.rng.Intn(2))
}

func (r *rounds) timeout(ti timeoutInfo) bool {
	step := &recordedStep{Timeout: &recordedTimeout{int64(ti.Duration), ti.Height, ti.Round, uint32(ti.Step)}}
	return r.do(step, func() {
		_ = r.cs.wal.Write(ti)
		r.cs.handleTimeout(ti, r.cs.RoundState)
	})
}

// disturb does something that good peers would not, or not now.
func (r *rounds) disturb() bool {
	cs, rng := r.cs, r.rng
	i := int32(rng.Intn(cs.Validators.Size()))
	round := cs.Round + int32(rng.Intn(4)) - 1
	if round < 0 {
		round = 0
	}
	switch rng.Intn(14) {
	case 0, 1, 2:
		return r.deliver(&VoteMessage{r.vote(i, cs.Validators, cs.Height, round, r.kind(), r.anyID())}, r.peer())
	case 3: // Wrong votes
		v := r.vote(i, cs.Validators, cs.Height, round, r.kind(), r.anyID())
		switch rng.Intn(5) {
		case 0:
			v.Signature[5] ^= 1
		case 1:
			v.ValidatorIndex += 1
		case 2:
			v.ValidatorIndex += 100
		case 3:
			v.Height += 1
		case 4:
			v.Timestamp = v.Timestamp.Add(1)
		}
		return r.deliver(&VoteMessage{v}, r.peer())
	case 4: // Votes for the last block
		if cs.LastCommit == nil || len(r.last) == 0 {
			return true
		}
		i = int32(rng.Intn(cs.LastValidators.Size()))
		id, _ := cs.LastCommit.TwoThirdsMajority()
		if rng.Intn(4) == 0 {
			id = r.last[rng.Intn(len(r.last))]
		} else if len(r.lastClaims) > 0 && rng.Intn(2) == 0 {
			id = r.lastClaims[rng.Intn(len(r.lastClaims))]
		}
		return r.deliver(&VoteMessage{r.vote(i, cs.LastValidators, cs.Height-1, cs.LastCommit.GetRound(), cmtproto.PrecommitType, id)}, r.peer())
	case 5: // Proposals by anyone
		c := r.pool[rng.Intn(len(r.pool))]
		key := r.keyOf(cs.Validators.GetProposer().Address)
		if rng.Intn(3) == 0 {
			key = r.keys[rng.Intn(len(r.keys))]
		}
		pol := int32(rng.Intn(4)) - 1
		if rng.Intn(6) == 0 { // As big as a block can be, or one part more
			key, round, pol = r.keyOf(cs.Validators.GetProposer().Address), cs.Round, -1
			max := cs.state.ConsensusParams.Block.MaxBytes
			if max == -1 {
				max = types.MaxBlockSizeBytes
			}
			c.id.PartSetHeader.Total = uint32((max-1)/int64(types.BlockPartSizeBytes)) + 1 + uint32(rng.Intn(2))
		}
		return r.deliver(&ProposalMessage{r.proposal(key, round, pol, c.id)}, r.peer())
	case 6, 7: // Any part
		c := r.pool[rng.Intn(len(r.pool))]
		part := *c.parts.GetPart(rng.Intn(int(c.parts.Total())))
		if rng.Intn(6) == 0 {
			part.Bytes = append([]byte{1}, part.Bytes[1:]...)
		}
		return r.deliver(&BlockPartMessage{cs.Height + int64(rng.Intn(12)/11), round, &part}, r.peer())
	case 8: // An old timeout
		if len(r.timeouts) == 0 {
			return true
		}
		return r.timeout(r.timeouts[rng.Intn(len(r.timeouts))])
	case 9:
		return r.do(&recordedStep{Txs: true}, func() { r.cs.handleTxsAvailable() })
	case 10, 11: // Claims, which allow conflicting votes
		id, kind, peer := r.anyID(), r.kind(), r.peer()
		if kind == cmtproto.PrecommitType && !id.IsZero() {
			round = cs.Round
			r.claims = append(r.claims, id)
		}
		pb := id.ToProto()
		step := &recordedStep{Peer: peer, Majority: &recordedMajority{round, int32(kind), b64(&pb)}}
		return r.do(step, func() {
			if err := r.cs.Votes.SetPeerMaj23(round, kind, p2p.ID(peer), id); err != nil {
				step.Error = "claim"
			}
		})
	case 12: // Everybody votes for the same, maybe too late or too early
		id, kind := r.anyID(), cmtproto.PrevoteType
		if rng.Intn(4) == 0 {
			kind = cmtproto.PrecommitType
		}
		if round > 0 && rng.Intn(2) == 0 {
			round = int32(rng.Intn(int(round)))
		}
		vals := cs.Validators.Copy()
		for _, i := range rng.Perm(vals.Size()) {
			i := int32(i)
			r.burst = append(r.burst, func() bool {
				return r.deliver(&VoteMessage{r.vote(i, vals, r.cs.Height, round, kind, id)}, r.peer())
			})
		}
		return true
	default:
		if len(r.old) == 0 {
			return true
		}
		return r.deliver(r.old[rng.Intn(len(r.old))], r.peer())
	}
}

// advance does what the other validators would do now.
func (r *rounds) advance() bool {
	cs, rng := r.cs, r.rng
	if len(r.inbox) > 0 && rng.Intn(5) > 0 {
		m := r.inbox[0]
		r.inbox = r.inbox[1:]
		return r.deliver(m, "")
	}
	last := func() bool {
		if len(r.timeouts) == 0 {
			return true
		}
		return r.timeout(r.timeouts[len(r.timeouts)-1])
	}
	if cs.Step == cstypes.RoundStepNewHeight || cs.Step == cstypes.RoundStepNewRound || rng.Intn(25) == 0 {
		return last()
	}
	mine := r.keys[r.me].PubKey().Address()
	proposer := cs.Validators.GetProposer().Address
	if cs.Proposal == nil && !bytes.Equal(proposer, mine) && rng.Intn(3) > 0 {
		c, pol := r.pool[rng.Intn(2)], int32(-1)
		for p := cs.Round - 1; p >= 0; p-- {
			if id, ok := cs.Votes.Prevotes(p).TwoThirdsMajority(); ok && !id.IsZero() {
				for _, other := range r.pool {
					if other.id.Equals(id) {
						c, pol = other, p
					}
				}
				break
			}
		}
		return r.deliver(&ProposalMessage{r.proposal(r.keyOf(proposer), cs.Round, pol, c.id)}, r.peer())
	}
	if p := cs.ProposalBlockParts; p != nil && !p.IsComplete() && rng.Intn(3) > 0 {
		for _, c := range r.pool {
			if !p.HasHeader(c.parts.Header()) {
				continue
			}
			for i := 0; i < int(p.Total()); i++ {
				if p.GetPart(i) == nil {
					return r.deliver(&BlockPartMessage{cs.Height, cs.Round, c.parts.GetPart(i)}, r.peer())
				}
			}
		}
	}
	kind, votes := cmtproto.PrevoteType, cs.Votes.Prevotes(cs.Round)
	target := types.BlockID{}
	if cs.Proposal != nil {
		target = cs.Proposal.BlockID
	}
	if id, ok := votes.TwoThirdsMajority(); ok || votes.HasTwoThirdsAny() && rng.Intn(2) == 0 {
		kind, votes, target = cmtproto.PrecommitType, cs.Votes.Precommits(cs.Round), id
	}
	if rng.Intn(12) == 0 {
		target = types.BlockID{}
	}
	for n := 0; n < 12; n++ {
		i := int32(rng.Intn(cs.Validators.Size()))
		_, val := cs.Validators.GetByIndex(i)
		if votes.GetByIndex(i) == nil && !bytes.Equal(val.Address, mine) {
			return r.deliver(&VoteMessage{r.vote(i, cs.Validators, cs.Height, cs.Round, kind, target)}, r.peer())
		}
	}
	return last()
}

// crash is what is on disk when the node crashes.
type crash struct {
	log    []byte
	signer []byte
	db     *dbm.MemDB
	sure   bool
}

// point is a moment in which the node may crash.
func (r *rounds) point() {
	if r.crashAt--; r.wal == nil || r.crashAt != 0 {
		return
	}
	log, err := os.ReadFile(filepath.Join(r.dir, "wal"))
	require.NoError(r.t, err)
	signer, err := os.ReadFile(filepath.Join(r.dir, "state.json"))
	require.NoError(r.t, err)
	r.crash = &crash{log: log, signer: signer, db: r.db}
	r.crash.db = r.crash.copyDB(r.t)
}

type recordedRestart struct {
	Name    string         `json:"name"`
	Config  map[string]any `json:"config"`
	Key     string         `json:"key"`
	Signer  string         `json:"signer"` // Its state, a JSON file
	Log     []byte         `json:"log"`
	Initial int64          `json:"initial"`
	Chain   *recordedChain `json:"chain"`
	Seen    []string       `json:"seen"` // Commits up to the last height
	Invalid []string       `json:"invalid"`

	Step     *recordedStep `json:"step"`
	Created  []string      `json:"created"`  // Blocks that it made, empty if not signed
	Messages []string      `json:"messages"` // That the node sent
	Repaired bool          `json:"repaired"`
	Refused  string        `json:"refused"`    // Why it does not start
	NoLog    string        `json:"no_log"`     // Why it starts without the log
	NewLog   []byte        `json:"new_log"`    // After the start
	NewSign  string        `json:"new_signer"` // As well
}

func (r *rounds) openWAL() {
	wal, err := NewWAL(filepath.Join(r.dir, "wal"))
	require.NoError(r.t, err)
	wal.SetFlushInterval(time.Hour)
	require.NoError(r.t, wal.Start())
	r.wal = wal
}

func (r *rounds) stopWAL() {
	require.NoError(r.t, r.wal.Stop())
	r.wal.Wait()
}

// restart does what a node does after a crash (Handshake and State.OnStart).
func restart(t *testing.T, seed int64) *recordedRestart {
	dir := t.TempDir()
	before := prepareRun(t, seed, dir)
	if before.big > 0 {
		before.big = 0
	}
	before.crashAt = 1 + before.rng.Intn(130)
	before.late = before.rng.Intn(3) == 0
	before.loop(400)
	before.end()
	before.stopWAL()
	c := before.crash
	if c == nil {
		return nil
	}
	rng := before.rng
	what := ""
	switch rng.Intn(5) {
	case 0:
		n := 1 + rng.Intn(min(300, len(c.log)/2))
		what, c.log = fmt.Sprintf(", %d bytes lost", n), c.log[:len(c.log)-n]
	case 1:
		i := len(c.log) - 1 - rng.Intn(min(900, len(c.log)/2))
		what = fmt.Sprintf(", byte %d wrong", i)
		c.log[i] ^= 4
	}
	now := before.now.Add(time.Duration(rng.Intn(20_000)) * time.Millisecond)
	check := []int64{0, 0, 0, 1, 2}[rng.Intn(5)]
	res := before.recover(before.run.Name+what, c, now, check)
	if res.Refused == "corrupt" {
		// Go repairs the log and replays it again, on top of what it replayed until
		// the damage. This is a node that only sees the repaired log.
		file := filepath.Join(t.TempDir(), "wal")
		require.NoError(t, os.WriteFile(file+".CORRUPTED", c.log, 0o600))
		require.NoError(t, repairWalFile(file+".CORRUPTED", file))
		log := c.log
		repaired, err := os.ReadFile(file)
		require.NoError(t, err)
		c.log = repaired
		res = before.recover(res.Name, c, now, check)
		res.Log, res.Repaired = log, true
	}
	return res
}

func (c *crash) copyDB(t *testing.T) *dbm.MemDB {
	db := dbm.NewMemDB()
	it, err := c.db.Iterator(nil, nil)
	require.NoError(t, err)
	defer it.Close()
	for ; it.Valid(); it.Next() {
		require.NoError(t, db.Set(it.Key(), it.Value()))
	}
	return db
}

func (before *rounds) recover(name string, c *crash, now time.Time, check int64) *recordedRestart {
	t, db := before.t, c.copyDB(before.t)
	r := &rounds{t: t, rng: before.rng, index: map[string]int{}, keys: before.keys, me: before.me, now: now, step: &recordedStep{}}
	r.dir = t.TempDir()
	cmttime.Fixed = &r.now
	require.NoError(t, os.WriteFile(filepath.Join(r.dir, "wal"), c.log, 0o600))
	require.NoError(t, os.WriteFile(filepath.Join(r.dir, "state.json"), c.signer, 0o600))
	key := privval.NewFilePV(r.keys[r.me], filepath.Join(r.dir, "key.json"), "")
	key.Key.Save()
	pv := recordedSigner{privval.LoadFilePV(filepath.Join(r.dir, "key.json"), filepath.Join(r.dir, "state.json")), r}
	state, err := sm.NewStore(db, sm.StoreOptions{}).Load()
	require.NoError(t, err)

	config := *before.config
	consensus := *config.Consensus
	config.Consensus = &consensus
	consensus.DoubleSignCheckHeight = check
	cs := newStateWithConfigAndBlockStore(&config, state, pv, &recordedApp{r: r}, db)
	if height := cs.blockStore.Height(); height > state.LastBlockHeight {
		name += ", block not applied"
		meta := cs.blockStore.LoadBlockMeta(height)
		state, err = cs.blockExec.ApplyBlock(state, meta.BlockID, cs.blockStore.LoadBlock(height))
		require.NoError(t, err)
		require.NoError(t, cs.eventBus.Stop())
		cs = newStateWithConfigAndBlockStore(&config, state, pv, &recordedApp{r: r}, db)
	}
	res := &recordedRestart{
		Name: name, Config: before.run.Config, Key: before.run.Key, Signer: string(c.signer), Log: c.log,
		Initial: before.run.Initial, Chain: chainOf(state), Invalid: before.run.Invalid, Seen: []string{},
	}
	res.Config["double_sign_check_height"] = consensus.DoubleSignCheckHeight
	for h := max(before.run.Initial, state.LastBlockHeight-3); h <= state.LastBlockHeight; h++ {
		res.Seen = append(res.Seen, b64(cs.blockStore.LoadSeenCommit(h).ToProto()))
	}
	r.run = &recordedRun{}
	r.cs, r.bus = cs, cs.eventBus
	cs.Logger = recordedLogger{r}
	cs.blockStore = recordedStore{cs.blockStore, r}
	cs.evpool = r
	cs.timeoutTicker = &recordedTicker{r: r}
	r.openWAL()
	cs.wal = recordedWAL{r: r}
	r.events, err = r.bus.Subscribe(context.Background(), "recorder", cmtquery.All, 50_000)
	require.NoError(t, err)

	step := &recordedStep{Now: at(r.now), Proof: cs.needProofBlock(cs.Height)}
	r.step = step
	func() {
		defer func() {
			if e := recover(); e != nil {
				step.Panic = fmt.Sprint(e)
			}
		}()
		if err := cs.catchupReplay(cs.Height); IsDataCorruptionError(err) {
			res.Refused = "corrupt"
			return
		} else if err != nil {
			res.NoLog = err.Error()
		}
		if err := cs.checkDoubleSigningRisk(cs.Height); err != nil {
			res.Refused = err.Error()
			return
		}
		cs.scheduleRound0(&cs.RoundState)
	}()
	for len(cs.statsMsgQueue) > 0 {
		<-cs.statsMsgQueue
	}
	var blocks [][]byte // Of the proposals that the node sent
	for len(cs.internalMsgQueue) > 0 {
		m := (<-cs.internalMsgQueue).Msg
		step.Sent = append(step.Sent, r.message(m))
		switch m := m.(type) {
		case *ProposalMessage:
			blocks = append(blocks, nil)
		case *BlockPartMessage:
			blocks[len(blocks)-1] = append(blocks[len(blocks)-1], m.Part.Bytes...)
		}
	}
	res.Created = []string{}
	for _, i := range r.created {
		block := ""
		if i >= 0 {
			block = base64.StdEncoding.EncodeToString(blocks[i])
		}
		res.Created = append(res.Created, block)
	}
	if cs.state.LastBlockHeight != state.LastBlockHeight {
		step.Chain = chainOf(cs.state)
	}
	if step.Panic == "" {
		step.State = r.state()
	}
	r.stopWAL()
	res.NewLog, err = os.ReadFile(filepath.Join(r.dir, "wal"))
	require.NoError(t, err)
	signer, err := os.ReadFile(filepath.Join(r.dir, "state.json"))
	require.NoError(t, err)
	res.Step, res.Messages, res.NewSign = step, r.run.Messages, string(signer)
	require.NoError(t, r.bus.Stop())
	return res
}

func TestRecordRestarts(t *testing.T) {
	defer func() { cmttime.Fixed = nil }()
	first, count := seeds(t, 1, 70)
	var all []*recordedRestart
	seen := map[string]int{}
	var chosen []int
	for seed := first; seed < first+count; seed++ {
		chosen = append(chosen, seed)
	}
	if os.Getenv("SEEDS") == "" {
		// A proposal that is signed again (3), a nil precommit in the last commit, and
		// up to 3 bytes of an entry at the end of the log (2).
		chosen = append(chosen, 20014, 20187, 30210, 40067, 20212, 40470)
	}
	for _, seed := range chosen {
		res := restart(t, int64(seed))
		if res == nil {
			continue
		}
		all = append(all, res)
		seen["restarts"]++
		for name, is := range map[string]bool{
			"repaired": res.Repaired, "commit in replay": res.Step.Chain != nil, "sent": len(res.Step.Sent) > 0,
			"no log: " + res.NoLog[:min(28, len(res.NoLog))]: res.NoLog != "", "refused: " + res.Refused: res.Refused != "",
			"panic": res.Step.Panic != "", "not applied": strings.HasSuffix(res.Name, "applied"), "signed": res.NewSign != res.Signer,
		} {
			if is {
				seen[name]++
			}
		}
	}
	save(t, all, seen)
}

func seeds(t *testing.T, first, count int) (int, int) {
	if s := os.Getenv("SEEDS"); s != "" {
		_, err := fmt.Sscanf(s, "%d+%d", &first, &count)
		require.NoError(t, err)
	}
	return first, count
}

func save(t *testing.T, all any, seen map[string]int) {
	summary, _ := json.MarshalIndent(seen, "", " ")
	fmt.Println(string(summary))
	bz, err := json.Marshal(all)
	require.NoError(t, err)
	file, err := os.Create(os.Getenv("OUT"))
	require.NoError(t, err)
	w, _ := gzip.NewWriterLevel(file, gzip.BestCompression)
	_, err = w.Write(bz)
	require.NoError(t, err)
	require.NoError(t, w.Close())
	require.NoError(t, file.Close())
}

func recordRun(t *testing.T, seed int64) *recordedRun {
	r := prepareRun(t, seed, "")
	r.loop(260)
	r.end()
	return r.run
}

// prepareRun starts a node. In a directory, it has a log and a signer there.
func prepareRun(t *testing.T, seed int64, dir string) *rounds {
	rng := rand.New(rand.NewSource(seed))
	n := []int{1, 2, 3, 4, 4, 4, 5, 7}[rng.Intn(8)]
	r := &rounds{t: t, rng: rng, index: map[string]int{}, me: rng.Intn(n + 1), step: &recordedStep{}, now: time.Unix(1_700_000_000+seed, rng.Int63n(1e9)).UTC()}
	r.chaos = []float64{0.01, 0.1, 0.1, 0.3, 0.3, 0.7}[rng.Intn(6)]
	r.delays = [][]time.Duration{{0}, {0, 100 * time.Millisecond}, {time.Millisecond, 2 * time.Second}}[rng.Intn(3)]
	if seed%9 == 0 {
		r.big = 2
	}
	cmttime.Fixed = &r.now
	doc := &types.GenesisDoc{GenesisTime: r.now, InitialHeight: 1, ChainID: "gaia-test", ConsensusParams: types.DefaultConsensusParams()}
	if rng.Intn(3) == 0 {
		doc.InitialHeight = 5_200_791
	}
	doc.ConsensusParams.Block.MaxBytes = []int64{200_000, -1, 22_020_096}[rng.Intn(3)]
	doc.ConsensusParams.Evidence.MaxBytes = 100_000
	same := rng.Intn(2) == 0
	for i := 0; i <= n; i++ { // The last one has no votes at first
		key := ed25519.GenPrivKeyFromSecret([]byte(fmt.Sprint("key", i)))
		r.keys = append(r.keys, key)
		if i < n {
			power := int64(10)
			if !same {
				power = 1 + rng.Int63n(10)
			}
			doc.Validators = append(doc.Validators, types.GenesisValidator{PubKey: key.PubKey(), Power: power})
		}
	}
	genesis, err := sm.MakeGenesisState(doc)
	require.NoError(t, err)

	config := cfg.TestConfig()
	c := cfg.DefaultConsensusConfig()
	c.SkipTimeoutCommit = rng.Intn(3) == 0
	c.CreateEmptyBlocks = rng.Intn(4) > 0
	if rng.Intn(4) == 0 {
		c.CreateEmptyBlocksInterval = 7 * time.Second
	}
	config.Consensus = c
	r.run = &recordedRun{
		Name: fmt.Sprintf("seed %d, %d validators, %.2f disturbed", seed, n, r.chaos),
		Config: map[string]any{
			"skip_commit": c.SkipTimeoutCommit, "create_empty_blocks": c.CreateEmptyBlocks, "interval": int64(c.CreateEmptyBlocksInterval),
		},
		Key:     hex.EncodeToString(r.keys[r.me].Bytes()[:32]),
		Initial: doc.InitialHeight,
		Chain:   *chainOf(genesis),
		Now:     at(r.now),
		Invalid: []string{},
	}
	pv := recordedSigner{types.NewMockPVWithParams(r.keys[r.me], false, false), r}
	r.config, r.db = config, dbm.NewMemDB()
	if dir != "" {
		r.dir = dir
		file := privval.NewFilePV(r.keys[r.me], filepath.Join(dir, "key.json"), filepath.Join(dir, "state.json"))
		file.Save()
		pv.PrivValidator = file
	}
	cs := newStateWithConfigAndBlockStore(config, genesis, pv, &recordedApp{r: r}, r.db)
	r.cs, r.bus = cs, cs.eventBus
	cs.Logger = recordedLogger{r}
	cs.blockStore = recordedStore{cs.blockStore, r}
	cs.wal = recordedWAL{r: r}
	if dir != "" {
		r.openWAL()
	}
	cs.evpool = r
	cs.timeoutTicker = &recordedTicker{r: r}
	r.events, err = r.bus.Subscribe(context.Background(), "recorder", cmtquery.All, 5000)
	require.NoError(t, err)
	r.propose()
	r.timeouts = []timeoutInfo{{c.TimeoutCommit, cs.Height, 0, cstypes.RoundStepNewHeight}}
	return r
}

// loop runs so many steps, unless the node halts or crashes.
func (r *rounds) loop(steps int) {
	rng := r.rng
	for len(r.run.Steps) < steps && r.crash == nil {
		ok := false
		if len(r.burst) > 0 && rng.Intn(4) > 0 {
			next := r.burst[0]
			r.burst = r.burst[1:]
			ok = next()
		} else if rng.Float64() < r.chaos {
			ok = r.disturb()
		} else {
			ok = r.advance()
		}
		if !ok {
			break
		}
		if r.stuck++; r.stuck > 5000 {
			break
		}
	}
}

func (r *rounds) end() {
	require.NoError(r.t, r.bus.UnsubscribeAll(context.Background(), "recorder"))
	require.NoError(r.t, r.bus.Stop())
}

func TestRecordRounds(t *testing.T) {
	defer func() { cmttime.Fixed = nil }()
	first, count := seeds(t, 1, 40)
	var runs []*recordedRun
	seen := map[string]int{}
	for seed := first; seed < first+count; seed++ {
		run := recordRun(t, int64(seed))
		runs = append(runs, run)
		for _, step := range run.Steps {
			seen["steps"]++
			if step.Chain != nil {
				seen["commits"]++
			}
			for _, note := range step.Trace {
				seen[strings.Fields(note)[0]]++
			}
			for _, e := range step.Events {
				seen[strings.Fields(e)[0]]++
			}
			if step.Error != "" {
				seen["error: "+strings.Split(step.Error, " (")[0][:min(38, len(step.Error))]]++
			}
			if step.Panic != "" {
				seen["PANIC: "+step.Panic[:min(60, len(step.Panic))]]++
			}
		}
	}
	save(t, runs, seen)
}
