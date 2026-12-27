// Writes transactions.json, which src/tx_tests.rs reads: which transactions
// Gaia can decode. In a checkout of Gaia v29.2.1, put this file,
// json_messages_test.go, json_types_test.go, recorder_test.go and
// client_code_test.go into a directory of their own below app/ and run
//
//	OUT=<path of transactions.json> go test -run Transactions ./app/<directory>/
//
// CASES is the number of random cases, and SEED makes others.
package clientcode

import (
	"context"
	"crypto/sha256"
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
	"time"

	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/encoding/protowire"

	"github.com/cosmos/gogoproto/proto"

	signingv1beta1 "cosmossdk.io/api/cosmos/tx/signing/v1beta1"
	errorsmod "cosmossdk.io/errors"
	txsigning "cosmossdk.io/x/tx/signing"

	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
	"github.com/cosmos/cosmos-sdk/types/tx"
	"github.com/cosmos/cosmos-sdk/types/tx/signing"

	authsigning "github.com/cosmos/cosmos-sdk/x/auth/signing"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"

	icatypes "github.com/cosmos/ibc-go/v10/modules/apps/27-interchain-accounts/types"
	connectiontypes "github.com/cosmos/ibc-go/v10/modules/core/03-connection/types"
	commitmenttypes "github.com/cosmos/ibc-go/v10/modules/core/23-commitment/types"
)

type txCase struct {
	Tx []byte `json:"tx"`
	// The encoded messages
	Messages []jsonMessage `json:"messages"`
	Error    string        `json:"error,omitempty"`
	// Of the messages' ValidateBasic, or because there is no handler
	Invalid string `json:"invalid,omitempty"`
	// Their hex, or "error"
	Signers string `json:"signers,omitempty"`
	// The start of the hash of what an amino JSON signature signs, "error" or
	// "panic"
	Amino string `json:"amino,omitempty"`
	// With JSON=1, what it signs or the error
	AminoText string `json:"amino_text,omitempty"`
}

// mutate changes some bytes, or fields at any depth.
func (m *jsonMaker) mutate(bz []byte) []byte {
	bz = slices.Clone(bz)
	at := m.Intn(len(bz) + 1)
	field := func() []byte {
		number := pick(m, protowire.Number(1+m.Intn(12)), 1023, 1024, 2047, 5000, 1<<29-1)
		out := protowire.AppendTag(nil, number, pick(m, protowire.VarintType, protowire.BytesType, protowire.BytesType, protowire.Fixed32Type, protowire.Fixed64Type, protowire.StartGroupType, protowire.EndGroupType))
		return append(out, pick(m, "", "\x00", "\x01a", "\x05", "\xff\xff\xff\xff\xff\xff\xff\xff\xff\x01", "\x80\x00", "\x02\x0a\x00")...)
	}
	switch m.Intn(6) {
	case 0:
		if at < len(bz) {
			bz[at] = byte(m.Intn(256))
		}
	case 1:
		return bz[:at]
	case 2:
		return slices.Insert(bz, at, byte(m.Intn(256)))
	case 3:
		return append(bz, field()...)
	case 4:
		return append(field(), bz...)
	case 5:
		// In one of its fields
		start := 0
		for start < len(bz) {
			number, kind, n := protowire.ConsumeTag(bz[start:])
			if n < 0 {
				break
			}
			size := protowire.ConsumeFieldValue(number, kind, bz[start+n:])
			if size < 0 {
				break
			}
			end := start + n + size
			if kind == protowire.BytesType && m.Intn(3) > 0 {
				inner, _ := protowire.ConsumeBytes(bz[start+n:])
				changed := protowire.AppendBytes(protowire.AppendTag(nil, number, kind), m.mutate(inner))
				return slices.Concat(bz[:start], changed, bz[end:])
			}
			start = end
		}
	}
	return bz
}

