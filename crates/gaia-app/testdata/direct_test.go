// Compare direct signing with the Cosmos SDK selected by Gaia v29.2.1.
// From that Go checkout run
//
//	CASES_JSON=/path/to/transactions.json OUT=/path/to/direct.json \
//	  go test /path/to/direct_test.go
//
// This uses the original body and authentication fields of every transaction
// Gaia decoded. The auxiliary signer has a separate payer and a nonempty tip
// to exercise the distinction between the old and current handlers.
package clientcode

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"hash"
	"os"
	"testing"

	tx "cosmossdk.io/api/cosmos/tx/v1beta1"
	"cosmossdk.io/x/tx/signing"
	"cosmossdk.io/x/tx/signing/direct"
	"cosmossdk.io/x/tx/signing/directaux"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/anypb"
)

func TestDirectSignDocuments(t *testing.T) {
	var cases []struct {
		Tx       []byte
		Messages []json.RawMessage
	}
	encoded, err := os.ReadFile(os.Getenv("CASES_JSON"))
	if err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(encoded, &cases); err != nil {
		t.Fatal(err)
	}
	signer := signing.SignerData{
		Address: "signer", ChainID: "cosmoshub-4", AccountNumber: 1 << 20, Sequence: 17,
		PubKey: &anypb.Any{TypeUrl: "/example.PublicKey", Value: []byte{1, 2, 3}},
	}
	standard := direct.SignModeHandler{}
	auxiliary := directaux.SignModeHandler{}
	write := func(out hash.Hash, handler signing.SignModeHandler, data signing.TxData) {
		raw, err := handler.GetSignBytes(context.Background(), signer, data)
		if err != nil {
			t.Fatal(err)
		}
		// One fixed-size record per transaction keeps the boundaries distinct.
		digest := sha256.Sum256(raw)
		out.Write(digest[:])
	}
	directHash, auxHash := sha256.New(), sha256.New()
	count := 0
	for _, c := range cases {
		if c.Messages == nil {
			continue
		}
		var raw tx.TxRaw
		if err := proto.Unmarshal(c.Tx, &raw); err != nil {
			t.Fatal(err)
		}
		data := signing.TxData{BodyBytes: raw.BodyBytes, AuthInfoBytes: raw.AuthInfoBytes,
			AuthInfo: &tx.AuthInfo{Fee: &tx.Fee{Payer: "other"}, Tip: &tx.Tip{Tipper: "signer"}}}
		write(directHash, standard, data)
		write(auxHash, auxiliary, data)
		count++
	}
	if count == 0 {
		t.Fatal("empty signing corpus")
	}
	result, err := json.MarshalIndent(map[string]any{
		"count": count, "direct": hex.EncodeToString(directHash.Sum(nil)), "auxiliary": hex.EncodeToString(auxHash.Sum(nil)),
	}, "", "  ")
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(os.Getenv("OUT"), append(result, '\n'), 0644); err != nil {
		t.Fatal(err)
	}
}
