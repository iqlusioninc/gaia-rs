// Command rpcrecord records what the RPC server of a CometBFT v0.38.27 node answers, for
// the tests of gaia-rpc. Copy it into a directory of a checkout of CometBFT and run it
// there: go run ./rpcrecord | gzip -9n > rpc.json.gz
//
// The node makes some blocks, and then starts again without the key of the only
// validator, so that it stays where it is while it answers.
package main

import (
	"bufio"
	"context"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/gorilla/websocket"

	abci "github.com/cometbft/cometbft/abci/types"
	cfg "github.com/cometbft/cometbft/config"
	"github.com/cometbft/cometbft/crypto/ed25519"
	"github.com/cometbft/cometbft/libs/log"
	nm "github.com/cometbft/cometbft/node"
	"github.com/cometbft/cometbft/p2p"
	"github.com/cometbft/cometbft/privval"
	"github.com/cometbft/cometbft/proxy"
	"github.com/cometbft/cometbft/types"
)

func must[T any](v T, err error) T {
	if err != nil {
		panic(err)
	}
	return v
}

const (
	first = 3
	last  = 14
	host  = "127.0.0.1:28697"
)

type block struct {
	Block    []byte `json:"block"`
	Seen     []byte `json:"seen"`
	Response []byte `json:"response"`
}

// app has all kinds of results and events.
type app struct {
	abci.BaseApplication
	height    int64
	key       types.PrivValidator
	responses map[int64][]byte
}

func hash(height int64) []byte { return []byte(fmt.Sprintf("the app hash of block %07d....", height)) }

func (a *app) Info(context.Context, *abci.RequestInfo) (*abci.ResponseInfo, error) {
	return &abci.ResponseInfo{Data: "App", Version: "1<2", AppVersion: 7, LastBlockHeight: a.height, LastBlockAppHash: hash(a.height)}, nil
}

func (a *app) Query(_ context.Context, r *abci.RequestQuery) (*abci.ResponseQuery, error) {
	if r.Path == "/echo" {
		return &abci.ResponseQuery{Key: r.Data, Value: append([]byte{}, r.Data...), Height: r.Height, Info: fmt.Sprint(r.Prove)}, nil
	}
	return &abci.ResponseQuery{Code: 3, Log: "no <path> " + r.Path, Codespace: "test", Index: 4}, nil
}

func (a *app) CheckTx(_ context.Context, r *abci.RequestCheckTx) (*abci.ResponseCheckTx, error) {
	if strings.HasPrefix(string(r.Tx), "bad") {
		return &abci.ResponseCheckTx{Code: 5, Log: "a \"bad\" one", Codespace: "test", GasUsed: 2}, nil
	}
	return &abci.ResponseCheckTx{Data: []byte("fine"), GasWanted: 7, GasUsed: 3, Info: "ok", Events: []abci.Event{event("check", "a", "1")}}, nil
}

func event(kind string, pairs ...string) abci.Event {
	e := abci.Event{Type: kind}
	for i := 0; i < len(pairs); i += 2 {
		e.Attributes = append(e.Attributes, abci.EventAttribute{Key: pairs[i], Value: pairs[i+1], Index: true})
	}
	return e
}

