// Writes contract_responses.json, which a test in src/wasm/response.rs repeats:
// what Gaia does with the responses of contracts, also with ones that
// cosmwasm-std would not write. In a checkout of Gaia v29.2.1, put this file,
// recorder_test.go, limits_test.go, client_code_test.go and
// contract_queries_test.go into a directory of their own below app/ and run
//
//	OUT=<path of contract_responses.json> go test -run Responses ./app/<directory>/
//
// CASES is the number of random responses, and SEED makes others.
package clientcode

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"maps"
	"math/rand"
	"os"
	"slices"
	"strconv"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"

	wasm "github.com/CosmWasm/wasmd/x/wasm/types"

	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	"github.com/cosmos/cosmos-sdk/x/authz"
	bank "github.com/cosmos/cosmos-sdk/x/bank/types"
	govv1 "github.com/cosmos/cosmos-sdk/x/gov/types/v1"

	factory "github.com/cosmos/tokenfactory/x/tokenfactory/types"
)

// echo assembles a contract that responds with the message that it is executed
// with, or with a response of its own, and stores the replies that it gets.
func echo(own ...string) []byte { return responder(nil, own...) }

// responder has more entry points, with two parameters. If there are any, they
// respond with the message that it was executed with last.
func responder(entries []string, own ...string) []byte {
	const i = 0x7f
	kind := func(parameters int, results int) []byte {
		return join([]byte{0x60}, sized(bytes.Repeat([]byte{i}, parameters)), sized(bytes.Repeat([]byte{i}, results)))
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
	key := texts.region("reply")
	response := []byte{0x20, 2}
	if len(own) > 0 {
		response = texts.region(own[0])
	}
	last := texts.region("last")
	execute := body(response)
	if len(entries) > 0 {
		execute = body(last, []byte{0x20, 2, 0x10, 0}, fine)
	}
	exports := [][]byte{append(sized([]byte("memory")), 2, 0), export("interface_version_8", 2), export("deallocate", 3),
		export("allocate", 4), export("instantiate", 5), export("execute", 6), export("reply", 7), export("query", 8), export("migrate", 9)}
	for _, entry := range entries {
		exports = append(exports, export(entry, 10))
	}
	return join([]byte("\x00asm\x01\x00\x00\x00"),
		section(1, kind(0, 0), kind(1, 0), kind(1, 1), kind(2, 1), kind(3, 1), kind(2, 0)),
		section(2, join(sized([]byte("env")), sized([]byte("db_write")), []byte{0, 5}), join(sized([]byte("env")), sized([]byte("db_read")), []byte{0, 2})),
		section(3, []byte{0}, []byte{1}, []byte{2}, []byte{4}, []byte{4}, []byte{3}, []byte{3}, []byte{3}, []byte{3}),
		section(5, []byte{0, 6}),
		section(6, join([]byte{i, 1}, i32(262144), []byte{0x0b})),
		section(7, exports...),
		section(10, body(), body(), allocate, body(fine), execute, body(key, []byte{0x20, 1, 0x10, 0}, fine), body(fine), body(response), body(last, []byte{0x10, 1})),
		section(11, texts.data...))
}

// scanner assembles a contract that opens this many iterators when it is
// executed.
func scanner(iterators int) []byte {
	return runner(1, nil, func(self byte) []byte {
		return join([]byte{0x03, 0x40}, i32(0), i32(0), i32(1), []byte{0x10, 0, 0x1a},
			[]byte{0x20, 3}, i32(1), []byte{0x6a, 0x22, 3}, i32(iterators), []byte{0x49, 0x0d, 0, 0x0b})
	})
}

// runner assembles a contract that runs some code when it is executed. It has
// locals, of which the first is 3, and can call env.db_scan, which is 0, and
// itself. The module can have a function that starts it.
func runner(locals int, start []byte, code func(self byte) []byte) []byte {
	const i = 0x7f
	kind := func(parameters int, results int) []byte {
		return join([]byte{0x60}, sized(bytes.Repeat([]byte{i}, parameters)), sized(bytes.Repeat([]byte{i}, results)))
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
	host := func(name string, kind byte) []byte {
		return join(sized([]byte("env")), sized([]byte(name)), []byte{0, kind})
	}
	export := func(name string, function byte) []byte { return append(sized([]byte(name)), 0, function) }
	texts := new(Code)
	fine := texts.region(`{"ok":{"messages":[],"attributes":[],"events":[],"data":null}}`)
	key := texts.region("key")
	const execute, starter = 6, 7
	starts := []byte{}
	if start != nil {
		starts = append([]byte{8}, sized([]byte{starter})...)
	}
	return join([]byte("\x00asm\x01\x00\x00\x00"),
		section(1, kind(0, 0), kind(1, 0), kind(1, 1), kind(2, 1), kind(3, 1), kind(2, 0)),
		section(2, host("db_scan", 4), host("db_write", 5)),
		section(3, []byte{0}, []byte{1}, []byte{2}, []byte{4}, []byte{4}, []byte{0}),
		section(5, []byte{0, 2}),
		section(6, join([]byte{i, 1}, i32(65536), []byte{0x0b})),
		section(7, append(sized([]byte("memory")), 2, 0), export("interface_version_8", 2), export("deallocate", 3),
			export("allocate", 4), export("instantiate", 5), export("execute", execute)),
		starts,
		section(10, body(), body(), allocate, body(key, key, []byte{0x10, 1}, fine),
			sized(join([]byte{1}, leb(locals), []byte{i}, code(execute), fine, []byte{0x0b})), body(start)),
		section(11, texts.data...))
}

func TestResponses(t *testing.T) {
	recorded = append(recorded, "wasm")
	app, start := setup(t)
	module := func(name string) sdk.AccAddress { return authtypes.NewModuleAddress(name) }
	user, other := module("user").String(), module("other").String()
	stake := func(amount int64) sdk.Coins { return sdk.NewCoins(sdk.NewInt64Coin("stake", amount)) }
	coins := stake(1000000000000)
	require.NoError(t, app.BankKeeper.MintCoins(start, "mint", coins))
	require.NoError(t, app.BankKeeper.SendCoinsFromModuleToAccount(start, "mint", module("user"), coins))
	validators, err := app.StakingKeeper.GetAllValidators(start)
	require.NoError(t, err)
	validator := validators[0].OperatorAddress
	params, err := app.GovKeeper.Params.Get(start)
	require.NoError(t, err)

	r := newRecorder(t, app, start)
	nothing := func(sdk.Context) {}
	after := func(name string, msg sdk.Msg) { r.after(name, msg, nothing) }
	code := uint64(0)
	put := func(name string, wasmCode []byte, funds sdk.Coins) string {
		code++
		after("store "+name, &wasm.MsgStoreCode{Sender: user, WASMByteCode: wasmCode})
		after("instantiate "+name, &wasm.MsgInstantiateContract{Sender: user, Admin: user, CodeID: code, Label: "a", Msg: []byte("{}"), Funds: funds})
		contract := ""
		app.WasmKeeper.IterateContractInfo(r.ctx, func(address sdk.AccAddress, info wasm.ContractInfo) bool {
			if info.CodeID == code {
				contract = address.String()
			}
			return false
		})
		require.NotEmpty(t, contract)
		return contract
	}
	contract := put("echo", echo(), stake(100000000000))
	second := put("another", echo(), stake(1000))
	after("fee", &bank.MsgSend{FromAddress: user, ToAddress: contract, Amount: stake(1)})
	proposal, err := govv1.NewMsgSubmitProposal(nil, params.MinDeposit, user, "ipfs://CID", "Title", "Summary", false)
	require.NoError(t, err)
	after("propose", proposal)
	after("denom", factory.NewMsgCreateDenom(user, "one"))
	denom := "factory/" + user + "/one"
	after("admin", factory.NewMsgChangeAdmin(user, denom, contract))

	b64 := func(text string) string { return base64.StdEncoding.EncodeToString([]byte(text)) }
	const fine = `{"ok":{"messages":[],"attributes":[],"events":[],"data":null}}`
	respond := func(name, response string) {
		after(name, &wasm.MsgExecuteContract{Sender: user, Contract: contract, Msg: []byte(response)})
	}
	send := func(msg, more string) string {
		return `{"ok":{"messages":[{"id":1,"msg":` + msg + `,"reply_on":"always"` + more + `}],"attributes":[],"events":[],"data":null}}`
	}
	stakes := func(amount string) string { return `{"denom":"stake","amount":` + amount + `}` }
	one := stakes(`"1"`)
	any := must(app.AppCodec().MarshalInterface(bank.NewMsgSend(sdk.MustAccAddressFromBech32(contract), module("other"), stake(3))))
	any = any[len(any)-int(any[1+1+len("/cosmos.bank.v1beta1.MsgSend")+1]):]
	inAny := `{"type_url":"/cosmos.bank.v1beta1.MsgSend","value":"` + base64.StdEncoding.EncodeToString(any) + `"}`
	timeout := `"timeout":{"block":{"revision":1,"height":5},"timestamp":"1800000000000000000"}`
	metadata := `{"description":"d","denom_units":[{"denom":"` + denom + `","exponent":0,"aliases":["a"]},{"denom":"One","exponent":6}],"base":"` + denom + `","display":"One","name":"One","symbol":"ONE"}`

	valid := []string{
		`{"staking":{"delegate":{"validator":"` + validator + `","amount":` + stakes(`"5000000"`) + `}}}`,
		`{"bank":{"send":{"to_address":"` + other + `","amount":[` + one + `]}}}`,
		`{"bank":{"burn":{"amount":[` + one + `]}}}`,
		`{"staking":{"undelegate":{"validator":"` + validator + `","amount":` + one + `}}}`,
		`{"staking":{"redelegate":{"src_validator":"` + validator + `","dst_validator":"` + validator + `","amount":` + one + `}}}`,
		`{"distribution":{"set_withdraw_address":{"address":"` + other + `"}}}`,
		`{"distribution":{"withdraw_delegator_reward":{"validator":"` + validator + `"}}}`,
		`{"distribution":{"fund_community_pool":{"amount":[` + one + `]}}}`,
		`{"gov":{"vote":{"proposal_id":1,"option":"yes"}}}`,
		`{"gov":{"vote":{"proposal_id":1,"vote":"no_with_veto"}}}`,
		`{"gov":{"vote_weighted":{"proposal_id":1,"options":[{"option":"no","weight":"0.5"},{"option":"abstain","weight":"0.5"}]}}}`,
		`{"any":` + inAny + `}`,
		`{"stargate":` + inAny + `}`,
		`{"wasm":{"execute":{"contract_addr":"` + second + `","msg":"` + b64(fine) + `","funds":[` + one + `]}}}`,
		`{"wasm":{"instantiate":{"code_id":2,"msg":"e30=","funds":[],"label":"b","admin":"` + contract + `"}}}`,
		`{"wasm":{"instantiate2":{"code_id":2,"msg":"e30=","funds":[],"label":"b","admin":null,"salt":"YQ=="}}}`,
		`{"wasm":{"migrate":{"contract_addr":"` + second + `","new_code_id":1,"msg":"e30="}}}`,
		`{"wasm":{"update_admin":{"contract_addr":"` + second + `","admin":"` + contract + `"}}}`,
		`{"wasm":{"clear_admin":{"contract_addr":"` + second + `"}}}`,
		`{"ibc":{"transfer":{"channel_id":"channel-0","to_address":"a","amount":` + one + `,` + timeout + `,"memo":"m"}}}`,
		`{"ibc":{"send_packet":{"channel_id":"channel-0","data":"YQ==",` + timeout + `}}}`,
		`{"ibc":{"write_acknowledgement":{"ack":{"data":"YQ=="},"channel_id":"channel-0","packet_sequence":1}}}`,
		`{"ibc":{"close_channel":{"channel_id":"channel-0"}}}`,
		`{"ibc":{"pay_packet_fee":{"channel_id":"channel-0","fee":{"ack_fee":[],"receive_fee":[],"timeout_fee":[` + one + `]},"port_id":"a","relayers":["b"]}}}`,
		`{"ibc":{"pay_packet_fee_async":{"channel_id":"channel-0","fee":{"ack_fee":[],"receive_fee":[],"timeout_fee":[]},"port_id":"a","relayers":[],"sequence":1}}}`,
		`{"custom":{"mint_tokens":{"denom":"` + denom + `","amount":"100","mint_to_address":"` + contract + `"}}}`,
		`{"custom":{"burn_tokens":{"denom":"` + denom + `","amount":"1","burn_from_address":""}}}`,
		`{"custom":{"set_metadata":{"denom":"` + denom + `","metadata":` + metadata + `}}}`,
		`{"custom":{"create_denom":{"subdenom":"two","metadata":null}}}`,
		`{"custom":{"force_transfer":{"denom":"` + denom + `","amount":"1","from_address":"` + user + `","to_address":"` + other + `"}}}`,
	}
	for _, msg := range valid {
		respond("valid "+msg, send(msg, ""))
	}

	// Amounts, votes, timeouts, several messages, ..
	for _, amount := range []string{`""`, `"0"`, `"-1"`, `"+1"`, `"01"`, `"0x10"`, `"0b11"`, `"1_0"`, `"_1"`, `" 1"`, `"1.0"`, `"1e3"`, `"a"`, `1`, `null`, `"` + strings.Repeat("9", 77) + `"`, `"` + strings.Repeat("9", 78) + `"`} {
		respond("send "+amount, send(`{"bank":{"send":{"to_address":"`+other+`","amount":[`+stakes(amount)+`]}}}`, ""))
		respond("delegate "+amount, send(`{"staking":{"delegate":{"validator":"`+validator+`","amount":`+stakes(amount)+`}}}`, ""))
		respond("burn "+amount, send(`{"bank":{"burn":{"amount":[`+stakes(amount)+`]}}}`, ""))
		respond("transfer "+amount, send(`{"ibc":{"transfer":{"channel_id":"channel-0","to_address":"a","amount":`+stakes(amount)+`,`+timeout+`}}}`, ""))
		for _, message := range []string{"mint_tokens", "burn_tokens", "force_transfer"} {
			respond(message+" "+amount, send(`{"custom":{"`+message+`":{"denom":"`+denom+`","amount":`+amount+`,"mint_to_address":"`+contract+`","from_address":"`+contract+`","to_address":"`+contract+`"}}}`, ""))
		}
		respond("weight "+amount, send(`{"gov":{"vote_weighted":{"proposal_id":1,"options":[{"option":"yes","weight":`+amount+`}]}}}`, ""))
	}
	for _, message := range []string{"mint_tokens", "burn_tokens", "force_transfer"} {
		for _, more := range []string{``, `,"mint_to_address":"` + contract + `","from_address":"` + contract + `","to_address":"` + contract + `","burn_from_address":"` + contract + `"`} {
			respond(message+" without an amount"+more, send(`{"custom":{"`+message+`":{"denom":"`+denom+`"`+more+`}}}`, ""))
			respond(message+" without a denom"+more, send(`{"custom":{"`+message+`":{"amount":"1"`+more+`}}}`, ""))
		}
	}
	for _, amounts := range []string{`[]`, `null`, `[` + one + `,` + one + `]`, `[` + one + `,{"denom":"zzz","amount":"0"}]`, `[{"denom":"zzz","amount":"1"},` + one + `]`, `[{"amount":"1"}]`, `[{"denom":"stake"}]`, `[{}]`, `[null]`, `[{"denom":"1","amount":"x"}]`, `{}`, `"a"`, `[1]`} {
		respond("send "+amounts, send(`{"bank":{"send":{"to_address":"`+other+`","amount":`+amounts+`}}}`, ""))
		respond("burn "+amounts, send(`{"bank":{"burn":{"amount":`+amounts+`}}}`, ""))
		respond("fund "+amounts, send(`{"distribution":{"fund_community_pool":{"amount":`+amounts+`}}}`, ""))
		respond("execute with "+amounts, send(`{"wasm":{"execute":{"contract_addr":"`+second+`","msg":"`+b64(fine)+`","funds":`+amounts+`}}}`, ""))
	}
	for _, vote := range []string{
		`{}`, `null`, `{"proposal_id":1}`, `{"proposal_id":1,"option":null}`, `{"proposal_id":1,"option":"yes","vote":"no"}`, `{"proposal_id":1,"option":"yes","vote":null}`, `{"proposal_id":1,"option":""}`, `{"proposal_id":1,"option":"Yes"}`, `{"proposal_id":1,"option":1}`, `{"proposal_id":"1","option":"yes"}`, `{"proposal_id":"1"}`, `{"option":"yes"}`, `{"proposal_id":1,"OPTION":"yes"}`, `5`, `[]`, `{"proposal_id":-1}`,
	} {
		respond("vote "+vote, send(`{"gov":{"vote":`+vote+`}}`, ""))
		respond("vote after an error "+vote, `{"ok":{"messages":[{"id":"a","msg":{"gov":{"vote":`+vote+`}},"reply_on":"never"}]}}`)
		respond("vote after a bad reply_on "+vote, `{"ok":{"messages":[{"id":1,"reply_on":"x"},{"msg":{"gov":{"vote":`+vote+`}},"reply_on":"never"}]}}`)
	}
	for _, options := range []string{`null`, `[]`, `[{}]`, `[{"option":"yes"}]`, `[{"weight":"1"}]`, `[{"weight":"x"}]`, `[{"option":null,"weight":"1"}]`, `[{"option":"yes","weight":"1"}]`, `[{"option":"yes","weight":"1"},null]`} {
		respond("vote with "+options, send(`{"gov":{"vote_weighted":{"proposal_id":1,"options":`+options+`}}}`, ""))
	}
	for _, timeout := range []string{`{}`, `null`, `{"block":null,"timestamp":null}`, `{"timestamp":""}`, `{"timestamp":"null"}`, `{"timestamp":"5"}`, `{"timestamp":5}`, `{"timestamp":"-5"}`, `{"timestamp":"+5"}`, `{"timestamp":"5x"}`, `{"timestamp":"true"}`, `{"timestamp":"nil"}`, `{"timestamp":"\"5\""}`, `{"timestamp":" 5"}`, `{"timestamp":[]}`, `{"timestamp":"18446744073709551616"}`, `{"block":{}}`, `{"block":{"height":"5"}}`, `{"block":{"height":5}}`} {
		respond("transfer with "+timeout, send(`{"ibc":{"transfer":{"channel_id":"channel-0","to_address":"a","amount":`+one+`,"timeout":`+timeout+`}}}`, ""))
	}
	respond("a timeout before a vote", `{"ok":{"messages":[{"msg":{"ibc":{"transfer":{"timeout":{"timestamp":"x"}}},"gov":{"vote":{}}}}]}}`)
	respond("a wrong timeout before a vote", `{"ok":{"messages":[{"msg":{"ibc":{"transfer":{"timeout":{"timestamp":"true"}}},"gov":{"vote":{}}}}]}}`)
	urls := []string{``, `/`, `x`, `/x`, `cosmos.bank.v1beta1.MsgSend`, `a/cosmos.bank.v1beta1.MsgSend`, `/cosmos.bank.v1beta1.MsgSendResponse`, `/cosmos.auth.v1beta1.BaseAccount`, `/cosmos.gov.v1beta1.TextProposal`, `/cosmos.crypto.ed25519.PubKey`, `/ibc.applications.fee.v1.MsgPayPacketFee`, `/cosmos.crisis.v1beta1.MsgVerifyInvariant`}
	messages := app.InterfaceRegistry().ListImplementations(sdk.MsgInterfaceProtoName)
	slices.Sort(messages)
	for i, url := range append(urls, messages...) {
		values := [][]byte{nil, any, {0xff}, {0xfa, 0x06, 1, 'a'}, {0x0a, 1, 'a'}, {0x12, 1, 'a'}}
		if i >= len(urls) {
			values = values[:4]
		}
		for _, value := range values {
			respond(fmt.Sprintf("any %s with %x", url, value), send(`{"any":{"type_url":"`+url+`","value":"`+base64.StdEncoding.EncodeToString(value)+`"}}`, ""))
		}
	}
	own := sdk.MustAccAddressFromBech32(contract)
	pack := func(msg sdk.Msg) *codectypes.Any { return must(codectypes.NewAnyWithValue(msg)) }
	pay := bank.NewMsgSend(own, module("other"), stake(3))
	anyOf := func(name string, msg sdk.Msg) {
		packed := pack(msg)
		respond("any with "+name, send(`{"any":{"type_url":"`+packed.TypeUrl+`","value":"`+base64.StdEncoding.EncodeToString(packed.Value)+`"}}`, ""))
	}
	anyOf("a payment", pay)
	anyOf("another's payment", bank.NewMsgSend(module("user"), own, stake(3)))
	anyOf("a vote", govv1.NewMsgVote(own, 1, govv1.OptionYes, ""))
	anyOf("an execution", &wasm.MsgExecuteContract{Sender: contract, Contract: second, Msg: []byte(fine)})
	anyOf("an execution without JSON", &wasm.MsgExecuteContract{Sender: contract, Contract: second, Msg: []byte("{")})
	anyOf("a deposit", govv1.NewMsgDeposit(own, 1, stake(1)))
	for _, inner := range []*codectypes.Any{
		pack(pay), pack(bank.NewMsgSend(module("user"), own, stake(3))), pack(govv1.NewMsgVote(own, 1, govv1.OptionYes, "")), pack(&wasm.MsgExecuteContract{Sender: contract, Contract: second, Msg: []byte(fine)}), {}, {TypeUrl: "/x"}, {TypeUrl: "/cosmos.auth.v1beta1.BaseAccount"}, {TypeUrl: "/cosmos.bank.v1beta1.MsgSend", Value: []byte{0xff}}, {TypeUrl: "/cosmos.bank.v1beta1.MsgSend", Value: []byte{0xfa, 0x06, 1, 'a'}},
	} {
		name := fmt.Sprintf("%s %x", inner.TypeUrl, inner.Value)
		exec := &authz.MsgExec{Grantee: contract, Msgs: []*codectypes.Any{inner}}
		anyOf("exec of "+name, exec)
		anyOf("two execs of "+name, &authz.MsgExec{Grantee: contract, Msgs: []*codectypes.Any{pack(exec)}})
		anyOf("proposal of "+name, &govv1.MsgSubmitProposal{Messages: []*codectypes.Any{inner}, Proposer: contract, InitialDeposit: params.MinDeposit, Title: "Title", Summary: "Summary"})
	}
	for depth, deep := 1, pack(pay); depth < 14; depth++ {
		deep = pack(&authz.MsgExec{Grantee: contract, Msgs: []*codectypes.Any{deep}})
		respond(fmt.Sprintf("any with %d execs", depth), send(`{"any":{"type_url":"`+deep.TypeUrl+`","value":"`+base64.StdEncoding.EncodeToString(deep.Value)+`"}}`, ""))
	}
	inner := func(msg string) string { return strings.TrimSuffix(strings.TrimPrefix(msg, "{"), "}") }
	for i, msg := range []string{valid[1], valid[2], valid[5], valid[13], valid[20], valid[25], `{"custom":null}`, `{"custom":{}}`, `{"custom":{"other":1}}`, `{"custom":1}`, `{"bank":{}}`, `{"ibc":{}}`, `{"wasm":{}}`, `{"staking":{}}`, `{"distribution":{}}`, `{"gov":{}}`, `{"any":{}}`, `{"other":{}}`} {
		respond("only "+msg, send(msg, ""))
		for _, next := range []string{valid[1], valid[2], valid[8], valid[11], valid[13], valid[20], valid[21]} {
			if len(inner(next)) > 0 && inner(next)[:5] != inner(msg)[:5] {
				respond(fmt.Sprintf("several %d %s", i, next), send(`{`+inner(msg)+`,`+inner(next)+`}`, ""))
			}
		}
	}
	for _, msg := range []string{
		`{"any":` + inAny + `,"stargate":` + inAny + `}`, `{"any":null,"stargate":` + inAny + `}`, `{}`, `null`, `[]`, `5`,
		`{"bank":{"send":{"to_address":"` + other + `","amount":[` + one + `]},"burn":{"amount":[` + one + `]}}}`,
		`{"Bank":{"Send":{"To_Address":"` + other + `","Amount":[{"Denom":"stake","AMOUNT":"1"}]}}}`,
		`{"wasm":{"clear_admin":{"contract_addr":"a"},"update_admin":{"contract_addr":"` + second + `","admin":"a"}}}`,
		`{"ibc":{"transfer":{},"close_channel":{}}}`, `{"ibc":{"send_packet":{},"write_acknowledgement":{}}}`,
		`{"staking":{"undelegate":{},"redelegate":{"amount":` + one + `}}}`,
		`{"custom":{"create_denom":{"subdenom":"three"},"mint_tokens":{}}}`, `{"custom":{"change_admin":{},"mint_tokens":{}}}`, `{"custom":{"change_admin":{"denom":"a","new_admin_address":1}}}`,
		`{"custom":{"set_metadata":{"denom":"` + denom + `"}}}`, `{"custom":{"set_metadata":{"denom":"` + denom + `","metadata":{"denom_units":[null,{}],"base":"a"}}}}`,
		`{"wasm":{"execute":{"contract_addr":"` + second + `"}}}`, `{"wasm":{"execute":{"contract_addr":"` + second + `","msg":[123,125]}}}`,
	} {
		respond("odd "+msg, send(msg, ""))
	}
	for _, reply := range []string{`"always"`, `"success"`, `"error"`, `"never"`, `""`, `null`, `"Always"`, `1`} {
		for _, msg := range []string{valid[1], valid[13], `{}`} {
			respond("reply "+reply+" "+msg, `{"ok":{"messages":[{"id":1,"msg":`+msg+`,"reply_on":`+reply+`}]}}`)
		}
	}
	respond("no reply_on", `{"ok":{"messages":[{"id":1,"msg":`+valid[1]+`}]}}`)
	for _, more := range []string{`,"gas_limit":5`, `,"gas_limit":"5"`, `,"gas_limit":-5`, `,"gas_limit":100000`, `,"gas_limit":0`, `,"payload":null`, `,"payload":""`, `,"payload":"YQ=="`, `,"payload":[1,2]`, `,"payload":"Y"`, `,"payload":1`, `,"ID":7`, `,"other":{"a":[1e999]}`} {
		respond("with "+more, send(valid[1], more))
	}
	for _, response := range []string{
		`{}`, `null`, `[]`, `5`, `{"ok":null}`, `{"ok":{}}`, `{"ok":[]}`, `{"error":""}`, `{"error":"no"}`, `{"error":null}`, `{"error":5}`, `{"ok":{},"error":"no"}`, `{"OK":{"DATA":"YQ=="}}`, `{"other":1}`,
		`{"ok":{"data":""}}`, `{"ok":{"data":"YQ=="}}`, `{"ok":{"data":[]}}`, `{"ok":{"data":[97]}}`, `{"ok":{"data":"YQ"}}`, `{"ok":{"data":{}}}`,
		`{"ok":{"attributes":[{"key":"a","value":"b"}]}}`, `{"ok":{"attributes":[{"key":"a"}]}}`, `{"ok":{"attributes":[{}]}}`, `{"ok":{"attributes":[null]}}`, `{"ok":{"attributes":[{"key":"a","value":"b","encrypted":true}]}}`, `{"ok":{"attributes":[{"key":" a ","value":" "}]}}`, `{"ok":{"attributes":[{"key":"_a","value":"b"}]}}`, `{"ok":{"attributes":{}}}`, `{"ok":{"attributes":[{"key":1}]}}`, `{"ok":{"attributes":[{"key":"\ufffd","value":"\u0000"}]}}`,
		`{"ok":{"events":[{"type":"ab","attributes":[]}]}}`, `{"ok":{"events":[{"type":"abc","attributes":[{"key":"a","value":"b"}]}]}}`, `{"ok":{"events":[{"type":"abc"}]}}`, `{"ok":{"events":[{"type":"abc","attributes":null}]}}`, `{"ok":{"events":[{}]}}`, `{"ok":{"events":[null]}}`, `{"ok":{"events":[{"type":"abc","attributes":{}}]}}`, `{"ok":{"events":[{"Type":"abc","Attributes":[{"Key":"a"}]}]}}`,
		`{"ok":{"messages":null}}`, `{"ok":{"messages":[]}}`, `{"ok":{"messages":[null]}}`, `{"ok":{"messages":[{}]}}`, `{"ok":{"messages":{}}}`, `{"ok":{"other":` + strings.Repeat("[", 9990) + strings.Repeat("]", 9990) + `}}`,
	} {
		respond(fmt.Sprintf("response %.200s", response), response)
	}

	// What no message can have, from contracts with these responses
	for i, response := range []string{
		``, `{`, `{"ok":{}}x`, "{\"error\":\"\xff\"}", `{"error":"\ud800"}`, `{"error":"a","error":""}`, `{"error":"a","error":null}`, `{"ok":{"data":"YQ=="},"ok":{}}`, `{"ok":{"data":"YQ=="},"ok":null}`,
		`{"ok":{"attributes":[{"key":"a","value":"b"},{"key":"c","value":"d"}],"attributes":[{"value":"e"}]}}`, `{"ok":{"attributes":[{"key":"a","value":"b"},{"key":"c","value":"d"}],"attributes":[{}],"attributes":[null,{},{"key":"x"}]}}`, `{"ok":{"attributes":[{"key":"a"}],"attributes":[],"attributes":[{}]}}`,
		`{"ok":{"events":[{"type":"abc","attributes":[{"key":"a"}]}],"events":[{"attributes":[{}]}]}}`, `{"ok":{"events":[{"type":"abc","attributes":[{"key":"a"}]}],"events":[{"type":"abcd"}]}}`,
		`{"ok":{"messages":[{"id":3,"msg":` + valid[0] + `,"reply_on":"always","payload":"YQ=="}],"messages":[{"msg":{}}]}}`, `{"ok":{"messages":[{"id":3,"msg":{},"reply_on":"always","payload":"YQ==","gas_limit":7}],"messages":[{"payload":[null,1],"gas_limit":null}]}}`,
		`{"ok":{"messages":[{"msg":{"bank":{"burn":{"amount":[` + one + `]}},"bank":{"send":{}}},"reply_on":"always"}]}}`, `{"ok":{"messages":[{"msg":{"gov":{"vote":{"option":"yes","option":null}}},"reply_on":"always"}]}}`, `{"ok":{"messages":[{"msg":{"gov":{"vote":{"option":"yes"},"vote":null}},"reply_on":"always"}]}}`,
		`{"ok":{"messages":[{"msg":{"custom":{"mint_tokens":{"amount":"1","amount":"x"}}},"reply_on":"always"}]}}`,
		`{"ok":{"messages":[{},{"payload":"` + strings.Repeat("YWFh", 43691) + `"}]}}`,
	} {
		name := fmt.Sprintf("%d %.200q", i, response)
		address := put(name, echo(response), nil)
		after("execute it", &wasm.MsgExecuteContract{Sender: user, Contract: address, Msg: []byte("{}")})
		after("migrate to it", &wasm.MsgMigrateContract{Sender: user, Contract: address, CodeID: code, Msg: []byte("{}")})
	}

	random := rand.New(rand.NewSource(int64(number("SEED", 1))))
	for i := range number("CASES", 400) {
		respond(fmt.Sprintf("random %d", i), randomResponse(t, random, valid, send))
	}

	// wasmvm lets a call have 32,768 iterators.
	for _, iterators := range []int{1, 32768, 32769} {
		name := fmt.Sprintf("%d iterators", iterators)
		address := put(name, scanner(iterators), nil)
		after(name, &wasm.MsgExecuteContract{Sender: user, Contract: address, Msg: []byte("{}")})
		respond(name+" in a submessage", send(`{"wasm":{"execute":{"contract_addr":"`+address+`","msg":"e30=","funds":[]}}}`, ""))
	}

	// A contract that calls itself runs out of stack or, with a limit, of gas.
	for _, locals := range []int{1, 7, 29, 60, 100} {
		name := fmt.Sprintf("itself with %d locals", locals)
		wasmCode := runner(locals, nil, func(self byte) []byte {
			return []byte{0x20, 0, 0x20, 1, 0x20, 2, 0x10, self, 0x1a}
		})
		address := put(name, wasmCode, nil)
		after(name, &wasm.MsgExecuteContract{Sender: user, Contract: address, Msg: []byte("{}")})
		message := `{"wasm":{"execute":{"contract_addr":"` + address + `","msg":"e30=","funds":[]}}}`
		respond(name+" in a submessage", send(message, ""))
		respond(name+" with little gas", send(message, `,"gas_limit":70000`))
	}
	// Modules that start with something have no gas for it.
	for i, start := range [][]byte{{}, join(i32(0), i32(0), i32(1), []byte{0x10, 0, 0x1a}), {0x03, 0x40, 0x0c, 0, 0x0b}, {0}} {
		name := []string{"nothing", "a host call", "a loop", "a trap"}[i]
		code++
		after("store what starts with "+name, &wasm.MsgStoreCode{Sender: user, WASMByteCode: runner(1, start, func(byte) []byte { return nil })})
		after("instantiate what starts with "+name, &wasm.MsgInstantiateContract{Sender: user, CodeID: code, Label: "a", Msg: []byte("{}")})
		respond("instantiate in a submessage what starts with "+name, send(fmt.Sprintf(`{"wasm":{"instantiate":{"code_id":%d,"msg":"e30=","funds":[],"label":"a"}}}`, code), ""))
	}
	r.save()
}

func number(name string, otherwise int) int {
	if value := os.Getenv(name); value != "" {
		return must(strconv.Atoi(value))
	}
	return otherwise
}

// randomResponse changes some valid messages.
func randomResponse(t *testing.T, random *rand.Rand, valid []string, send func(string, string) string) string {
	var msg, response interface{}
	decode := func(text string, to *interface{}) {
		decoder := json.NewDecoder(strings.NewReader(text))
		decoder.UseNumber()
		require.NoError(t, decoder.Decode(to))
	}
	decode(valid[random.Intn(len(valid))], &msg)
	if random.Intn(3) == 0 {
		var next interface{}
		decode(valid[random.Intn(len(valid))], &next)
		maps.Copy(msg.(map[string]interface{}), next.(map[string]interface{}))
	}
	msg = mutate(random, 25, msg)
	text := send(string(must(json.Marshal(msg))), `,"payload":"YQ==","gas_limit":5000000`)
	if random.Intn(3) == 0 {
		decode(text, &response)
		text = string(must(json.Marshal(mutate(random, 40, response))))
	}
	return text
}

// mutate changes about one in `rarity` parts of a JSON value.
func mutate(random *rand.Rand, rarity int, value interface{}) interface{} {
	if random.Intn(rarity) == 0 {
		others := []interface{}{nil, "", "a", "1", "yes", "never", 0, 1, -1, json.Number("1.5"), json.Number("18446744073709551616"), true, []interface{}{}, []interface{}{nil}, []interface{}{1, 2}, map[string]interface{}{}, []interface{}{map[string]interface{}{}}}
		return others[random.Intn(len(others))]
	}
	switch value := value.(type) {
	case map[string]interface{}:
		out := map[string]interface{}{}
		for _, name := range slices.Sorted(maps.Keys(value)) {
			inner := mutate(random, rarity, value[name])
			switch random.Intn(4 * rarity) {
			case 0:
			case 1, 2:
				out[strings.ToUpper(name)] = inner
			case 3:
				out[name+"x"] = inner
			default:
				out[name] = inner
			}
		}
		return out
	case []interface{}:
		out := []interface{}{}
		for _, item := range value {
			out = append(out, mutate(random, rarity, item))
			if random.Intn(rarity) == 0 {
				out = append(out, item)
			}
		}
		return out
	default:
		return value
	}
}
