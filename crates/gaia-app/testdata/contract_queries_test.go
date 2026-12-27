// Writes contract_queries.json, which a test in src/wasm/request.rs repeats: how
// Gaia answers the queries of contracts. In a checkout of Gaia v29.2.1, put this
// file, recorder_test.go, limits_test.go, contract_responses_test.go and
// client_code_test.go into a directory of their own below app/ and run
//
//	OUT=<path of contract_queries.json> go test -run Asks ./app/<directory>/
//
// MIXED is the number of random queries, and SEED makes others.
package clientcode

import (
	"bytes"
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"fmt"
	"math/rand"
	"regexp"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/cosmos/gogoproto/proto"
	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/encoding/protowire"

	"cosmossdk.io/math"

	wasmtypes "github.com/CosmWasm/wasmd/x/wasm/types"

	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	bank "github.com/cosmos/cosmos-sdk/x/bank/types"
	govv1 "github.com/cosmos/cosmos-sdk/x/gov/types/v1"
	staking "github.com/cosmos/cosmos-sdk/x/staking/types"

	channel "github.com/cosmos/ibc-go/v10/modules/core/04-channel/types"

	factory "github.com/cosmos/tokenfactory/x/tokenfactory/types"
)

// asker assembles a contract that makes the query that it is executed with, or
// migrated if the entry point is "migrate", and stores the answer. As
// "ibc_source_callback" it stores its message instead. It can also make a query
// that it has itself.
func asker(entry string, query ...string) []byte {
	const i = 0x7f
	kind := func(parameters int, results int) []byte {
		return join([]byte{0x60}, sized(bytes.Repeat([]byte{i}, parameters)), sized(bytes.Repeat([]byte{i}, results)))
	}
	host := func(name string, kind byte) []byte {
		return join(sized([]byte("env")), sized([]byte(name)), []byte{0, kind})
	}
	body := func(code ...[]byte) []byte {
		return sized(join([]byte{1, 1, i}, join(code...), []byte{0x0b}))
	}
	// As in Contract
	allocate := sized(join([]byte{1, 1, i, 0x23, 0, 0x21, 1},
		[]byte{0x20, 1, 0x20, 1}, i32(12), []byte{0x6a, 0x36, 2, 0},
		[]byte{0x20, 1, 0x20, 0, 0x36, 2, 4},
		[]byte{0x20, 1, 0x20, 0, 0x6a}, i32(12), []byte{0x6a, 0x24, 0},
		[]byte{0x20, 1, 0x0b}))
	export := func(name string, function byte) []byte { return append(sized([]byte(name)), 0, function) }
	texts := new(Code)
	fine := texts.region(`{"ok":{"messages":[],"attributes":[],"events":[],"data":null}}`)
	answer, key := texts.region(`{"ok":"eyJhIjoxfQ=="}`), texts.region("answer")
	kindOfEntry, message := byte(4), byte(2)
	if entry == "migrate" {
		kindOfEntry, message = 3, 1
	}
	work := []byte{0x20, message, 0x10, 1, 0x10, 0}
	if len(query) > 0 {
		work = append(texts.region(query[0]), 0x10, 1, 0x10, 0)
	}
	if entry == "ibc_source_callback" {
		kindOfEntry, message = 3, 1
		work = []byte{0x20, message, 0x10, 0}
	}
	return join([]byte("\x00asm\x01\x00\x00\x00"),
		section(1, kind(0, 0), kind(1, 0), kind(1, 1), kind(2, 1), kind(3, 1), kind(2, 0)),
		section(2, host("db_write", 5), host("query_chain", 2)),
		section(3, []byte{0}, []byte{1}, []byte{2}, []byte{4}, []byte{kindOfEntry}, []byte{3}),
		section(5, []byte{0, 2}),
		section(6, join([]byte{i, 1}, i32(65536), []byte{0x0b})),
		section(7, append(sized([]byte("memory")), 2, 0), export("interface_version_8", 2), export("deallocate", 3),
			export("allocate", 4), export("instantiate", 5), export(entry, 6), export("query", 7)),
		section(10, body(), body(), allocate, body(fine),
			body(key, work, fine), body(answer)),
		section(11, texts.data...))
}