func (a *app) FinalizeBlock(_ context.Context, r *abci.RequestFinalizeBlock) (*abci.ResponseFinalizeBlock, error) {
	response := &abci.ResponseFinalizeBlock{AppHash: hash(r.Height)}
	response.Events = []abci.Event{event("begin", "height", fmt.Sprint(r.Height), "odd", fmt.Sprint(r.Height%2)), {Type: "empty"}, event("", "no", "kind"), event("part", "", "nokey")}
	response.Events[0].Attributes = append(response.Events[0].Attributes, abci.EventAttribute{Key: "hidden", Value: "x"})
	for i, tx := range r.Txs {
		result := &abci.ExecTxResult{GasWanted: 100, GasUsed: int64(10 * i), Log: "did " + string(tx)}
		result.Events = []abci.Event{event("transfer", "amount", fmt.Sprintf("%duatom", i+5), "sender", "alice"), event("transfer", "amount", "7stake", "sender", "bob's"), event("part", "number", fmt.Sprintf("%d.5", i))}
		if i%3 == 1 {
			result = &abci.ExecTxResult{Code: 9, Codespace: "test", Log: "failed & <done>", Info: "why"}
		} else {
			result.Data = []byte{byte(i), 255}
		}
		response.TxResults = append(response.TxResults, result)
	}
	switch r.Height {
	case 7:
		key := ed25519.GenPrivKeyFromSecret([]byte("another")).PubKey()
		response.ValidatorUpdates = []abci.ValidatorUpdate{types.TM2PB.NewValidatorUpdate(key, 1)}
	case 9:
		params := types.DefaultConsensusParams().ToProto()
		params.Block.MaxGas = 1000
		response.ConsensusParamUpdates = &params
	}
	a.responses[r.Height] = must(response.Marshal())
	a.height = r.Height
	return response, nil
}

func start(home string, a *app, key string) *nm.Node {
	c := cfg.DefaultConfig()
	c.SetRoot(home)
	c.Moniker = "recorded"
	c.PrivValidatorKey, c.PrivValidatorState = "config/"+key+".json", "data/"+key+"-state.json"
	c.P2P.ListenAddress, c.RPC.ListenAddress = "tcp://127.0.0.1:0", "tcp://"+host
	c.P2P.PexReactor = false
	c.Consensus.TimeoutCommit = 50 * time.Millisecond
	c.Consensus.SkipTimeoutCommit = true
	signer := privval.LoadOrGenFilePV(c.PrivValidatorKeyFile(), c.PrivValidatorStateFile())
	if a.key == nil {
		a.key = signer
		public := must(signer.GetPubKey())
		genesis := &types.GenesisDoc{ChainID: "recorded", InitialHeight: first, GenesisTime: time.Unix(1700000000, 0).UTC(),
			ConsensusParams: types.DefaultConsensusParams(),
			Validators:      []types.GenesisValidator{{Address: public.Address(), PubKey: public, Power: 10}}}
		if err := genesis.SaveAs(c.GenesisFile()); err != nil {
			panic(err)
		}
	}
	logger := log.NewFilter(log.NewTMLogger(log.NewSyncWriter(os.Stderr)), log.AllowError())
	node := must(nm.NewNode(c, signer, must(p2p.LoadOrGenNodeKey(c.NodeKeyFile())), proxy.NewLocalClientCreator(a),
		nm.DefaultGenesisDocProviderFunc(c), cfg.DefaultDBProvider, nm.DefaultMetricsProvider(c.Instrumentation), logger))
	if err := node.Start(); err != nil {
		panic(err)
	}
	return node
}

type answer struct {
	Method  string            `json:"method"`
	Path    string            `json:"path"`
	Body    string            `json:"body,omitempty"`
	Form    bool              `json:"form,omitempty"`
	Status  int               `json:"status"`
	Headers map[string]string `json:"headers"`
	Answer  string            `json:"answer"`
}

func ask(method, path, body string, form bool) answer {
	request := must(http.NewRequest(method, "http://"+host+path, strings.NewReader(body)))
	request.Host = "node"
	// The first node keeps answering on old connections.
	request.Close = true
	if form {
		request.Header.Set("Content-Type", "application/x-www-form-urlencoded")
	}
	response := must(http.DefaultClient.Do(request))
	defer response.Body.Close()
	headers := map[string]string{}
	for name := range response.Header {
		if name != "Date" && name != "X-Server-Time" && name != "Content-Length" {
			headers[strings.ToLower(name)] = response.Header.Get(name)
		}
	}
	return answer{method, path, body, form, response.StatusCode, headers, string(must(io.ReadAll(response.Body)))}
}

func call(method, params string) string {
	if params != "" {
		params = `,"params":` + params
	}
	return fmt.Sprintf(`{"jsonrpc":"2.0","id":1,"method":%q%s}`, method, params)
}