func TestTransactions(t *testing.T) {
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
	m.key = "A2sX0fLhLEJH+Lzm5WOkQPJ3A32BLeszoPShOUXYmMKW"
	for url := range m.types.URLs {
		m.urls = append(m.urls, url)
	}
	sort.Strings(m.urls)
	for _, name := range app.InterfaceRegistry().ListAllInterfaces() {
		urls := app.InterfaceRegistry().ListImplementations(name)
		slices.Sort(urls)
		m.known[name] = urls
	}
	cases := []txCase{}
	count := map[string]int{}
	codeOf := func(err error) string {
		codespace, code, _ := errorsmod.ABCIInfo(err, false)
		return fmt.Sprintf("%s %d", codespace, code)
	}
	invalid := func(msgs []sdk.Msg) (result string) {
		defer func() {
			if r := recover(); r != nil {
				result = "panic"
			}
		}()
		for _, msg := range msgs {
			if m, ok := msg.(sdk.HasValidateBasic); ok {
				if err := m.ValidateBasic(); err != nil {
					return codeOf(err)
				}
			}
		}
		for _, msg := range msgs {
			if app.MsgServiceRouter().Handler(msg) == nil {
				return "no handler"
			}
		}
		return ""
	}
	amino := func(decoded sdk.Tx, c *txCase) {
		if decoded.(interface{ GetProtoTx() *tx.Tx }).GetProtoTx().AuthInfo.Fee == nil {
			return // The ante handler has already refused it.
		}
		defer func() {
			if r := recover(); r != nil {
				c.Amino, c.AminoText = "panic", fmt.Sprint(r)
			}
		}()
		signers, err := decoded.(authsigning.SigVerifiableTx).GetSigners()
		c.Signers = fmt.Sprintf("%x", signers)
		if err != nil {
			c.Signers = "error"
		}
		signer := txsigning.SignerData{Address: "a", ChainID: "gaia-app", AccountNumber: 1, Sequence: 2}
		data := decoded.(authsigning.V2AdaptableTx).GetSigningTxData()
		bz, err := app.GetTxConfig().SignModeHandler().GetSignBytes(context.Background(), signingv1beta1.SignMode_SIGN_MODE_LEGACY_AMINO_JSON, signer, data)
		if err != nil {
			c.Amino, c.AminoText = "error", err.Error()
			return
		}
		hash := sha256.Sum256(bz)
		c.Amino, c.AminoText = hex.EncodeToString(hash[:8]), string(bz)
	}
	add := func(bz []byte) {
		c := txCase{Tx: bz}
		decoded, err := app.GetTxConfig().TxDecoder()(bz)
		if err != nil {
			c.Error = codeOf(err)
			count[c.Error]++
		} else {
			count["decoded"]++
			c.Messages = []jsonMessage{}
			c.Invalid = invalid(decoded.GetMsgs())
			count["decoded, then "+c.Invalid]++
			amino(decoded, &c)
			if os.Getenv("JSON") == "" {
				c.AminoText = ""
			}
			if c.Amino == "error" || c.Amino == "panic" {
				count["signs: "+c.Amino]++
			}
			for _, msg := range decoded.GetMsgs() {
				value, err := proto.Marshal(msg)
				require.NoError(t, err)
				c.Messages = append(c.Messages, jsonMessage{URL: sdk.MsgTypeURL(msg), Value: append([]byte{}, value...)})
			}
		}
		cases = append(cases, c)
	}
	fromJSON := func(text string) (made icatypes.CosmosTx, err error) {
		defer func() {
			// A list with a null
			if r := recover(); r != nil {
				err = fmt.Errorf("panic: %v", r)
			}
		}()
		err = app.AppCodec().UnmarshalJSON([]byte(text), &made)
		return made, err
	}
	// Any message, without what only JSON can be wrong in
	message := func(url string) *codectypes.Any {
		if m.types.URLs[url].IgnoresBytes {
			value := []byte{}
			for m.Intn(3) > 0 {
				number := protowire.Number(1 + m.Intn(20))
				if m.Intn(2) == 0 {
					value = protowire.AppendVarint(protowire.AppendTag(value, number, protowire.VarintType), pick(m, uint64(0), 1, 1<<63))
				} else {
					value = protowire.AppendString(protowire.AppendTag(value, number, protowire.BytesType), "a")
				}
			}
			return &codectypes.Any{TypeUrl: url, Value: value}
		}
		for {
			fields := append([]string{`"@type":` + quote(url)}, m.fields(strings.TrimPrefix(url, "/"), 1+m.Intn(4))...)
			made, err := fromJSON(`{"messages":[{` + strings.Join(fields, ",") + `}]}`)
			if err == nil {
				return made.Messages[0]
			} else if strings.Contains(err.Error(), "no concrete type registered") || strings.Contains(err.Error(), "limit exceeded") || strings.Contains(err.Error(), "max depth") {
				return &codectypes.Any{TypeUrl: url}
			}
		}
	}
	wrap := func(messages ...*codectypes.Any) []byte {
		body := &tx.TxBody{Messages: messages, Memo: pick(m, "", "a"), TimeoutHeight: pick(m, uint64(0), 5), Unordered: m.Intn(8) == 0}
		if m.Intn(8) == 0 {
			timeout := pick(m, time.Unix(5, 6).UTC(), time.Unix(0, 0).UTC(), time.Time{})
			body.TimeoutTimestamp = &timeout
		}
		if m.Intn(8) == 0 {
			body.ExtensionOptions = append(body.ExtensionOptions, message(pick(m, m.known["cosmos.tx.v1beta1.TxExtensionOptionI"]...)))
		}
		auth := &tx.AuthInfo{Fee: &tx.Fee{GasLimit: 1}}
		if m.Intn(2) == 0 {
			key := message(pick(m, m.known["cosmos.crypto.PubKey"]...))
			mode := &tx.ModeInfo{Sum: &tx.ModeInfo_Single_{Single: &tx.ModeInfo_Single{Mode: signing.SignMode_SIGN_MODE_DIRECT}}}
			for range pick(m, 0, 0, 1, 6) {
				mode = &tx.ModeInfo{Sum: &tx.ModeInfo_Multi_{Multi: &tx.ModeInfo_Multi{ModeInfos: []*tx.ModeInfo{mode}}}}
			}
			auth.SignerInfos = append(auth.SignerInfos, &tx.SignerInfo{PublicKey: key, ModeInfo: mode, Sequence: 1})
		}
		bodyBytes, err := body.Marshal()
		require.NoError(t, err)
		authBytes, err := auth.Marshal()
		require.NoError(t, err)
		if m.odd > 0 {
			for range m.Intn(3) {
				if m.Intn(4) == 0 {
					authBytes = m.mutate(authBytes)
				} else {
					bodyBytes = m.mutate(bodyBytes)
				}
			}
		}
		bz, err := (&tx.TxRaw{BodyBytes: bodyBytes, AuthInfoBytes: authBytes, Signatures: [][]byte{{1}}}).Marshal()
		require.NoError(t, err)
		if m.odd > 0 && m.Intn(10) == 0 {
			bz = m.mutate(bz)
		}
		return bz
	}
	msgs := m.known[sdk.MsgInterfaceProtoName]
	add([]byte{})
	add([]byte("x"))
	add(wrap())
	for _, url := range []string{"", "/", "/x", "/celestia.blob.v1.MsgPayForBlobs", "/hyperlane.warp.v1.MsgRemoteTransfer", "/cosmos.crisis.v1beta1.MsgVerifyInvariant"} {
		add(wrap(&codectypes.Any{TypeUrl: url}))
		exec, err := proto.Marshal(&icatypes.CosmosTx{Messages: []*codectypes.Any{{TypeUrl: url}}})
		require.NoError(t, err)
		// Its messages are the second field of MsgExec
		exec[0] = 0x12
		add(wrap(&codectypes.Any{TypeUrl: "/cosmos.authz.v1beta1.MsgExec", Value: exec}))
	}
	for _, url := range m.urls {
		add(wrap(message(url)))
	}
	// The limits of ibc-go v10, with other mistakes before and after
	signer := authtypes.NewModuleAddress("gov").String()
	features := func(n int) *connectiontypes.Version {
		return connectiontypes.NewVersion("1", slices.Repeat([]string{"a"}, n))
	}
	pack := func(msg sdk.Msg) *codectypes.Any {
		packed, err := codectypes.NewAnyWithValue(msg)
		require.NoError(t, err)
		return packed
	}
	for _, signer := range []string{signer, "a"} {
		for _, client := range []string{"07-tendermint-1", "09-localhost", ""} {
			for _, versions := range [][]*connectiontypes.Version{
				nil, {features(1)}, {features(100)}, {features(101)}, {features(1), features(101)},
				{connectiontypes.NewVersion(" ", features(101).Features)},
				{connectiontypes.NewVersion("1", append(features(101).Features, " "))},
				slices.Repeat([]*connectiontypes.Version{features(1)}, 100),
				slices.Repeat([]*connectiontypes.Version{features(1)}, 101),
				slices.Repeat([]*connectiontypes.Version{features(101)}, 101),
			} {
				counterparty := connectiontypes.NewCounterparty("07-tendermint-2", "connection-1", commitmenttypes.NewMerklePrefix([]byte("ibc")))
				try := &connectiontypes.MsgConnectionOpenTry{ClientId: client, Counterparty: counterparty, CounterpartyVersions: versions, ProofInit: []byte("a"), Signer: signer}
				add(wrap(pack(try)))
				try.PreviousConnectionId = "connection-3"
				add(wrap(pack(try)))
				if len(versions) > 0 {
					ack := &connectiontypes.MsgConnectionOpenAck{ConnectionId: "connection-0", CounterpartyConnectionId: "connection-1", Version: versions[len(versions)-1], ProofTry: []byte("a"), Signer: signer}
					add(wrap(pack(ack)))
					counterparty.ConnectionId = ""
					add(wrap(pack(&connectiontypes.MsgConnectionOpenInit{ClientId: client, Counterparty: counterparty, Version: ack.Version, Signer: signer})))
				}
			}
		}
	}
	for range number("CASES", 2500) {
		m.odd = pick(m, 0, 0.01, 0.01)
		messages := []*codectypes.Any{message(pick(m, msgs...))}
		if m.Intn(5) == 0 {
			messages = append(messages, message(pick(m, m.urls...)))
		}
		add(wrap(messages...))
	}
	t.Log(len(cases), "cases", count)
	bz, err := json.Marshal(cases)
	require.NoError(t, err)
	require.NoError(t, os.WriteFile(os.Getenv("OUT"), append(bz, '\n'), 0o600))
}
