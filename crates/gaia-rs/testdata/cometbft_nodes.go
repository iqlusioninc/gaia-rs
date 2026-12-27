// Tests `gaia-rs serve` with real blocks and two real CometBFT nodes on loopback:
// the source has blocks of the chain and gives them to its peers, and the target
// gets them from it and has gaia-rs execute them. In a module that requires
// github.com/cometbft/cometbft v0.38.27, with a restored state at height H, run
//
//	go run . -home <directory> -rpc <url> -from H -blocks 100
//	gaia-rs serve --state <copy of the state>
//	go run . -home <directory> -rpc <url> -from H -blocks 100 -app tcp://127.0.0.1:26658
//
// The last one exits when it has all blocks. The RPC server must have them, and
// is trusted.
package main

import (
	"context"
	"encoding/hex"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"time"

	abci "github.com/cometbft/cometbft/abci/types"
	cfg "github.com/cometbft/cometbft/config"
	"github.com/cometbft/cometbft/libs/log"
	"github.com/cometbft/cometbft/light"
	nm "github.com/cometbft/cometbft/node"
	"github.com/cometbft/cometbft/p2p"
	"github.com/cometbft/cometbft/privval"
	"github.com/cometbft/cometbft/proxy"
	rpchttp "github.com/cometbft/cometbft/rpc/client/http"
	sm "github.com/cometbft/cometbft/state"
	"github.com/cometbft/cometbft/statesync"
	"github.com/cometbft/cometbft/store"
	"github.com/cometbft/cometbft/types"
)

func must[T any](v T, err error) T {
	check(err)
	return v
}

func check(err error) {
	if err != nil {
		fmt.Fprintln(os.Stderr, "interop:", err)
		os.Exit(1)
	}
}

// done is an app that has executed all blocks of the source.
type done struct {
	abci.BaseApplication
	height int64
	hash   []byte
}

func (d done) Info(context.Context, *abci.RequestInfo) (*abci.ResponseInfo, error) {
	return &abci.ResponseInfo{LastBlockHeight: d.height, LastBlockAppHash: d.hash}, nil
}

func main() {
	home := flag.String("home", "", "directory of the nodes")
	rpc := flag.String("rpc", "", "RPC server of the chain")
	from := flag.Int64("from", 0, "height of the app's state")
	blocks := flag.Int64("blocks", 100, "blocks after it")
	app := flag.String("app", "", "address of the app; without one, runs the source")
	initial := flag.Int64("initial-height", 5200791, "of the chain")
	level := flag.String("log", "error", "log level")
	flag.Parse()
	ctx := context.Background()

	name := "source"
	if *app != "" {
		name = "target"
	}
	c := cfg.DefaultConfig()
	c.SetRoot(filepath.Join(*home, name))
	cfg.EnsureRoot(c.RootDir)
	c.P2P.AllowDuplicateIP, c.P2P.AddrBookStrict, c.P2P.PexReactor = true, false, false
	c.Mempool.Type = cfg.MempoolTypeNop
	c.TxIndex.Indexer = "null"
	ports := map[string][2]int{"source": {28656, 28657}, "target": {28666, 28667}}[name]
	c.P2P.ListenAddress = fmt.Sprintf("tcp://127.0.0.1:%d", ports[0])
	c.RPC.ListenAddress = fmt.Sprintf("tcp://127.0.0.1:%d", ports[1])
	key := must(p2p.LoadOrGenNodeKey(c.NodeKeyFile()))

	client := must(rpchttp.New(*rpc, "/websocket"))
	first := must(client.Commit(ctx, from))
	genesis := &types.GenesisDoc{ChainID: first.ChainID, InitialHeight: *initial, GenesisTime: time.Unix(1576000000, 0), AppHash: []byte{}}
	check(genesis.ValidateAndComplete())
	check(genesis.SaveAs(c.GenesisFile()))
	c.StateSync.RPCServers = []string{*rpc, *rpc}
	c.StateSync.TrustHeight, c.StateSync.TrustHash = *from, hex.EncodeToString(first.Hash())
	c.StateSync.TrustPeriod = 21 * 24 * time.Hour
	logger := log.NewTMLogger(log.NewSyncWriter(os.Stdout))
	filter := must(log.AllowLevel(*level))
	logger = log.NewFilter(logger, filter)

	var creator proxy.ClientCreator
	if name == "target" {
		if _, err := os.Stat(filepath.Join(c.DBDir(), "state.db")); os.IsNotExist(err) {
			check(nm.BootstrapState(ctx, c, cfg.DefaultDBProvider, uint64(*from), nil))
		}
		sourceKey := must(p2p.LoadNodeKey(filepath.Join(*home, "source", "config", "node_key.json")))
		c.P2P.PersistentPeers = string(sourceKey.ID()) + "@127.0.0.1:28656"
		creator = proxy.NewRemoteClientCreator(*app, "socket", true)
	} else {
		last := *from + *blocks
		if _, err := os.Stat(filepath.Join(c.DBDir(), "state.db")); os.IsNotExist(err) {
			options := light.TrustOptions{Period: c.StateSync.TrustPeriod, Height: *from, Hash: first.Hash()}
			provider := must(statesync.NewLightClientStateProvider(ctx, genesis.ChainID, sm.InitStateVersion, *initial, c.StateSync.RPCServers, options, logger))
			state := must(provider.State(ctx, uint64(last)))
			blockDB := must(cfg.DefaultDBProvider(&cfg.DBContext{ID: "blockstore", Config: c}))
			stateDB := must(cfg.DefaultDBProvider(&cfg.DBContext{ID: "state", Config: c}))
			blockStore := store.NewBlockStore(blockDB)
			for height := *from + 1; height <= last; height++ {
				got := must(client.Block(ctx, &height))
				seen := must(client.Commit(ctx, &height))
				parts := must(got.Block.MakePartSet(types.BlockPartSizeBytes))
				if !parts.HasHeader(got.BlockID.PartSetHeader) {
					check(fmt.Errorf("block %d has other parts", height))
				}
				blockStore.SaveBlock(got.Block, parts, seen.Commit)
			}
			check(sm.NewStore(stateDB, sm.StoreOptions{}).Bootstrap(state))
			check(blockStore.Close())
			check(stateDB.Close())
			fmt.Println("saved blocks to", last)
		}
		stateDB := must(cfg.DefaultDBProvider(&cfg.DBContext{ID: "state", Config: c}))
		state := must(sm.NewStore(stateDB, sm.StoreOptions{}).Load())
		check(stateDB.Close())
		creator = proxy.NewLocalClientCreator(done{height: state.LastBlockHeight, hash: state.AppHash})
	}
	signer := privval.LoadOrGenFilePV(c.PrivValidatorKeyFile(), c.PrivValidatorStateFile())
	node := must(nm.NewNode(c, signer, key, creator, nm.DefaultGenesisDocProviderFunc(c), cfg.DefaultDBProvider, nm.DefaultMetricsProvider(c.Instrumentation), logger))
	check(node.Start())
	fmt.Println(name, "runs")
	if name == "source" {
		select {}
	}
	started, before := time.Now(), int64(0)
	for {
		height := node.BlockStore().Height()
		if height != before {
			fmt.Printf("at %d after %s\n", height, time.Since(started).Round(time.Second))
			before = height
		}
		if height >= *from+*blocks {
			time.Sleep(2 * time.Second)
			check(node.Stop())
			return
		}
		time.Sleep(time.Second)
	}
}