func main() {
	home := must(os.MkdirTemp(os.Getenv("TMPDIR"), "rpcrecord"))
	defer os.RemoveAll(home)
	cfg.EnsureRoot(home)
	a := &app{responses: map[int64][]byte{}}
	node := start(home, a, "validator")
	sent := 0
	for node.BlockStore().Height() < last {
		for i := 0; i < 3; i++ {
			ask("GET", fmt.Sprintf("/broadcast_tx_sync?tx=%s", url.QueryEscape(fmt.Sprintf("%q", fmt.Sprintf("tx %d", sent)))), "", false)
			sent++
		}
		time.Sleep(40 * time.Millisecond)
	}
	if err := node.Stop(); err != nil {
		panic(err)
	}
	node.Wait()
	time.Sleep(500 * time.Millisecond)
	// Not all databases are closed.
	again := filepath.Join(home, "again")
	for _, dir := range []string{"config", "data"} {
		if err := os.CopyFS(filepath.Join(again, dir), os.DirFS(filepath.Join(home, dir))); err != nil {
			panic(err)
		}
	}
	node = start(again, a, "nobody")
	time.Sleep(time.Second)

	top := node.BlockStore().Height()
	blocks := []block{}
	hashes := []string{}
	txs := []types.Tx{}
	for height := int64(first); height <= top; height++ {
		loaded := node.BlockStore().LoadBlock(height)
		pb := must(loaded.ToProto())
		seen := node.BlockStore().LoadSeenCommit(height)
		if seen == nil {
			seen = node.BlockStore().LoadBlockCommit(height)
		}
		blocks = append(blocks, block{must(pb.Marshal()), must(seen.ToProto().Marshal()), a.responses[height]})
		hashes = append(hashes, fmt.Sprintf("%x", loaded.Hash()))
		txs = append(txs, loaded.Txs...)
	}

	var answers []answer
	get := func(path string) { answers = append(answers, ask("GET", path, "", false)) }
	post := func(body string) { answers = append(answers, ask("POST", "/", body, false)) }
	requests(top, hashes, txs, get, post)
	for _, method := range []string{"HEAD", "PUT", "DELETE", "OPTIONS", "POST"} {
		answers = append(answers, ask(method, "/header", "", false), ask(method, "/", "", false))
	}
	answers = append(answers, ask("POST", "/header", "height=5", true), ask("POST", "/header?height=6", "height=5", true), ask("POST", "/header", "height=5", false))

	var messages [][2]string
	conn, _, err := websocket.DefaultDialer.Dial("ws://"+host+"/websocket", nil)
	if err != nil {
		panic(err)
	}
	for _, message := range conversation(top) {
		if err := conn.WriteMessage(websocket.TextMessage, []byte(message)); err != nil {
			panic(err)
		}
		if strings.HasPrefix(message, "null") || strings.Contains(message, "health") && !strings.Contains(message, "id") {
			messages = append(messages, [2]string{message, ""})
			continue
		}
		_ = conn.SetReadDeadline(time.Now().Add(5 * time.Second))
		_, reply, err := conn.ReadMessage()
		if err != nil {
			panic(fmt.Errorf("%s: %w", message, err))
		}
		messages = append(messages, [2]string{message, string(reply)})
	}

	out := bufio.NewWriter(os.Stdout)
	encoder := json.NewEncoder(out)
	encoder.SetEscapeHTML(false)
	if err := encoder.Encode(map[string]any{
		"genesis":  json.RawMessage(must(os.ReadFile(filepath.Join(home, "config/genesis.json")))),
		"blocks":   blocks,
		"requests": answers,
		"messages": messages,
	}); err != nil {
		panic(err)
	}
	if err := out.Flush(); err != nil {
		panic(err)
	}
	_ = node.Stop()
	fmt.Fprintln(os.Stderr, len(blocks), "blocks", len(txs), "transactions", len(answers), "requests", len(messages), "messages")
}

