// Writes selections.json, which a test in src/proposal.rs reads: the
// transactions that Gaia puts into a block. In a checkout of Gaia v29.2.1, put
// this file, recorder_test.go and client_code_test.go into a directory of their
// own below app/ and run
//
//	OUT=<path of selections.json> go test -run Selections ./app/<directory>/
package clientcode

import (
	"encoding/json"
	"fmt"
	"math"
	"math/rand"
	"os"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"

	abci "github.com/cometbft/cometbft/abci/types"
	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"
	cmttypes "github.com/cometbft/cometbft/types"

	"github.com/cosmos/cosmos-sdk/baseapp"
	"github.com/cosmos/cosmos-sdk/types/mempool"
	"github.com/cosmos/cosmos-sdk/types/tx"
)

func TestSelections(t *testing.T) {
	type selection struct {
		Name     string `json:"name"`
		Txs      []int  `json:"txs"`
		MaxBytes int64  `json:"max_bytes"`
		MaxGas   int64  `json:"max_gas"`
		Selected []int  `json:"selected"`
	}
	var out struct {
		Txs   [][]byte    `json:"txs"`
		Cases []selection `json:"cases"`
	}
	app, ctx := setup(t)
	random := rand.New(rand.NewSource(1))
	places := map[string]int{}
	add := func(bz []byte) {
		if _, ok := places[string(bz)]; !ok {
			places[string(bz)] = len(out.Txs)
			out.Txs = append(out.Txs, bz)
		}
	}
	marshal := func(memo int, info *tx.AuthInfo) []byte {
		bz, err := (&tx.Tx{Body: &tx.TxBody{Memo: strings.Repeat("m", memo)}, AuthInfo: info, Signatures: [][]byte{}}).Marshal()
		require.NoError(t, err)
		return bz
	}
	gas := func(limit uint64) *tx.AuthInfo { return &tx.AuthInfo{Fee: &tx.Fee{GasLimit: limit}} }
	// The length takes one byte, two or three.
	for i, size := range []int{0, 1, 50, 100, 105, 110, 115, 120, 125, 130, 300, 16360, 16380, 20000} {
		add(marshal(size, gas(uint64(i)*1000)))
		add(marshal(size, gas(uint64(random.Intn(100_000)))))
	}
	add(marshal(3, gas(math.MaxUint64)))
	add(marshal(3, gas(math.MaxInt64)))
	good := len(out.Txs)
	add([]byte("not a transaction"))
	add([]byte{})
	add(marshal(3, &tx.AuthInfo{}))
	add(marshal(3, nil))

	handler := baseapp.NewDefaultProposalHandler(mempool.NoOpMempool{}, app.BaseApp).PrepareProposalHandler()
	one := func(name string, txs []int, maxBytes, maxGas int64) {
		request := &abci.RequestPrepareProposal{MaxTxBytes: maxBytes}
		for _, i := range txs {
			request.Txs = append(request.Txs, out.Txs[i])
		}
		// As BaseApp.PrepareProposal does after an error or a panic
		answer := func() (answer *abci.ResponsePrepareProposal) {
			defer func() {
				if recover() != nil {
					answer = &abci.ResponsePrepareProposal{Txs: request.Txs}
				}
			}()
			params := cmtproto.ConsensusParams{Block: &cmtproto.BlockParams{MaxGas: maxGas}}
			answer, err := handler(ctx.WithConsensusParams(params), request)
			if err != nil {
				return &abci.ResponsePrepareProposal{Txs: request.Txs}
			}
			return answer
		}()
		selected := []int{}
		for _, bz := range answer.Txs {
			selected = append(selected, places[string(bz)])
		}
		out.Cases = append(out.Cases, selection{fmt.Sprintf("%d: %s", len(out.Cases), name), txs, maxBytes, maxGas, selected})
	}
	pick := func(n int) []int {
		txs := []int{}
		for range n {
			txs = append(txs, random.Intn(good))
		}
		return txs
	}
	size := func(txs []int) (total int64) {
		for _, i := range txs {
			total += cmttypes.ComputeProtoSizeForTxs([]cmttypes.Tx{out.Txs[i]})
		}
		return total
	}
	one("none", []int{}, 1000, 1000)
	for range 60 {
		txs := pick(1 + random.Intn(8))
		some := size(txs[:1+random.Intn(len(txs))])
		for _, d := range []int64{-1, 0, 1} {
			one("bytes at a limit", txs, some+d, -1)
		}
		one("gas limit", txs, 1<<20, int64(random.Intn(200_000)))
		one("both", txs, some, int64(random.Intn(200_000)))
		one("no gas limit", txs, 1<<20, 0)
	}
	for bad := good; bad < len(out.Txs); bad++ {
		one("bad first", append([]int{bad}, pick(3)...), 500, -1)
		one("bad last", append(pick(3), bad), 1<<20, -1)
		one("bad after the end", append(pick(3), bad), 1, -1)
		one("bad after enough", []int{0, bad}, size([]int{0}), -1)
	}
	one("gas overflows", []int{good - 2, 2, 3}, 1<<20, -1)
	one("gas overflows below a limit", []int{2, good - 2, 3}, 1<<20, 5000)
	one("gas at the limit", []int{2, 4, 6}, 1<<20, 3000)
	bz, err := json.Marshal(out)
	require.NoError(t, err)
	require.NoError(t, os.WriteFile(os.Getenv("OUT"), bz, 0o644))
	t.Log(len(out.Cases), "cases")
}
