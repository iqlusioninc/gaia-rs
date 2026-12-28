// Command validator is a CometBFT node with the application of `src/toy.rs`, for a
// network of both. Copy it into a directory of a checkout of CometBFT v0.38.27 and build
// it there. `examples/validator.rs` is the other half, with the same arguments, and
// `testdata/mixed.sh` runs both.
package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/binary"
	"flag"
	"fmt"
	"os"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	abci "github.com/cometbft/cometbft/abci/types"
	cfg "github.com/cometbft/cometbft/config"
	"github.com/cometbft/cometbft/crypto/encoding"
	"github.com/cometbft/cometbft/libs/log"
	"github.com/cometbft/cometbft/mempool"
	nm "github.com/cometbft/cometbft/node"
	"github.com/cometbft/cometbft/p2p"
	"github.com/cometbft/cometbft/privval"
	pc "github.com/cometbft/cometbft/proto/tendermint/crypto"
	"github.com/cometbft/cometbft/proxy"
	"github.com/cometbft/cometbft/types"
)

func must[T any](v T, err error) T {
	if err != nil {
		panic(err)
	}
	return v
}

type app struct {
	abci.BaseApplication
	validators   []pc.PublicKey
	faulty       bool
	height, next int64
	seen         atomic.Int64
	txs          [][]byte
	done         sync.Map
	hash         []byte
	nextHash     []byte
}

const refused = "refuse this"

func (a *app) Info(context.Context, *abci.RequestInfo) (*abci.ResponseInfo, error) {
	return &abci.ResponseInfo{LastBlockHeight: a.height, LastBlockAppHash: a.hash}, nil
}

func (a *app) PrepareProposal(_ context.Context, r *abci.RequestPrepareProposal) (*abci.ResponsePrepareProposal, error) {
	if a.faulty && r.Height%3 == 0 {
		return &abci.ResponsePrepareProposal{Txs: [][]byte{[]byte(refused)}}, nil
	}
	txs := [][]byte{[]byte(fmt.Sprintf("tx %d", r.Height))}
	if r.Height%5 == 0 {
		big := make([]byte, 100_000)
		for i := range big {
			big[i] = byte(r.Height % 251)
		}
		txs = append(txs, big)
	}
	return &abci.ResponsePrepareProposal{Txs: append(txs, r.Txs...)}, nil
}

func (a *app) CheckTx(_ context.Context, r *abci.RequestCheckTx) (*abci.ResponseCheckTx, error) {
	words := strings.Split(string(r.Tx), " ")
	if len(words) > 1 && words[0] == "user" {
		last, err := strconv.ParseInt(words[1], 10, 64)
		if _, done := a.done.Load(string(r.Tx)); err == nil && last > a.height && !done {
			return &abci.ResponseCheckTx{GasWanted: 1}, nil
		}
	}
	return &abci.ResponseCheckTx{Code: 1, GasWanted: 1}, nil
}

func (a *app) ProcessProposal(_ context.Context, r *abci.RequestProcessProposal) (*abci.ResponseProcessProposal, error) {
	for _, tx := range r.Txs {
		if string(tx) == refused {
			return &abci.ResponseProcessProposal{Status: abci.ResponseProcessProposal_REJECT}, nil
		}
	}
	return &abci.ResponseProcessProposal{Status: abci.ResponseProcessProposal_ACCEPT}, nil
}

func (a *app) FinalizeBlock(_ context.Context, r *abci.RequestFinalizeBlock) (*abci.ResponseFinalizeBlock, error) {
	b := append([]byte{}, a.hash...)
	number := func(n int64) { b = binary.BigEndian.AppendUint64(b, uint64(n)) }
	number(r.Height)
	number(r.Time.Unix())
	number(int64(r.Time.Nanosecond()))
	b = append(b, r.Hash...)
	b = append(b, r.ProposerAddress...)
	b = append(b, r.NextValidatorsHash...)
	a.txs = nil
	for _, tx := range r.Txs {
		number(int64(len(tx)))
		b = append(b, tx...)
		if bytes.HasPrefix(tx, []byte("user")) {
			a.txs = append(a.txs, tx)
		}
	}
	number(int64(r.DecidedLastCommit.Round))
	for _, vote := range r.DecidedLastCommit.Votes {
		b = append(b, vote.Validator.Address...)
		number(vote.Validator.Power)
		number(int64(vote.BlockIdFlag))
	}
	number(int64(len(r.Misbehavior)))
	for _, e := range r.Misbehavior {
		b = append(b, e.Validator.Address...)
		number(int64(e.Type))
		number(e.Validator.Power)
		number(e.Height)
		number(e.Time.Unix())
		number(int64(e.Time.Nanosecond()))
		number(e.TotalVotingPower)
		fmt.Printf("evidence %d %X at %d\n", r.Height, e.Validator.Address, e.Height)
	}
	hash := sha256.Sum256(b)
	a.next, a.nextHash = r.Height, hash[:]
	response := &abci.ResponseFinalizeBlock{AppHash: hash[:]}
	for range r.Txs {
		response.TxResults = append(response.TxResults, &abci.ExecTxResult{})
	}
	if r.Height%4 == 0 {
		response.ValidatorUpdates = []abci.ValidatorUpdate{{
			PubKey: a.validators[int(r.Height/4)%len(a.validators)],
			Power:  10 + r.Height%3,
		}}
	}
	return response, nil
}