func requests(top int64, hashes []string, txs []types.Tx, get, post func(string)) {
	byHeight := []string{"block", "block_results", "commit", "header", "validators", "consensus_params"}
	for _, route := range byHeight {
		for height := int64(first); height <= top; height++ {
			get(fmt.Sprintf("/%s?height=%d", route, height))
		}
		get("/" + route)
		post(call(route, ""))
		post(call(route, "{}"))
		post(call(route, "[]"))
		for _, bad := range []string{"0", "-1", "1", "2", fmt.Sprint(top + 1), fmt.Sprint(top + 2), "99999999999999999999", "abc", `"5"`, `""`, "null", "1.5", " 7", "+5", "0x10"} {
			get("/" + route + "?height=" + url.QueryEscape(bad))
		}
		for _, bad := range []string{"0", "-1", "5", `"6"`, `"99"`, `"x"`, "null", "1.5", "true", "[]", "{}"} {
			post(call(route, `{"height":`+bad+`}`))
			post(call(route, `[`+bad+`]`))
		}
	}
	for _, page := range []string{"", "1", "2", "0", "-1", "x"} {
		for _, size := range []string{"", "1", "1000", "0", "-3"} {
			get(fmt.Sprintf("/validators?height=%d&page=%s&per_page=%s", top, page, size))
		}
	}
	for _, route := range []string{"block_by_hash", "header_by_hash"} {
		for _, hash := range []string{hashes[0], hashes[len(hashes)-1], strings.Repeat("00", 32), ""} {
			get("/" + route + "?hash=0x" + hash)
			get("/" + route + "?hash=" + hash)
			get("/" + route + "?hash=%22" + hash + "%22")
			post(call(route, fmt.Sprintf(`{"hash":%q}`, hash)))
			post(call(route, fmt.Sprintf(`{"hash":%q}`, strings.ToUpper(hash))))
		}
	}
	for _, tx := range txs[:7] {
		hash := base64.StdEncoding.EncodeToString(tx.Hash())
		get(fmt.Sprintf("/tx?hash=0x%x", tx.Hash()))
		get(fmt.Sprintf("/tx?hash=0x%X&prove=true", tx.Hash()))
		post(call("tx", fmt.Sprintf(`{"hash":%q,"prove":true}`, hash)))
		post(call("tx", fmt.Sprintf(`[%q,false]`, hash)))
	}
	for _, query := range []string{"", "?hash=0x00", "?hash=0x", "?hash=zz", "?hash=0xabc", "?hash=%22abc%22", "?hash=0x00&prove=maybe"} {
		get("/tx" + query)
	}
	queries := []string{
		"tx.height=5", "tx.height>5 AND tx.height<9", "tx.height>=5", fmt.Sprintf("tx.hash='%X'", txs[0].Hash()), "tx.hash='00'",
		"transfer.sender='alice'", "transfer.sender='alice' AND tx.height>8", "transfer.amount=7", "transfer.amount CONTAINS 'uatom'", "transfer.sender EXISTS",
		"transfer.amount='7stake' AND transfer.sender='alice'", "part.number>0.5", "part.number=1.5", "part.number<100 AND part.number>=2.5",
		"tm.event='Tx'", "", " ", "x", "a.b=", "a.b='c", "AND", "tx.height=abc", "tx.height='5'", "tx.height=5.5", "q.r=TIME 2013-05-03T14:45:00Z", "q.r=DATE 2013-05-03",
		"a.b='" + strings.Repeat("x", 600) + "'", "block.height=5", "block.height>=12", "block.height<6", "begin.odd='1'", "begin.odd=1 AND block.height>6", "begin.height>10", "begin.hidden EXISTS", "begin.odd EXISTS",
	}
	for _, query := range queries {
		for _, route := range []string{"tx_search", "block_search"} {
			get("/" + route + "?query=" + url.QueryEscape(fmt.Sprintf("\"%s\"", query)))
			post(call(route, fmt.Sprintf(`{"query":%q}`, query)))
			post(call(route, fmt.Sprintf(`{"query":%q,"page":"1","per_page":"3","order_by":"desc"}`, query)))
		}
		post(call("tx_search", fmt.Sprintf(`{"query":%q,"prove":true,"per_page":"2"}`, query)))
	}
	for _, order := range []string{"asc", "desc", "", "up"} {
		for _, page := range []string{"1", "2", "0", "999", ""} {
			get(fmt.Sprintf("/tx_search?query=%%22tx.height>4%%22&per_page=5&page=%s&order_by=%%22%s%%22", page, order))
			get(fmt.Sprintf("/block_search?query=%%22block.height>4%%22&per_page=5&page=%s&order_by=%%22%s%%22", page, order))
		}
	}
	for _, low := range []int64{0, 1, first, top - 5, top, top + 1, -1} {
		for _, high := range []int64{0, 1, first, first + 3, top, top + 9, -1} {
			get(fmt.Sprintf("/blockchain?minHeight=%d&maxHeight=%d", low, high))
			post(call("blockchain", fmt.Sprintf(`{"minHeight":"%d","maxHeight":"%d"}`, low, high)))
		}
	}
	for _, route := range []string{"health", "abci_info", "num_unconfirmed_txs", "unconfirmed_txs"} {
		get("/" + route)
		for _, params := range []string{"", "{}", "[]", `{"x":1}`, "[1]", "[1,2]"} {
			post(call(route, params))
		}
	}
	for _, data := range []string{"", "&data=0x01", "&data=00ff", "&data=zz", "&data=%22abc%22", "&height=5&prove=true", "&height=-1", "&height=x", "&prove=1"} {
		get("/abci_query?path=%22/echo%22" + data)
		get("/abci_query?path=%22/none%22" + data)
	}
	get("/abci_query")
	get("/abci_query?path=/echo")
	get("/abci_query?path=%22%2Fecho%22;x=1")
	get("/abci_query?path=%zz")
	post(call("abci_query", `{"path":"/echo","data":"00FF","height":"3","prove":true}`))
	post(call("abci_query", `{"path":"/echo","data":"zz"}`))
	post(call("abci_query", `{"path":"/echo","height":3,"foo":1}`))
	post(call("abci_query", `["/echo","01","2",false]`))
	for _, tx := range []string{"good", "bad one", ""} {
		get("/check_tx?tx=" + url.QueryEscape(fmt.Sprintf("%q", tx)))
		post(call("check_tx", fmt.Sprintf(`{"tx":%q}`, base64.StdEncoding.EncodeToString([]byte(tx)))))
	}
	// The first of these is still there at the end.
	for _, tx := range []string{"new", "new", "bad new", "bad new", "new 2"} {
		for _, route := range []string{"broadcast_tx_sync", "broadcast_tx_async"} {
			get("/" + route + "?tx=" + url.QueryEscape(fmt.Sprintf("%q", tx+route[13:])))
		}
	}
	get("/broadcast_tx_commit?tx=%22bad%20commit%22")
	get("/broadcast_tx_commit?tx=%22bad%20commit%22")
	get("/broadcast_tx_sync?tx=%22" + strings.Repeat("x", 100) + "%22")
	post(call("broadcast_tx_sync", fmt.Sprintf(`["%s"]`, base64.StdEncoding.EncodeToString(txs[0]))))
	for _, limit := range []string{"0", "1", "-1", "1000", "x"} {
		get("/unconfirmed_txs?limit=" + limit)
	}
	get("/num_unconfirmed_txs")
	get("/block?height=5&height=6")
	get("/block?Height=5")
	for _, path := range []string{"/nope", "/block/", "/block/5", "/BLOCK", "/subscribe?query=x", "/unsubscribe", "/unsubscribe_all", "/dial_seeds", "/unsafe_flush_mempool", "/favicon.ico", "/"} {
		get(path)
	}
	for _, body := range []string{"{}", "[]", "null", "5", `"x"`, "{", "[{}]", "[1]", " ", "not json", `{"method":"health"}`, `{"id":1,"method":"health"}`,
		`{"jsonrpc":"1.0","id":1,"method":"health"}`, `{"jsonrpc":"2.0","id":null,"method":"health"}`, `{"jsonrpc":"2.0","id":"","method":"health"}`,
		`{"jsonrpc":"2.0","id":"a<b>&\u2028é","method":"health"}`, `{"jsonrpc":"2.0","id":1.5,"method":"health"}`, `{"jsonrpc":"2.0","id":-7,"method":"health"}`,
		`{"jsonrpc":"2.0","id":{},"method":"health"}`, `{"jsonrpc":"2.0","id":true,"method":"health"}`,
		`{"jsonrpc":"2.0","id":1,"method":"nope"}`, `{"jsonrpc":"2.0","id":1,"method":""}`, `{"jsonrpc":"2.0","id":1}`, `{"jsonrpc":"2.0","id":1,"method":5}`, `{"jsonrpc":2,"id":1,"method":"health"}`,
		`{"jsonrpc":"2.0","id":1,"method":"subscribe","params":{"query":"x"}}`, `{"jsonrpc":"2.0","id":1,"method":"block","params":"x"}`, `{"jsonrpc":"2.0","id":1,"method":"block","params":5}`,
		`{"jsonrpc":"2.0","id":1,"method":"block","params":null}`, `{"jsonrpc":"2.0","id":1,"method":"health"} trailing`, `{"JSONRPC":"2.0","ID":1,"Method":"health"}`, `{"jsonrpc":"2.0","id":1,"id":2,"method":"health"}`} {
		post(body)
	}
	one, two := call("health", ""), `{"jsonrpc":"2.0","id":"two","method":"header","params":{"height":"5"}}`
	silent := `{"jsonrpc":"2.0","method":"health"}`
	for _, batch := range [][]string{{one}, {two}, {one, two}, {two, two}, {silent}, {silent, silent}, {silent, two}, {two, call("nope", "")}, {two, call("header", "[1]")}, {two, call("header", `["x"]`)}} {
		post("[" + strings.Join(batch, ",") + "]")
	}
	post("[" + strings.Repeat(one+",", 9) + one + "]")
	post("[" + strings.Repeat(one+",", 10) + one + "]")
	for _, evidence := range []string{"null", "{}", `{"type":"x","value":{}}`, `{"type":"tendermint/DuplicateVoteEvidence","value":{}}`, `"x"`, "5"} {
		post(call("broadcast_evidence", `{"evidence":`+evidence+`}`))
	}
	get("/broadcast_evidence")
	get("/broadcast_evidence?evidence=x")
}

