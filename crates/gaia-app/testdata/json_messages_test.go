// Writes json_messages.json, which src/interchain/json_tests.rs reads: which
// messages in JSON Gaia accepts for an interchain account. In a checkout of Gaia
// v29.2.1, put this file, json_types_test.go, recorder_test.go and
// client_code_test.go into a directory of their own below app/ and run
//
//	OUT=<path of json_messages.json> go test -run JSONMessages ./app/<directory>/
//
// CASES is the number of random cases, and SEED makes others.
package clientcode

import (
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"math/rand"
	"os"
	"slices"
	"sort"
	"strconv"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"

	"github.com/cosmos/gogoproto/proto"

	errorsmod "cosmossdk.io/errors"

	sdk "github.com/cosmos/cosmos-sdk/types"

	icatypes "github.com/cosmos/ibc-go/v10/modules/apps/27-interchain-accounts/types"
)

type jsonCase struct {
	Data []byte `json:"data"`
	// The encoded messages, of which one can be null
	Messages []*jsonMessage `json:"messages"`
	Error    string         `json:"error,omitempty"`
	Panic    string         `json:"panic,omitempty"`
}

type jsonMessage struct {
	URL   string `json:"url"`
	Value []byte `json:"value"`
}

// Makes JSON for a type, that is odd with a probability.
type jsonMaker struct {
	*rand.Rand
	types jsonTypes
	urls  []string
	// By interface
	known map[string][]string
	odd   float64
	key   string
}

func (m *jsonMaker) isOdd() bool { return m.Float64() < m.odd }

func pick[T any](m *jsonMaker, all ...T) T { return all[m.Intn(len(all))] }

func quote(text string) string {
	bz, _ := json.Marshal(text)
	return string(bz)
}

func (m *jsonMaker) any(field string, depth int) string {
	kind := map[string]string{
		"pubkey": "cosmos.crypto.PubKey", "public_key": "cosmos.crypto.PubKey", "public_keys": "cosmos.crypto.PubKey", "pub_key": "cosmos.crypto.PubKey",
		"authorization": "cosmos.authz.v1beta1.Authorization", "content": "cosmos.gov.v1beta1.Content",
		"allowance": "cosmos.feegrant.v1beta1.FeeAllowanceI", "evidence": "cosmos.evidence.v1beta1.Evidence",
		"client_state": "ibc.core.client.v1.ClientState", "consensus_state": "ibc.core.client.v1.ConsensusState",
		"client_message": "ibc.core.client.v1.ClientMessage", "header": "ibc.core.client.v1.ClientMessage",
		"msgs": sdk.MsgInterfaceProtoName, "messages": sdk.MsgInterfaceProtoName,
	}[field]
	url := pick(m, m.urls...)
	if names := m.known[kind]; len(names) > 0 && !m.isOdd() {
		url = pick(m, names...)
	}
	if m.isOdd() {
		url = pick(m, "", "/", "/x", strings.TrimPrefix(url, "/"), "type.googleapis.com"+url, "/cosmos.bank.v1beta1.MsgSendResponse", "/google.protobuf.Any", "/google.protobuf.Duration")
	}
	members := []string{`"@type":` + quote(url)}
	if m.isOdd() {
		members[0] = pick(m, `"@type":null`, `"@type":1`, `"type":"x"`, `"@type":"/x",`+members[0], members[0]+`,"value":"eA=="`)
	}
	members = append(members, m.fields(strings.TrimPrefix(url, "/"), depth)...)
	return m.object(members)
}

func (m *jsonMaker) object(members []string) string {
	if m.isOdd() {
		m.Shuffle(len(members), func(i, j int) { members[i], members[j] = members[j], members[i] })
	}
	return "{" + strings.Join(members, pick(m, ",", ",", ", ")) + "}"
}