func TestAsks(t *testing.T) {
	recorded = append(recorded, "wasm")
	app, start := setup(t)
	module := func(name string) sdk.AccAddress { return authtypes.NewModuleAddress(name) }
	user := module("user").String()
	denoms := []bank.Metadata{
		{Description: `<"é" & more>`, Base: "abc", Display: "ABC", Name: "a b", Symbol: "S", URI: "https://a?b&c", URIHash: "ff", DenomUnits: []*bank.DenomUnit{{Denom: "abc"}, {Denom: "ABC", Exponent: 6, Aliases: []string{"x", "<y>"}}}},
		{Base: "ibc/12"},
		{Base: "stake", DenomUnits: []*bank.DenomUnit{{Denom: "stake", Exponent: 4294967295, Aliases: []string{""}}}},
		{Base: "zzz", Name: "\u2028", DenomUnits: []*bank.DenomUnit{{}}},
	}
	for _, denom := range denoms {
		app.BankKeeper.SetDenomMetaData(start, denom)
	}
	coins := sdk.NewCoins(sdk.NewInt64Coin("abc", 7), sdk.NewInt64Coin("stake", 1000000))
	require.NoError(t, app.BankKeeper.MintCoins(start, "mint", coins))
	require.NoError(t, app.BankKeeper.SendCoinsFromModuleToAccount(start, "mint", module("user"), coins))
	for _, c := range []struct {
		port, id string
		channel.Channel
	}{
		{"transfer", "channel-0", channel.Channel{State: channel.OPEN, Ordering: channel.UNORDERED, Version: "ics20-1", Counterparty: channel.NewCounterparty("transfer", "channel-7"), ConnectionHops: []string{"connection-0"}}},
		{"transfer", "channel-1", channel.Channel{State: channel.CLOSED, Ordering: channel.UNORDERED, Version: "ics20-1", ConnectionHops: []string{"connection-0"}}},
		{"transfer", "channel-10", channel.Channel{State: channel.OPEN, Ordering: channel.ORDERED, Version: `{"a":"<b>"}`, Counterparty: channel.NewCounterparty("wasm.é", ""), ConnectionHops: []string{"connection-1", "connection-2"}}},
		{"transfer", "channel-2", channel.Channel{State: channel.INIT, ConnectionHops: []string{"connection-0"}}},
		{"transfer2", "channel-3", channel.Channel{State: channel.OPEN, ConnectionHops: []string{"connection-0"}}},
		{"wasm.own", "channel-4", channel.Channel{State: channel.OPEN, Ordering: channel.ORDERED, Version: "v", Counterparty: channel.NewCounterparty("wasm.other", "channel-9"), ConnectionHops: []string{"connection-3"}}},
		{"wasm.own", "channel-5", channel.Channel{State: channel.TRYOPEN, ConnectionHops: []string{"connection-3"}}},
	} {
		app.IBCKeeper.ChannelKeeper.SetChannel(start, c.port, c.id, c.Channel)
	}
	// Proposals, also with messages that are not as Go writes them
	send, err := (&bank.MsgSend{FromAddress: user, ToAddress: user, Amount: coins}).Marshal()
	require.NoError(t, err)
	packed := func(url string, value []byte) *codectypes.Any { return &codectypes.Any{TypeUrl: url, Value: value} }
	pack := func(url string, message *codectypes.Any) *codectypes.Any {
		field, err := message.Marshal()
		require.NoError(t, err)
		return packed(url, append(protowire.AppendTag(nil, 1, protowire.BytesType), protowire.AppendBytes(nil, field)...))
	}
	const ics = "/interchain_security.ccv.provider.v1."
	content := "\x0a\x01a\x12\x01b"
	stored := [][]*codectypes.Any{
		{packed("/cosmos.bank.v1beta1.MsgSend", send)},
		{packed("/cosmos.bank.v1beta1.MsgSend", append([]byte("\x0a\x01a\x12\x00\xf8\x01\x05"), send...))},
		{packed("/cosmos.bank.v1beta1.MsgSend", []byte{0x0a})},
		{pack("/cosmos.gov.v1.MsgExecLegacyContent", packed("/cosmos.gov.v1beta1.TextProposal", []byte(content)))},
		{pack("/cosmos.gov.v1.MsgExecLegacyContent", packed("/cosmos.gov.v1beta1.TextProposal", []byte("\x12\x01b\x0a\x01a")))},
		{pack("/cosmos.gov.v1.MsgExecLegacyContent", packed(ics+"ConsumerAdditionProposal", []byte(content)))},
		{pack("/cosmos.gov.v1.MsgExecLegacyContent", packed("/cosmos.params.v1beta1.ParameterChangeProposal", []byte(content)))},
		{packed(ics+"MsgConsumerAddition", []byte(content))},
		{packed(ics+"MsgConsumerAddition", []byte(content)), packed("/cosmos.bank.v1beta1.MsgSend", send)},
		{packed("/cosmos.bank.v1beta1.MsgOther", nil)},
		{pack("/cosmos.gov.v1.MsgExecLegacyContent", packed("/other", nil))},
		{packed("", nil)},
		{},
	}
	at := time.Unix(1700000000, 5).UTC()
	for i, messages := range stored {
		proposal := govv1.Proposal{Id: uint64(i + 1), Messages: messages, Status: govv1.StatusFailed, FinalTallyResult: &govv1.TallyResult{YesCount: "1", NoCount: "0"}, SubmitTime: &at, Metadata: "é", Title: "<a>", Proposer: user, Expedited: i%2 == 0, FailedReason: "\xff"}
		if i%3 == 0 {
			proposal.DepositEndTime, proposal.TotalDeposit = &at, coins
		}
		bz, err := proposal.Marshal()
		require.NoError(t, err)
		start.KVStore(app.GetKey("gov")).Set(append([]byte{0}, binary.BigEndian.AppendUint64(nil, proposal.Id)...), bz)
	}

	r := newRecorder(t, app, start)
	nothing := func(sdk.Context) {}
	r.after("store", &wasmtypes.MsgStoreCode{Sender: user, WASMByteCode: asker("execute")}, nothing)
	for _, label := range []string{"without a port", "with a port"} {
		r.after(label, &wasmtypes.MsgInstantiateContract{Sender: user, CodeID: 1, Label: label, Msg: []byte("{}")}, nothing)
	}
	var contracts []string
	app.WasmKeeper.IterateContractInfo(r.ctx, func(address sdk.AccAddress, info wasmtypes.ContractInfo) bool {
		contracts = append(contracts, address.String())
		return false
	})
	require.Len(t, contracts, 2)
	r.after("give a port", &wasmtypes.MsgExecuteContract{Sender: user, Contract: contracts[1], Msg: []byte("{}")}, func(ctx sdk.Context) {
		address, _ := sdk.AccAddressFromBech32(contracts[1])
		info := app.WasmKeeper.GetContractInfo(ctx, address)
		info.IBCPortID = "wasm.own"
		bz, err := proto.Marshal(info)
		require.NoError(t, err)
		ctx.KVStore(app.GetKey("wasm")).Set(wasmtypes.GetContractAddressKey(address), bz)
	})
	for _, name := range []string{"one", "two"} {
		r.after("denom "+name, factory.NewMsgCreateDenom(user, name), nothing)
	}
	one := "factory/" + user + "/one"
	r.after("admin", factory.NewMsgChangeAdmin(user, "factory/"+user+"/two", contracts[0]), nothing)

	var asked []string
	ask := func(request string) {
		asked = append(asked, request)
		for i, contract := range contracts {
			if i == 1 && !bytes.Contains([]byte(request), []byte(`"ibc"`)) {
				break
			}
			r.after(fmt.Sprintf("%d %s", i, request), &wasmtypes.MsgExecuteContract{Sender: user, Contract: contract, Msg: []byte(request)}, nothing)
		}
	}
	text := func(s string) string { bz, _ := json.Marshal(s); return string(bz) }
	key := func(s string) string { return text(base64.StdEncoding.EncodeToString([]byte(s))) }

	for _, denom := range []string{"abc", "ibc/12", "stake", "zzz", "none", "", "ab", one, "<é>"} {
		ask(`{"bank":{"denom_metadata":{"denom":` + text(denom) + `}}}`)
		ask(`{"bank":{"supply":{"denom":` + text(denom) + `}}}`)
		ask(`{"bank":{"balance":{"address":"` + user + `","denom":` + text(denom) + `}}}`)
		ask(`{"custom":{"metadata":{"denom":` + text(denom) + `}}}`)
		ask(`{"custom":{"admin":{"denom":` + text(denom) + `}}}`)
	}
	ask(`{"custom":{"admin":{"denom":"factory/` + user + `/two"}}}`)
	ask(`{"bank":{"all_denom_metadata":{}}}`)
	ask(`{"bank":{"all_denom_metadata":{"pagination":null}}}`)
	for _, from := range []string{"null", `""`, key("abc"), key("ibc/12"), key("b"), key("zzz"), key("zzzz"), key("\x00"), key("\xff\xfe")} {
		for _, limit := range []string{"0", "1", "2", "4294967295"} {
			for _, reverse := range []string{"false", "true"} {
				ask(`{"bank":{"all_denom_metadata":{"pagination":{"key":` + from + `,"limit":` + limit + `,"reverse":` + reverse + `}}}}`)
			}
		}
	}
	upper := strings.ToUpper
	addresses := []string{user, contracts[0], contracts[1], module("nobody").String(), "", "cosmos1", "é", upper(user), upper(contracts[0]), upper(module("nobody").String()), "C" + user[1:], " " + user, user + " "}
	for _, address := range addresses {
		ask(`{"bank":{"all_balances":{"address":` + text(address) + `}}}`)
		ask(`{"custom":{"denoms_by_creator":{"creator":` + text(address) + `}}}`)
		for _, name := range []string{"one", "", "a b", "a/b", string(bytes.Repeat([]byte("a"), 44)), string(bytes.Repeat([]byte("a"), 45))} {
			ask(`{"custom":{"full_denom":{"creator_addr":` + text(address) + `,"subdenom":` + text(name) + `}}}`)
		}
		ask(`{"wasm":{"contract_info":{"contract_addr":` + text(address) + `}}}`)
		ask(`{"wasm":{"smart":{"contract_addr":` + text(address) + `,"msg":` + key("{}") + `}}}`)
		ask(`{"wasm":{"smart":{"contract_addr":` + text(address) + `,"msg":` + key("{") + `}}}`)
		ask(`{"wasm":{"raw":{"contract_addr":` + text(address) + `,"key":` + key("answer") + `}}}`)
		ask(`{"wasm":{"raw":{"contract_addr":` + text(address) + `,"key":""}}}`)
	}
	for _, code := range []string{"0", "1", "2"} {
		ask(`{"wasm":{"code_info":{"code_id":` + code + `}}}`)
	}

	for _, query := range []string{
		"null", "{}", `{"params":{}}`, `{"params":null}`, `{"params":[]}`, `{"params":{"a":1}}`, `{"params":1}`, `{"other":{}}`, `{"other":[]}`, `[]`, `"admin"`, "1", "true",
		`{"admin":null}`, `{"admin":{}}`, `{"admin":{"denom":null}}`, `{"admin":{"denom":1}}`, `{"admin":["abc"]}`, `{"admin":{"denom":"abc","a":1}}`,
		`{"metadata":{}}`, `{"full_denom":{}}`, `{"full_denom":{"creator_addr":"` + user + `"}}`, `{"full_denom":{"creator_addr":"` + user + `","subdenom":null}}`,
		`{"denoms_by_creator":{}}`, `{"denoms_by_creator":{"creator":[]}}`, `{"params":{},"admin":{"denom":"abc"}}`, `{"params":{},"admin":1}`, `{"params":{},"admin":null}`,
		`{"denoms_by_creator":{"creator":"` + user + `"},"metadata":{"denom":"abc"}}`,
	} {
		ask(`{"custom":` + query + `}`)
	}
	ports := []string{"", `"port_id":null`, `"port_id":""`, `"port_id":"transfer"`, `"port_id":"transfer2"`, `"port_id":"trans"`, `"port_id":" "`, `"port_id":"none"`, `"port_id":"transfer/"`, `"port_id":"wasm.own"`}
	ask(`{"ibc":{"port_id":{}}}`)
	for _, port := range ports {
		ask(`{"ibc":{"list_channels":{` + port + `}}}`)
		if port != "" {
			port = "," + port
		}
		for _, id := range []string{"channel-0", "channel-1", "channel-10", "channel-2", "channel-3", "channel-4", "channel-5", "channel-9", ""} {
			ask(`{"ibc":{"channel":{"channel_id":"` + id + `"` + port + `}}}`)
		}
	}

	delegations, err := app.StakingKeeper.GetAllDelegations(r.ctx)
	require.NoError(t, err)
	require.NotEmpty(t, delegations)
	delegator, validator := delegations[0].DelegatorAddress, delegations[0].ValidatorAddress
	unknown := sdk.ValAddress(module("nobody")).String()
	ask(`{"staking":{"bonded_denom":{}}}`)
	ask(`{"staking":{"all_validators":{}}}`)
	for _, validator := range []string{validator, unknown, "", user, upper(validator), upper(unknown)} {
		ask(`{"staking":{"validator":{"address":` + text(validator) + `}}}`)
		for _, delegator := range []string{delegator, user, "", "cosmos1", upper(delegator), upper(user)} {
			ask(`{"staking":{"delegation":{"delegator":` + text(delegator) + `,"validator":` + text(validator) + `}}}`)
			ask(`{"distribution":{"delegation_rewards":{"delegator_address":` + text(delegator) + `,"validator_address":` + text(validator) + `}}}`)
		}
	}
	for _, delegator := range []string{delegator, user, "", "cosmos1", upper(delegator), upper(user)} {
		ask(`{"staking":{"all_delegations":{"delegator":` + text(delegator) + `}}}`)
		for _, query := range []string{"delegator_withdraw_address", "delegation_total_rewards", "delegator_validators"} {
			ask(`{"distribution":{"` + query + `":{"delegator_address":` + text(delegator) + `}}}`)
		}
	}

	for _, request := range []string{
		"null", "{}", `{"other":{}}`, `{"gov":{"vote":{}}}`, `{"bank":null}`, `{"custom":{},"bank":{"other":{}}}`,
		`{"bank":null,"other":1}`, `{"ibc":{"fee_enabled_channel":{"channel_id":"channel-0"}}}`, `{"wasm":{"raw_range":{"contract_addr":"a"}}}`,
		`{"stargate":{"path":"/cosmos.bank.v1beta1.Query/Balance","data":""}}`, `{"grpc":{"path":"/cosmos.bank.v1beta1.Query/Balance","data":""}}`,
		`{"grpc":{"path":"/cosmos.staking.v1beta1.Query/Validator","data":""}}`, `{"grpc":{"path":"/cosmos.gov.v1.Query/Proposal","data":"CAE="}}`,
	} {
		ask(request)
	}
	grpc := func(path string, data string) {
		ask(`{"grpc":{"path":"` + path + `","data":` + key(data) + `}}`)
	}
	const proposalPath, validatorPath = "/cosmos.gov.v1.Query/Proposal", "/cosmos.staking.v1beta1.Query/Validator"
	for id := range len(stored) + 2 {
		grpc(proposalPath, string([]byte{8, byte(id)}))
	}
	address := "\x0a" + string([]byte{byte(len(validator))}) + validator
	for _, path := range []string{proposalPath, validatorPath} {
		valid := address
		if path == proposalPath {
			valid = "\x08\x01"
		}
		for _, data := range []string{
			valid, valid + valid, valid + "\x08\x02", valid + "\x08", valid + "\x0a\x01a", valid + "\x0a\x01\xff", valid + "\x0a\x05a", valid + "\x0a\x00", "\x10\x01" + valid, "\x12\x01a" + valid,
			"\x08\x81\x00", "\x08\x81\x80\x80\x80\x80\x80\x80\x80\x80\x00", "\x08\x81\x80\x80\x80\x80\x80\x80\x80\x80\x02", "\x08\x81\x80\x80\x80\x80\x80\x80\x80\x80\x7f", "\x08\x81\x80\x80\x80\x80\x80\x80\x80\x80\x80\x00", "\x08\xff\xff\xff\xff\xff\xff\xff\xff\xff\x01",
			"\x88\x00\x01", "\x8a\x00" + valid[1:], "\x88\x80\x80\x80\x10\x01", "\x88\x80\x80\x80\x80\x01\x01", "\x8a\x80\x80\x80\x80\x01" + valid[1:],
			"\x0a\x81\x00a", "\x0a\xff\xff\xff\xff\xff\xff\xff\xff\xff\x01", "\x0a\xff\xff\xff\xff\xff\xff\xff\xff\x7f", "\x0a\x01\xff", "\x0a\x02\xc0\x80",
			"\x00", "\x00\x01" + valid, "\x0b", "\x0b\x0c" + valid, "\x13\x14" + valid, "\x13\x1c" + valid, "\x13\x08\x01\x14" + valid, "\x13" + valid, "\x14" + valid, "\x0c" + valid, "\x0d1234" + valid, "\x09" + valid, "\x15123", "\x151234" + valid, "\x1112345678" + valid, "\x16" + valid, "\x17" + valid, "\x0e", "\x0f", "\x80", "\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\x01",
			strings.Repeat("\x13", 150) + strings.Repeat("\x14", 150) + valid, "\xf8\xff\xff\xff\x0f\x01" + valid, "\xf8\xff\xff\xff\x7f\x01" + valid,
		} {
			grpc(path, data)
		}
		rng := rand.New(rand.NewSource(int64(len(path))))
		for range 150 {
			data := []byte(strings.Repeat(valid, 1+rng.Intn(2)))
			for range 1 + rng.Intn(3) {
				i := rng.Intn(len(data) + 1)
				switch rng.Intn(3) {
				case 0:
					data = append(data[:i:i], append([]byte{byte(rng.Intn(256))}, data[i:]...)...)
				case 1:
					data = data[:i]
				default:
					if i < len(data) {
						data[i] = byte(rng.Intn(24))
					}
				}
			}
			grpc(path, string(data))
		}
	}
	for _, kind := range []string{"bank", "ibc", "staking", "wasm", "distribution"} {
		ask(`{"` + kind + `":{}}`)
		ask(`{"` + kind + `":{"other":{"a":1}}}`)
		ask(`{"` + kind + `":{"other":1}}`)
	}
	ask(`{"bank":{"denom_metadata":null}}`)
	ask(`{"staking":{"bonded_denom":null}}`)
	ask(`{"ibc":{"channel":null}}`)

	// What has other types or names than it should
	for _, request := range []string{
		`[]`, `"bank"`, `1`, `true`, `{"bank":[]}`, `{"bank":"a"}`, `{"bank":1}`, `{"bank":true}`, `{"stargate":[]}`,
		`{"bank":{"supply":[]}}`, `{"bank":{"supply":"a"}}`, `{"bank":{"supply":{"denom":1}}}`, `{"bank":{"supply":{"denom":[1]}}}`, `{"bank":{"supply":{"denom":{"a":1}}}}`, `{"bank":{"supply":{"denom":false}}}`,
		`{"bank":{"supply":{}}}`, `{"bank":{"supply":{"denom":null}}}`, `{"bank":{"supply":{"denom":"abc","other":1}}}`,
		`{"BANK":{"Supply":{"DENOM":"abc"}}}`, `{"ban\u212a":{"\u017fupply":{"denom":"abc"}}}`, `{"bànk":{}}`, `{"\u0062ank":{"supply":{"denom":"ab\u0063"}}}`,
		`{"bank":{"supply":{"denom":"abc"},"Supply":{"denom":"stake"}}}`, `{"Bank":{"supply":{"denom":"abc"}},"bank":{"balance":{"address":"` + user + `","denom":"abc"}}}`, `{"bank":{"supply":{"denom":"abc"}},"BANK":null}`,
		`{"bank":{"supply":{"denom":"abc"}},"BANK":{"supply":{"DENOM":null}}}`, `{"bank":{"supply":{"denom":"abc"},"balance":{"address":"` + user + `","denom":"stake"}}}`, `{"bank":{"supply":{"denom":"abc"}},"wasm":1}`, `{"wasm":1,"bank":2}`, `{"bank":{"supply":{"denom":"abc"}},"ibc":{"port_id":{}},"custom":null}`,
		`{"custom":null}`, `{"custom":{"ADMIN":{"Denom":"` + one + `"}}}`, `{"custom":{"admin":{"denom":"abc"},"Admin":{"denom":"` + one + `"}}}`,
		`{"wasm":{"code_info":{"code_id":"1"}}}`, `{"wasm":{"code_info":{"code_id":1.0}}}`, `{"wasm":{"code_info":{"code_id":1e0}}}`, `{"wasm":{"code_info":{"code_id":-1}}}`, `{"wasm":{"code_info":{"code_id":-0}}}`, `{"wasm":{"code_info":{"code_id":18446744073709551615}}}`, `{"wasm":{"code_info":{"code_id":18446744073709551616}}}`, `{"wasm":{"code_info":{}}}`, `{"wasm":{"code_info":{"code_id":null}}}`,
		`{"bank":{"all_denom_metadata":{"pagination":[]}}}`, `{"bank":{"all_denom_metadata":{"pagination":{}}}}`, `{"bank":{"all_denom_metadata":{"pagination":{"limit":4294967296}}}}`, `{"bank":{"all_denom_metadata":{"pagination":{"limit":-1}}}}`, `{"bank":{"all_denom_metadata":{"pagination":{"reverse":"true"}}}}`, `{"bank":{"all_denom_metadata":{"pagination":{"reverse":true}}}}`, `{"bank":{"all_denom_metadata":{"pagination":{"reverse":0,"key":1}}}}`, `{"bank":{"all_denom_metadata":{"pagination":{"key":{}}}}}`, `{"bank":{"all_denom_metadata":{"pagination":{"key":[97,98,99],"limit":1}}}}`,
		`{"ibc":{"port_id":[]}}`, `{"ibc":{"port_id":{"a":1}}}`, `{"ibc":{"channel":{}}}`, `{"ibc":{"fee_enabled_channel":{"channel_id":1}}}`, `{"staking":{"bonded_denom":[]}}`, `{"staking":{"bonded_denom":1}}`, `{"staking":{"bonded_denom":{"a":1}}}`, `{"staking":{"all_validators":1}}`, `{"staking":{"validator":{}}}`, `{"staking":{"delegation":{}}}`, `{"distribution":{"delegation_rewards":{}}}`, `{"distribution":{"delegator_validators":{"delegator_address":1}}}`,
		`{"grpc":{}}`, `{"grpc":{"path":1}}`, `{"stargate":{}}`, `{"grpc":{"path":"/cosmos.gov.v1.Query/Proposal","data":[8,1]}}`, `{"grpc":{"path":"/cosmos.gov.v1.Query/Proposal","data":null}}`,
		`{"bank":{"supply":{"denom":"abc"}},"other":[[[{"a":1e999}]]]}`, `{"bank":{"supply":{"denom":"abc"}},"other":` + strings.Repeat("[", 9999) + strings.Repeat("]", 9999) + `}`,
		`{"wasm":{"smart":{}}}`, `{"wasm":{"raw":{}}}`,
	} {
		ask(request)
	}
	for _, list := range []string{`[]`, `[256]`, `[-1]`, `[1.5]`, `["a"]`, `[null]`, `[[]]`, `[{}]`, `[true]`, `[97,110,115,119,101,114]`} {
		ask(`{"wasm":{"raw":{"contract_addr":"` + contracts[0] + `","key":` + list + `}}}`)
	}
	for _, data := range []string{"Y", "YW", "YW5", "YW5z", "YW5zd2Vy", "YW5zd2Vyc", "YQ", "YQ=", "YQ==", "YQ===", "YQ==YQ==", "YWE=", "YWE=a", "YWE==", "=", "Y=", "YQ=a", "Y Q=", "YW5zd2V-", "YW5zd2V_", "YW5zd2Vyé", "\nYQ==", "YQ\n==\r\n", "YQ=\n=", "YQ=\n", "YQ=\na", "YWE=\n", "YWE=\na", "YW\n5zd2Vy\n", "YW5zd2Vy\nY", "Y\nQ", "YR==", "YQ==\n\nx"} {
		ask(`{"wasm":{"raw":{"contract_addr":"` + contracts[0] + `","key":` + text(data) + `}}}`)
	}

	// A contract cannot be executed with these, but it can ask them, and answer
	// them.
	code := uint64(1)
	put := func(name string, wasm []byte) string {
		code++
		r.after("store "+name, &wasmtypes.MsgStoreCode{Sender: user, WASMByteCode: wasm}, nothing)
		r.after("instantiate "+name, &wasmtypes.MsgInstantiateContract{Sender: user, CodeID: code, Label: "a", Msg: []byte("{}")}, nothing)
		contract := ""
		app.WasmKeeper.IterateContractInfo(r.ctx, func(address sdk.AccAddress, info wasmtypes.ContractInfo) bool {
			if info.CodeID == code {
				contract = address.String()
			}
			return false
		})
		return contract
	}
	const fine = `{"ok":{"messages":[],"attributes":[],"events":[],"data":null}}`
	const front, end = `{"wasm":{"raw":{"contract_addr":"`, `}}}`
	raw := front + contracts[0] + `",`
	for i, request := range []string{
		``, ` `, `{`, `{"bank":}`, `{"bank":{}} x`, `nul`, `{'a':1}`, `{"a":01}`, "\xff", "{\"a\":\"\x01\"}", `{"a":"\x"}`, `{"a":"\u12"}`, `[1,]`, `{"a" 1}`, `{"a":1,}`, "{\"é\":é}",
		`{"other":` + strings.Repeat("[", 10000) + strings.Repeat("]", 10000) + `}`,
		"{\"bank\":{\"supply\":{\"denom\":\"\xff\"}}}", `{"bank":{"supply":{"denom":"\ud800"}}}`, "{\"bank\xff\":{}}",
		`{"bank":{"supply":{"denom":"abc"}},"bank":{"supply":{"denom":"stake"}}}`, `{"bank":{"supply":{"denom":"abc"}},"bank":{"supply":{}}}`, `{"bank":{"supply":{"denom":"abc"}},"bank":{"supply":null}}`, `{"bank":{"supply":{"denom":"abc"},"supply":1}}`,
		`{"custom":{"params":{}},"custom":{"admin":{"denom":"abc"}}}`, `{"custom":1,"custom":{"params":{}}}`, `{"custom":{"params":{},"params":null}}`,
		raw + `"key":"YW5zd2Vy","key":null` + end, raw + `"key":"YW5zd2Vy","key":[null,null,null,null,null,null]` + end, raw + `"key":"YW5zd2Vy","key":[],"key":[null]` + end,
		raw + `"key":"YW5zd2Vyeg==","key":[97],"key":[null,null,null,null,null,null]` + end, raw + `"key":"YW5zd2Vy","key":null,"key":[null]` + end,
	} {
		contract := put(fmt.Sprintf("%d: %.60q", i, request), asker("execute", request))
		r.after("ask it", &wasmtypes.MsgExecuteContract{Sender: user, Contract: contract, Msg: []byte("{}")}, nothing)
	}
	for _, answer := range []string{
		`{"ok":"YQ=="}`, `{"error":"no"}`, `{"error":""}`, `{"ok":"YQ==","error":""}`, `{"ok":"YQ==","error":"no"}`, `{}`, `null`, `{"ok":null}`, `{"ok":"YQ"}`, `{"ok":1}`, `{"ok":[97,98]}`, `{"OK":"YQ=="}`, `{"Error":"no"}`, `{"error":1}`, `[]`, `{"other":1}`, `x`, ``, `{"ok":"YQ=="}x`, `{"ok":{"a":1}}`, `{"ok":"YQ==","ok":"Yg=="}`,
	} {
		contract := put("the answer "+answer, Contract{response: fine, answer: answer}.code())
		ask(`{"wasm":{"smart":{"contract_addr":"` + contract + `","msg":"e30="}}}`)
	}

	// Queries whose tokens are mixed up at random
	token := regexp.MustCompile(`"(?:[^"\\]|\\.)*"|[-+.\w]+|[^\s]`)
	var from [][]string
	tokens := []string{"null", "{}", "[]", "0", "-1", "1.5", "1e2", "4294967296", "18446744073709551616", "true", `""`, `"a"`, `"YQ=="`, `"key"`, `"pagination"`, `"limit"`, `{"key":null}`, `[1,null]`}
	for _, request := range asked {
		if len(request) < 400 {
			from = append(from, token.FindAllString(request, -1))
		}
	}
	rng := rand.New(rand.NewSource(int64(number("SEED", 1))))
	for left := number("MIXED", 300); left > 0; {
		mixed := slices.Clone(from[rng.Intn(len(from))])
		for range 1 + rng.Intn(4) {
			i, other := rng.Intn(len(mixed)), from[rng.Intn(len(from))]
			switch rng.Intn(5) {
			case 0:
				mixed[i] = tokens[rng.Intn(len(tokens))]
			case 1:
				mixed[i] = other[rng.Intn(len(other))]
			case 2:
				mixed[i] = strings.ToUpper(mixed[i])
			case 3:
				// Another query's part, as one more field
				if len(other) > 4 && mixed[i] == "{" {
					mixed[i] = "{" + strings.Join(other[1:len(other)-1], "") + ","
				}
			default:
				j := i + rng.Intn(len(mixed)-i)
				mixed = slices.Delete(mixed, i, j)
			}
			if len(mixed) == 0 {
				break
			}
		}
		request := strings.Join(mixed, "")
		if json.Valid([]byte(request)) && len(request) < 2000 {
			ask(request)
			left--
		}
	}

	// A delegation to a validator that does not exist
	lost := module("lost").String()
	r.after("delegate to nobody", &wasmtypes.MsgExecuteContract{Sender: user, Contract: contracts[0], Msg: []byte("{}")}, func(ctx sdk.Context) {
		require.NoError(t, app.StakingKeeper.SetDelegation(ctx, staking.NewDelegation(lost, unknown, math.LegacyOneDec())))
	})
	for _, query := range []string{"delegator_withdraw_address", "delegation_total_rewards", "delegator_validators"} {
		ask(`{"distribution":{"` + query + `":{"delegator_address":"` + lost + `"}}}`)
	}
	ask(`{"staking":{"all_delegations":{"delegator":"` + lost + `"}}}`)
	ask(`{"staking":{"delegation":{"delegator":"` + lost + `","validator":"` + unknown + `"}}}`)
	ask(`{"distribution":{"delegation_rewards":{"delegator_address":"` + lost + `","validator_address":"` + unknown + `"}}}`)
	r.save()
}