func conversation(top int64) []string {
	subscribe := func(query string) string { return call("subscribe", fmt.Sprintf(`{"query":%q}`, query)) }
	return []string{
		call("health", ""), call("health", "{}"), call("header", `{"height":"5"}`), call("header", `["99"]`), call("header", `["x"]`), call("header", ""),
		call("nope", ""), "{", "[]", "5", "null x", `{"jsonrpc":"2.0","method":"health"}`, call("health", "") + " x", `{"jsonrpc":"2.0","id":1.5,"method":"health"}`, `{"jsonrpc":"2.0","id":"x","method":"abci_info"}`,
		subscribe("tm.event='NewBlock'"), subscribe("tm.event='NewBlock'"), subscribe("tm.event = 'NewBlock'"), subscribe(""), subscribe("x"), subscribe("a.b='" + strings.Repeat("x", 600) + "'"),
		subscribe("a.b=1"), subscribe("a.b=2"), subscribe("a.b=3"), subscribe("a.b=4"), subscribe("a.b=5"),
		call("unsubscribe", `{"query":"a.b=2"}`), call("unsubscribe", `{"query":"a.b=2"}`), call("unsubscribe", `{"query":"a.b=9"}`), call("unsubscribe", `{"query":"x"}`), call("unsubscribe", ""),
		subscribe("a.b=6"), call("unsubscribe_all", ""), call("unsubscribe_all", ""), call("unsubscribe_all", `{}`), subscribe("a.b=1"),
		call("tx", `{"hash":"AA=="}`), call("status", "[1]"),
	}
}