func (m *jsonMaker) fields(name string, depth int) []string {
	members := []string{}
	for _, field := range m.types.Messages[name] {
		if field.Members != nil {
			if m.Intn(5) > 0 {
				chosen := pick(m, field.Members...)
				members = append(members, quote(chosen.Name)+":"+m.value(chosen.Shape, chosen, depth))
			}
			if m.isOdd() {
				members = append(members, quote(field.Name)+":"+pick(m, "null", "1", "{}"))
			}
			continue
		}
		value := m.value(field.Shape, field, depth)
		name := field.Name
		if m.isOdd() {
			switch m.Intn(5) {
			case 0:
				continue
			case 1:
				if field.JSONName != "" {
					name = field.JSONName
				}
			case 2:
				members = append(members, quote(name)+":"+m.value(field.Shape, field, depth))
			case 3:
				name = strings.ToUpper(name)
			case 4:
				if field.JSONName != "" {
					members = append(members, quote(field.JSONName)+":"+m.value(field.Shape, field, depth))
				}
			}
		}
		members = append(members, quote(name)+":"+value)
	}
	if m.isOdd() {
		members = append(members, pick(m, `"":1`, `"XXX_unrecognized":""`, `"other":null`))
	}
	return members
}

func (m *jsonMaker) value(shape string, field jsonField, depth int) string {
	if m.isOdd() {
		return pick(m, "null", "null", "null", "1", "-1", "0", "5", `""`, `"x"`, "true", "[]", "[null]", "{}", `"1"`, "1.0", "1e2", "-0", `"-0"`, `"01"`, `" 1"`, `"null"`, `"\u0031"`, "[1]", `[""]`)
	}
	if inner, ok := strings.CutPrefix(shape, "* "); ok {
		if depth <= 0 || m.Intn(4) == 0 {
			return "null"
		}
		return m.value(inner, field, depth)
	}
	if inner, ok := strings.CutPrefix(shape, "[ "); ok {
		items := []string{}
		if depth > 0 {
			for range m.Intn(4) {
				if inner[0] == '*' && !m.isOdd() {
					items = append(items, m.value(inner[2:], field, depth-1))
				} else {
					items = append(items, m.value(inner, field, depth-1))
				}
			}
		}
		return "[" + strings.Join(items, ",") + "]"
	}
	if name, ok := strings.CutPrefix(shape, "M:"); ok {
		return m.object(m.fields(name, depth-1))
	}
	often := m.Float64() < 0.9
	if m.odd > 0 {
		often = m.Float64() < 1-m.odd
	}
	digits := func(bits int) string {
		if m.Intn(3) == 0 {
			return "0"
		}
		return strconv.FormatUint(m.Uint64()>>(64-uint(1+m.Intn(bits))), 10)
	}
	switch shape {
	case "Any":
		return m.any(field.Name, depth-1)
	case "Time":
		if often {
			return quote(pick(m, "2024-02-29T01:02:03Z", "1970-01-01T00:00:00Z", "0001-01-01T00:00:00Z", "9999-12-31T23:59:59.999999999Z", "2024-01-01T00:00:00.100Z", "2024-01-01T00:00:00.000120Z", "2024-01-01T00:00:00.000000001Z"))
		}
		return pick(m, `"2024-01-01T00:00:00.1Z"`, `"2024-01-01T00:00:00+00:00"`, `"2024-01-01T01:00:00+01:00"`, `"2023-02-29T00:00:00Z"`, `"0000-12-31T00:00:00Z"`, `"9999-12-31T23:59:59-01:00"`, `"2024-01-01T00:00:00.1234567891Z"`, `"2024-01-01T24:00:00Z"`, `"2024-01-01 00:00:00Z"`, `"2024-01-01T00:00:00,100Z"`, `"2024-01-01T00:00:60Z"`, `"2024-01-01T0:00:00Z"`)
	case "Duration":
		if often {
			return quote(pick(m, "0s", "1s", "-1s", "1.500s", "-0.500s", "86400s", "0.000001s", "0.000000001s", "9223372036.854775807s", "-9223372036.854775808s"))
		}
		return pick(m, `"1.5s"`, `"1m"`, `"0"`, `"1"`, `"+1s"`, `"9223372036.854775808s"`, `"-0s"`, `"1.000s"`, `".5s"`, `"1h1s"`, `"1.0000000001s"`)
	case "bytes":
		if often {
			bz := make([]byte, m.Intn(40))
			m.Read(bz)
			if len(bz) == 0 {
				return pick(m, "null", "null", "null", `""`)
			}
			return quote(base64.StdEncoding.EncodeToString(bz))
		}
		return pick(m, `"eA"`, `"eA="`, `"eB=="`, `"e\nA=="`, `"e A=="`, `"-_=="`, `[1,2]`, `[256]`, `"eA==eA=="`, `[]`, `[null]`)
	case "J:types.RawContractMessage":
		return pick(m, "{}", `{"a":{"b":[1,2.50,"c"]}}`, `{ "a" : "<&>" }`, "null", `""`, "1e5", `{"b":1,"a":2}`, `{"a":1,"a":2}`, `"é\u2028`+"\u2028"+`"`, `"\u00e9\n\/"`, "[ ]", "true", pick(m, "1", "1e999", "-0", `"\ud800"`, "\"\xff\"", `{"\u0061":1,"a":1}`, `"\\"`, `"\" "`))
	case "J:bytes.HexBytes":
		return pick(m, `""`, `"AB01"`, `"FF"`, `"FF"`, `"ab"`, `"A"`, `"XX"`)
	case "AccessType":
		return pick(m, `"Unspecified"`, `"Nobody"`, `"Everybody"`, `"AnyOfAddresses"`, `"AnyOfAddresses"`, pick(m, `"nobody"`, "3", `"ACCESS_TYPE_NOBODY"`, `"\u004eobody"`))
	case "C:math.Int":
		if often {
			return quote(pick(m, "", "-") + strings.TrimLeft(digits(64), "0") + pick(m, "1", "10", "5"))
		}
		return pick(m, `"0"`, `"-0"`, `"0x10"`, `"1_0"`, `"+1"`, `"010"`, `"115792089237316195423570985008687907853269984665640564039457584007913129639935"`, `"115792089237316195423570985008687907853269984665640564039457584007913129639936"`, `"1.0"`, `" 1"`, "1", `"\u0031"`)
	case "C:math.LegacyDec":
		if often {
			return quote(pick(m, "0.000000000000000000", "1.000000000000000000", "0.050000000000000000", "-1.500000000000000000", "123456789.123456789123456789"))
		}
		return pick(m, `"1"`, `"1.0"`, `".5"`, `"1."`, `"-0.000000000000000000"`, `"1.0000000000000000000"`, `"+1.000000000000000000"`, `"01.000000000000000000"`, `"66749594872528440074844428317798503581334516323645399060845050244444366430645.017188217565216767"`, `"66749594872528440074844428317798503581334516323645399060845050244444366430646.000000000000000000"`)
	case "C:secp256r1.ecdsaPK":
		if often {
			return quote(m.key)
		}
		return pick(m, `"AAAA"`, "12", "[]", "{}", "1", `"`+strings.TrimRight(m.key, "=")+`"`, "true", `"`+strings.Replace(m.key, "A", "B", 1)+`"`)
	case "bool":
		return pick(m, "true", "false")
	case "int32":
		if names := m.types.Enums[field.Enum]; names != nil && m.Intn(20) > 0 {
			all := []string{}
			for name := range names {
				all = append(all, name)
			}
			sort.Strings(all)
			return quote(pick(m, all...))
		}
		return pick(m, "", "-") + digits(32)
	case "uint32":
		return digits(33)
	case "int64":
		return quote(pick(m, "", "", "-") + digits(64))
	case "uint64":
		return quote(digits(64))
	case "string":
		if often {
			return quote(pick(m, "", "", "a", "cosmos1", "stake", "é\n\u2028<", "\U0001f600"))
		}
		return pick(m, `"\u0061"`, `"\ud800"`, "\"\xff\"", `"\ud83d\ude00"`, `"\u0000"`, "1")
	}
	panic(shape)
}

