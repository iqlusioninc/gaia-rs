// Command mempool records what CometBFT's mempool does with random transactions, small
// limits and blocks, for `src/mempool_tests.rs`. Copy it into a directory of a checkout of
// CometBFT v0.38.27, and run it there: go run ./mempool | gzip -9n > mempool.json.gz
package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math/rand"
	"os"

	abcicli "github.com/cometbft/cometbft/abci/client"
	abci "github.com/cometbft/cometbft/abci/types"
	cfg "github.com/cometbft/cometbft/config"
	"github.com/cometbft/cometbft/mempool"
	"github.com/cometbft/cometbft/proxy"
	"github.com/cometbft/cometbft/types"
)

// The bytes of a transaction are the height at which it becomes invalid, its gas limit,
// and what is added to that when it is checked again.
type app struct {
	abci.BaseApplication
	height int64
}

func (a *app) CheckTx(_ context.Context, r *abci.RequestCheckTx) (*abci.ResponseCheckTx, error) {
	gas := int64(int8(r.Tx[1]))
	if r.Type == abci.CheckTxType_Recheck {
		gas += int64(int8(r.Tx[2]))
	}
	response := &abci.ResponseCheckTx{GasWanted: gas}
	if a.height >= int64(r.Tx[0]) {
		response.Code = 7
	}
	return response, nil
}

type operation struct {
	Kind string `json:"kind"`
	// Of a transaction that is checked.
	Tx int `json:"tx"`
	// Of a block, with the codes of its transactions.
	Txs   []int    `json:"txs"`
	Codes []uint32 `json:"codes"`
	// New limits after a block, or those for the next one.
	MaxBytes int64 `json:"max_bytes"`
	MaxGas   int64 `json:"max_gas"`

	Result string `json:"result"`
	Next   []int  `json:"next"`
	// Those in the mempool afterwards.
	All  []int `json:"all"`
	News bool  `json:"news"`
}

type history struct {
	// size, max_txs_bytes, max_tx_bytes and cache_size.
	Limits     [4]int      `json:"limits"`
	Txs        [][]byte    `json:"txs"`
	Operations []operation `json:"operations"`
}

func check(m *mempool.CListMempool, tx []byte) string {
	code := uint32(0)
	err := m.CheckTx(tx, func(r *abci.ResponseCheckTx) { code = r.Code }, mempool.TxInfo{})
	var large mempool.ErrTxTooLarge
	var pre mempool.ErrPreCheck
	var full mempool.ErrMempoolIsFull
	switch {
	case err == nil:
		return fmt.Sprintf("code %d", code)
	case errors.As(err, &large), errors.As(err, &pre):
		return "too large"
	case errors.As(err, &full):
		return "full"
	case errors.Is(err, mempool.ErrTxInCache):
		return "known"
	}
	panic(err)
}

func record(r *rand.Rand) history {
	h := history{Limits: [4]int{1 + r.Intn(7), 20 + r.Intn(80), 8 + r.Intn(24), r.Intn(8)}}
	index := map[string]int{}
	for i := 0; i < 12; i++ {
		tx := make([]byte, 3+r.Intn(20))
		r.Read(tx)
		tx[0], tx[1], tx[2] = byte(r.Intn(12)), byte(r.Intn(24)-2), byte(r.Intn(9)-4)
		if _, exists := index[string(tx)]; exists {
			continue
		}
		index[string(tx)] = len(h.Txs)
		h.Txs = append(h.Txs, tx)
	}
	indices := func(txs types.Txs) []int {
		list := []int{}
		for _, tx := range txs {
			list = append(list, index[string(tx)])
		}
		return list
	}
	limits := func() (int64, int64) {
		maxGas := int64(5 + r.Intn(30))
		if r.Intn(4) == 0 {
			maxGas = -1
		}
		return int64(10 + r.Intn(40)), maxGas
	}

	c := cfg.DefaultMempoolConfig()
	c.Size, c.MaxTxsBytes, c.MaxTxBytes, c.CacheSize = h.Limits[0], int64(h.Limits[1]), h.Limits[2], h.Limits[3]
	a := &app{}
	client := abcicli.NewLocalClient(nil, a)
	m := mempool.NewCListMempool(c, proxy.NewAppConnMempool(client, proxy.NopMetrics()), 0)
	m.EnableTxsAvailable()
	for i := 0; i < 40; i++ {
		var o operation
		switch n := r.Intn(10); {
		case i == 0 || n == 0:
			o.Kind = "block"
			o.MaxBytes, o.MaxGas = limits()
			txs, results := types.Txs{}, []*abci.ExecTxResult{}
			for _, j := range r.Perm(len(h.Txs))[:r.Intn(5)] {
				code := uint32(r.Intn(4) / 3)
				o.Txs, o.Codes = append(o.Txs, j), append(o.Codes, code)
				txs, results = append(txs, h.Txs[j]), append(results, &abci.ExecTxResult{Code: code})
			}
			a.height++
			m.Lock()
			err := m.Update(a.height, txs, results, mempool.PreCheckMaxBytes(o.MaxBytes), mempool.PostCheckMaxGas(o.MaxGas))
			m.Unlock()
			if err != nil {
				panic(err)
			}
		case n == 1:
			o.Kind = "propose"
			o.MaxBytes, o.MaxGas = limits()
			if r.Intn(4) == 0 {
				o.MaxBytes = -1
			}
			o.Next = indices(m.ReapMaxBytesMaxGas(o.MaxBytes, o.MaxGas))
		default:
			o.Kind, o.Tx = "check", r.Intn(len(h.Txs))
			o.Result = check(m, h.Txs[o.Tx])
		}
		o.All = indices(m.ReapMaxTxs(-1))
		select {
		case <-m.TxsAvailable():
			o.News = true
		default:
		}
		h.Operations = append(h.Operations, o)
	}
	return h
}

func main() {
	r := rand.New(rand.NewSource(1))
	histories := []history{}
	for i := 0; i < 400; i++ {
		histories = append(histories, record(r))
	}
	if err := json.NewEncoder(os.Stdout).Encode(histories); err != nil {
		panic(err)
	}
}