func (a *app) Commit(context.Context, *abci.RequestCommit) (*abci.ResponseCommit, error) {
	a.height, a.hash = a.next, a.nextHash
	a.seen.Store(a.height)
	for _, tx := range a.txs {
		a.done.Store(string(tx), true)
		fmt.Printf("tx %d %s\n", a.height, tx)
	}
	fmt.Printf("executed %d app_hash=%X\n", a.height, a.hash)
	return &abci.ResponseCommit{}, nil
}

func main() {
	home := flag.String("home", "", "directory with genesis.json and the keys")
	listen := flag.String("listen", "", "tcp://ip:port")
	peers := flag.String("peers", "", "id@host:port, separated by commas")
	seeds := flag.String("seeds", "", "find other nodes, first through these; or `none`")
	faulty := flag.Bool("faulty", false, "propose blocks that others refuse")
	accuse := flag.String("accuse", "", "sign twice with this validator's key file, and report it")
	user := flag.String("user", "", "send transactions with this name")
	level := flag.String("log", "error", "log level")
	flag.Parse()

	c := cfg.DefaultConfig()
	c.SetRoot(*home)
	must(0, os.MkdirAll(*home+"/data", 0o700))
	c.Genesis, c.NodeKey = "genesis.json", "node_key.json"
	c.PrivValidatorKey, c.PrivValidatorState = "priv_validator_key.json", "priv_validator_state.json"
	c.P2P.ListenAddress, c.P2P.PersistentPeers = *listen, *peers
	c.P2P.AllowDuplicateIP, c.P2P.AddrBookStrict, c.P2P.PexReactor = true, false, *seeds != ""
	c.P2P.AddrBook = "addrbook.json"
	if *seeds != "none" {
		c.P2P.Seeds = *seeds
	}
	c.RPC.ListenAddress = ""
	c.TxIndex.Indexer = "null"
	// As in `examples/validator.rs`.
	c.Consensus.TimeoutPropose, c.Consensus.TimeoutProposeDelta = 500*time.Millisecond, 200*time.Millisecond
	c.Consensus.TimeoutPrevote, c.Consensus.TimeoutPrevoteDelta = 200*time.Millisecond, 100*time.Millisecond
	c.Consensus.TimeoutPrecommit, c.Consensus.TimeoutPrecommitDelta = 200*time.Millisecond, 100*time.Millisecond
	c.Consensus.TimeoutCommit = 100 * time.Millisecond

	a := &app{faulty: *faulty}
	genesis := must(types.GenesisDocFromFile(c.GenesisFile()))
	// In the order of a validator set, as the state of the other half has them.
	validators := []*types.Validator{}
	for _, v := range genesis.Validators {
		validators = append(validators, types.NewValidator(v.PubKey, v.Power))
	}
	for _, v := range types.NewValidatorSet(validators).Validators {
		a.validators = append(a.validators, must(encoding.PubKeyToProto(v.PubKey)))
	}
	logger := log.NewFilter(log.NewTMLogger(log.NewSyncWriter(os.Stderr)), must(log.AllowLevel(*level)))
	node := must(nm.NewNode(c, privval.LoadOrGenFilePV(c.PrivValidatorKeyFile(), c.PrivValidatorStateFile()),
		must(p2p.LoadNodeKey(c.NodeKeyFile())), proxy.NewLocalClientCreator(a), nm.DefaultGenesisDocProviderFunc(c),
		cfg.DefaultDBProvider, nm.DefaultMetricsProvider(c.Instrumentation), logger))
	must(0, node.Start())
	if *accuse != "" {
		for a.seen.Load() < 6 {
			time.Sleep(100 * time.Millisecond)
		}
		state := node.EvidencePool().State()
		key := types.NewMockPVWithParams(privval.LoadFilePVEmptyState(*accuse, "").Key.PrivKey, false, false)
		twice := must(types.NewMockDuplicateVoteEvidenceWithValidator(state.LastBlockHeight, state.LastBlockTime, key, state.ChainID))
		evidence := must(types.NewDuplicateVoteEvidence(twice.VoteA, twice.VoteB, state.LastBlockTime, state.LastValidators))
		must(0, node.EvidencePool().AddEvidence(evidence))
		fmt.Println("accused at", state.LastBlockHeight)
	}
	go func() {
		for ; ; time.Sleep(time.Second) {
			fmt.Println("peers", node.Switch().Peers().Size())
		}
	}()
	for i := 0; *user != ""; i++ {
		time.Sleep(20 * time.Millisecond)
		// Every tenth is soon too late, and may never be in a block.
		last := int64(1_000_000)
		if i%10 == 0 {
			last = a.seen.Load() + 1
		}
		tx := fmt.Sprintf("user %d %s-%d-%d", last, *user, os.Getpid(), i)
		code := uint32(1)
		err := node.Mempool().CheckTx([]byte(tx), func(r *abci.ResponseCheckTx) { code = r.Code }, mempool.TxInfo{})
		if err == nil && code == 0 && i%10 != 0 {
			fmt.Println("sent " + tx)
		}
	}
	select {}
}