func TestJSONMessages(t *testing.T) {
	app, _ := setup(t)
	number := func(name string, other int) int {
		if value := os.Getenv(name); value != "" {
			n, err := strconv.Atoi(value)
			require.NoError(t, err)
			return n
		}
		return other
	}
	m := &jsonMaker{Rand: rand.New(rand.NewSource(int64(number("SEED", 1)))), types: jsonTypesOf(t, app), known: map[string][]string{}}
	for url := range m.types.URLs {
		m.urls = append(m.urls, url)
	}
	sort.Strings(m.urls)
	for _, name := range app.InterfaceRegistry().ListAllInterfaces() {
		urls := app.InterfaceRegistry().ListImplementations(name)
		slices.Sort(urls)
		m.known[name] = urls
	}
	// The curve's generator
	generator, err := hex.DecodeString("036b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296")
	require.NoError(t, err)
	m.key = base64.StdEncoding.EncodeToString(generator)

	cases := []jsonCase{}
	count := map[string]int{}
	add := func(data string) {
		c := jsonCase{Data: []byte(data)}
		func() {
			defer func() {
				if r := recover(); r != nil {
					c.Panic = fmt.Sprint(r)
				}
			}()
			msgs, err := icatypes.DeserializeCosmosTx(app.AppCodec(), c.Data, icatypes.EncodingProto3JSON)
			if err != nil {
				codespace, code, _ := errorsmod.ABCIInfo(err, false)
				c.Error = fmt.Sprintf("%s %d", codespace, code)
				return
			}
			c.Messages = []*jsonMessage{}
			for _, msg := range msgs {
				if msg == nil {
					c.Messages = append(c.Messages, nil)
					continue
				}
				value, err := proto.Marshal(msg)
				require.NoError(t, err)
				c.Messages = append(c.Messages, &jsonMessage{URL: sdk.MsgTypeURL(msg), Value: value})
			}
		}()
		switch {
		case c.Panic != "":
			count["panic: "+c.Panic]++
		case c.Error != "":
			count[c.Error]++
		default:
			count["fine"]++
		}
		cases = append(cases, c)
	}
	for _, data := range []string{"", " ", "x", "null", "{}", "[]", `{"messages":null}`, `{"messages":[]}`, ` { "messages" : [ ] } `, `{"messages":[]} x`, `{"messages":[]} {}`, `{"messages":[null]}`, `{"messages":[null,null]}`, `{"messages":[{}]}`, `{"messages":[1]}`, `{"messages":{}}`, `{"messages":[],"messages":[]}`, `{"messages":[1],"messages":[]}`, `{"messages":[],"x":1}`, `{"Messages":[]}`, "\ufeff{}", `{"messages":[}`} {
		add(data)
	}
	// Each type alone, as it should be and with the null that makes Go panic
	for _, url := range m.urls {
		for range 3 {
			fields := append([]string{`"@type":` + quote(url)}, m.fields(strings.TrimPrefix(url, "/"), 3)...)
			add(`{"messages":[` + m.object(fields) + `]}`)
		}
		for _, field := range m.types.Messages[strings.TrimPrefix(url, "/")] {
			for _, value := range []string{"null", "[null]", "5"} {
				add(fmt.Sprintf(`{"messages":[{"@type":%q,%q:%s}]}`, url, field.Name, value))
			}
		}
	}
	for range number("CASES", 1500) {
		m.odd = pick(m, 0, 0, 0.01, 0.05, 0.3)
		messages := []string{}
		for range pick(m, 1, 1, 1, 2) {
			messages = append(messages, m.any("messages", 1+m.Intn(5)))
		}
		if m.isOdd() {
			messages = append(messages, "null")
		}
		add(`{"messages":[` + strings.Join(messages, ",") + `]}`)
	}
	t.Log(len(cases), "cases", count)
	bz, err := json.Marshal(cases)
	require.NoError(t, err)
	require.NoError(t, os.WriteFile(os.Getenv("OUT"), append(bz, '\n'), 0o600))
}
