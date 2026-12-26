// Writes nested_types.json, which src/router/tests.rs reads: what Gaia does
// with messages that have others inside which Celestia does not know, or knows
// with other fields. In a checkout of Gaia v29.2.1, put this file,
// limits_test.go, recorder_test.go and client_code_test.go into a directory of
// their own below app/ and run
//
//	OUT=<path of nested_types.json> go test -run NestedTypes ./app/<directory>/
package clientcode

import (
	"encoding/base64"
	"fmt"
	"maps"
	"os"
	"slices"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/encoding/protowire"

	wasm "github.com/CosmWasm/wasmd/x/wasm/types"

	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	"github.com/cosmos/cosmos-sdk/x/authz"
	govv1 "github.com/cosmos/cosmos-sdk/x/gov/types/v1"
	govv1beta1 "github.com/cosmos/cosmos-sdk/x/gov/types/v1beta1"

	ibcwasm "github.com/cosmos/ibc-go/modules/light-clients/08-wasm/v10/types"
	transfer "github.com/cosmos/ibc-go/v10/modules/apps/transfer/types"
	clientv1 "github.com/cosmos/ibc-go/v10/modules/core/02-client/types"
	clientv2 "github.com/cosmos/ibc-go/v10/modules/core/02-client/v2/types"
)

func TestNestedTypes(t *testing.T) {
	app, start := setup(t)
	gov, user := authtypes.NewModuleAddress("gov").String(), authtypes.NewModuleAddress("user")
	r := newRecorder(t, app, start)
	const fine = `{"ok":{"messages":[],"attributes":[],"events":[],"data":null}}`
	client := Contract{response: fine, answer: `{"ok":"` + base64.StdEncoding.EncodeToString([]byte(`{"status":"Active","timestamp":1}`)) + `"}`}.code()
	stake := sdk.NewCoins(sdk.NewInt64Coin("stake", 1000000000))
	r.after("store the client", ibcwasm.NewMsgStoreCode(gov, client), func(ctx sdk.Context) {
		require.NoError(t, app.BankKeeper.MintCoins(ctx, "mint", stake))
		require.NoError(t, app.BankKeeper.SendCoinsFromModuleToAccount(ctx, "mint", user, stake))
	})
	none := func(sdk.Context) {}
	raw := func(url string, value []byte) *codectypes.Any {
		message, err := app.InterfaceRegistry().Resolve(url)
		require.NoError(t, err)
		require.NoError(t, app.AppCodec().Unmarshal(value, message))
		packed, err := codectypes.NewAnyWithValue(message)
		require.NoError(t, err)
		packed.Value = value
		return packed
	}
	pack := func(msg sdk.Msg) *codectypes.Any {
		value, err := app.AppCodec().Marshal(msg)
		require.NoError(t, err)
		return raw(sdk.MsgTypeURL(msg), value)
	}

	// Transfers over IBC v2 in each encoding
	height := clientv1.NewHeight(1, 9)
	for _, encoding := range []string{"", transfer.EncodingJSON, transfer.EncodingProtobuf, transfer.EncodingABI, "x", " ", strings.ToUpper(transfer.EncodingJSON)} {
		for i, memo := range []string{"", "memo", strings.Repeat("é", 40)} {
			msg := transfer.NewMsgTransferWithEncoding("transfer", "08-wasm-0", sdk.NewInt64Coin("stake", 5), user.String(), "receiver", clientv1.ZeroHeight(), now+100, memo, encoding)
			r.after(fmt.Sprintf("transfer: %q %d", encoding, i), msg, func(ctx sdk.Context) {
				app.IBCKeeper.ClientKeeper.SetClientState(ctx, "08-wasm-0", &ibcwasm.ClientState{Data: []byte("data"), Checksum: checksumOf(client), LatestHeight: height})
				app.IBCKeeper.ClientV2Keeper.SetClientCounterparty(ctx, "08-wasm-0", clientv2.NewCounterpartyInfo([][]byte{[]byte("ibc"), {}}, "client-9"))
				app.IBCKeeper.ChannelKeeperV2.SetNextSequenceSend(ctx, "08-wasm-0", 1)
			})
			msg.SourceChannel = "channel-5"
			r.after(fmt.Sprintf("transfer on no channel: %q %d", encoding, i), msg, none)
		}
	}

	kinds := func(name string) []string {
		urls := app.InterfaceRegistry().ListImplementations(name)
		slices.Sort(urls)
		return urls
	}
	nested := map[string]*codectypes.Any{
		"packet of a contract": pack(&wasm.MsgIBCSend{Channel: "channel-0", Data: []byte("a")}),
		"closed by a contract": pack(&wasm.MsgIBCCloseChannel{Channel: "channel-0"}),
		"pinned codes":         pack(&wasm.MsgPinCodes{Authority: gov, CodeIDs: []uint64{1, 2, 300}}),
		"no pinned codes":      pack(&wasm.MsgPinCodes{Authority: gov}),
		"separate codes":       raw("/cosmwasm.wasm.v1.MsgPinCodes", append(append([]byte{0x0a, byte(len(gov))}, gov...), 0x10, 1, 0x10, 2)),
	}
	for _, url := range kinds(sdk.MsgInterfaceProtoName) {
		if strings.HasPrefix(url, "/interchain_security.") {
			nested[url] = raw(url, []byte{})
			nested[url+" with a field"] = raw(url, []byte("\x0a\x01a"))
		}
	}
	names := []string{}
	for name := range nested {
		names = append(names, name)
	}
	slices.Sort(names)
	for _, name := range names {
		inner := nested[name]
		r.after("exec: "+name, &authz.MsgExec{Grantee: user.String(), Msgs: []*codectypes.Any{inner}}, none)
		twice := pack(&authz.MsgExec{Grantee: user.String(), Msgs: []*codectypes.Any{inner}})
		r.after("exec twice: "+name, &authz.MsgExec{Grantee: user.String(), Msgs: []*codectypes.Any{twice}}, none)
		proposal := &govv1.MsgSubmitProposal{Messages: []*codectypes.Any{inner}, InitialDeposit: stake, Proposer: user.String(), Title: "Title", Summary: "Summary"}
		r.after("proposal: "+name, proposal, none)
		r.reset()
		proposal.Messages = []*codectypes.Any{pack(&authz.MsgExec{Grantee: gov, Msgs: []*codectypes.Any{inner}})}
		r.after("proposal of exec: "+name, proposal, func(ctx sdk.Context) {
			require.NoError(t, app.BankKeeper.MintCoins(ctx, "mint", stake))
			require.NoError(t, app.BankKeeper.SendCoinsFromModuleToAccount(ctx, "mint", user, stake))
		})
		r.reset()
	}

	fund := func(ctx sdk.Context) {
		require.NoError(t, app.BankKeeper.MintCoins(ctx, "mint", stake))
		require.NoError(t, app.BankKeeper.SendCoinsFromModuleToAccount(ctx, "mint", user, stake))
	}
	for _, url := range kinds("cosmos.gov.v1beta1.Content") {
		for what, value := range map[string]string{"": "", " with a text": "\x0a\x01a\x12\x01b"} {
			if strings.HasSuffix(url, ".CancelSoftwareUpgradeProposal") && what != "" {
				continue // sdk_test.go has it
			}
			content := raw(url, []byte(value))
			for _, authority := range []string{gov, user.String(), ""} {
				exec := &govv1.MsgExecLegacyContent{Content: content, Authority: authority}
				r.after("run "+url+what+" by "+authority, exec, none)
				r.reset()
				r.after("propose "+url+what+" by "+authority, &govv1.MsgSubmitProposal{Messages: []*codectypes.Any{pack(exec)}, InitialDeposit: stake, Proposer: user.String(), Title: "Title", Summary: "Summary"}, fund)
				r.reset()
			}
			r.after("old proposal "+url+what, &govv1beta1.MsgSubmitProposal{Content: content, InitialDeposit: stake, Proposer: user.String()}, fund)
			r.reset()
		}
	}
	oldContractProposals(r, gov, user.String(), stake, raw, fund)
	r.save()
}

// Old proposals about contracts, each with one wrong field after the other.
func oldContractProposals(r *Recorder, gov, user string, stake sdk.Coins, raw func(string, []byte) *codectypes.Any, fund func(sdk.Context)) {
	propose := func(name string, content *codectypes.Any) {
		r.after(name, &govv1beta1.MsgSubmitProposal{Content: content, InitialDeposit: stake, Proposer: user}, fund)
		r.reset()
	}
	type fields = map[int]any
	encode := func(all fields) []byte {
		out := []byte{}
		numbers := []int{}
		for number := range all {
			numbers = append(numbers, number)
		}
		slices.Sort(numbers)
		for _, number := range numbers {
			values, isList := all[number].([]any)
			if !isList {
				values = []any{all[number]}
			}
			for _, value := range values {
				switch value := value.(type) {
				case int:
					out = protowire.AppendVarint(protowire.AppendTag(out, protowire.Number(number), protowire.VarintType), uint64(value))
				case string:
					out = protowire.AppendString(protowire.AppendTag(out, protowire.Number(number), protowire.BytesType), value)
				}
			}
		}
		return out
	}
	coin := func(denom, amount string) string { return string(encode(fields{1: denom, 2: amount})) }
	access := func(permission int, addresses ...any) string {
		return string(encode(fields{1: permission, 3: addresses}))
	}
	update := func(id int, access string) string { return string(encode(fields{1: id, 2: access})) }
	const source, builder = "https://example.com/a", "cosmwasm/optimizer:0.16.0"
	addresses := []any{"", "x", strings.ToUpper(user)}
	jsons := []any{"", "{", "[1]", "null", " {} "}
	labels := []any{"", " a", "a\n", strings.Repeat("a", 128), strings.Repeat("a", 129), strings.Repeat("é", 65)}
	funds := []any{[]any{}, coin("stake", "0"), coin("stake", "-1"), coin("", "1"), []any{coin("b", "1"), coin("a", "1")}, []any{coin("a", "1"), coin("a", "1")}, []any{coin("a", "1"), coin("b", "1")}}
	codes := []any{""}
	if os.Getenv("LARGE") != "" { // too large for the committed file
		codes = append(codes, strings.Repeat("a", 3*1024*1024), strings.Repeat("a", 3*1024*1024+1))
	}
	accesses := []any{[]any{}, "", access(0), access(1), access(2), access(3), access(4), access(9), access(4, user), access(4, user, user), access(4, "x")}
	sources := []any{[]any{}, "", "x", "/", "https://a b/", "https://%zz/"}
	builders := []any{[]any{}, "a", "", "A", "a b", "a@sha256:00"}
	hashes := []any{[]any{}, "", "1"}
	ids := []any{0, []any{}, 1 << 40}
	lists := []any{[]any{}, []any{1, 1}, "\x01\x02", ""}
	kinds := []struct {
		name  string
		valid fields
		wrong map[int][]any
	}{
		{"StoreCode", fields{3: user, 4: "code", 7: access(3), 8: 1, 9: source, 10: builder, 11: "hash"}, map[int][]any{3: addresses, 4: codes, 7: accesses, 9: sources, 10: builders, 11: hashes}},
		{"InstantiateContract", fields{3: user, 4: user, 5: 1, 6: "label", 7: "{}", 8: coin("stake", "1")}, map[int][]any{3: addresses, 4: addresses, 5: ids, 6: labels, 7: jsons, 8: funds}},
		{"InstantiateContract2", fields{3: user, 4: user, 5: 1, 6: "label", 7: "{}", 8: coin("stake", "1"), 9: "salt", 10: 1}, map[int][]any{3: addresses, 4: addresses, 5: ids, 6: labels, 7: jsons, 8: funds, 9: {"", strings.Repeat("a", 65)}}},
		{"MigrateContract", fields{4: user, 5: 1, 6: "{}"}, map[int][]any{4: addresses, 5: ids, 6: jsons}},
		{"SudoContract", fields{3: user, 4: "{}"}, map[int][]any{3: addresses, 4: jsons}},
		{"ExecuteContract", fields{3: user, 4: user, 5: "{}", 6: coin("stake", "1")}, map[int][]any{3: addresses, 4: addresses, 5: jsons, 6: funds}},
		{"UpdateAdmin", fields{3: user, 4: user}, map[int][]any{3: addresses, 4: addresses}},
		{"ClearAdmin", fields{3: user}, map[int][]any{3: addresses}},
		{"PinCodes", fields{3: 1}, map[int][]any{3: lists}},
		{"UnpinCodes", fields{3: 1}, map[int][]any{3: lists}},
		{"UpdateInstantiateConfig", fields{3: update(1, access(3))}, map[int][]any{3: {[]any{}, "", update(1, ""), update(1, access(2)), []any{update(1, access(1)), update(1, access(3))}, []any{update(1, access(1)), update(2, access(4, user))}}}},
		{"StoreAndInstantiateContract", fields{3: user, 4: "code", 5: access(3), 6: 1, 7: user, 8: "label", 9: "{}", 10: coin("stake", "1"), 11: source, 12: builder, 13: "hash"}, map[int][]any{3: addresses, 4: codes, 5: accesses, 7: addresses, 8: labels, 9: jsons, 10: funds, 11: sources, 12: builders, 13: hashes}},
	}
	texts := func(max int) []any {
		return []any{"", " ", " a", "a\u00a0", strings.Repeat("a", max), strings.Repeat("a", max+1), strings.Repeat("é", max/2+1)}
	}
	for _, kind := range kinds {
		url := "/cosmwasm.wasm.v1." + kind.name + "Proposal"
		kind.valid[1], kind.valid[2] = "Title", "Description"
		kind.wrong[1], kind.wrong[2] = texts(140), texts(10000)
		propose(kind.name, raw(url, encode(kind.valid)))
		content := raw(url, encode(kind.valid))
		for i, deposit := range []sdk.Coins{{}, sdk.NewCoins(sdk.NewInt64Coin("other", 1)), sdk.NewCoins(sdk.NewInt64Coin("stake", 1))} {
			r.after(fmt.Sprintf("%s with deposit %d", kind.name, i), &govv1beta1.MsgSubmitProposal{Content: content, InitialDeposit: deposit, Proposer: user}, fund)
			r.reset()
		}
		numbers := []int{}
		for number := range kind.wrong {
			numbers = append(numbers, number)
		}
		slices.Sort(numbers)
		// The one before is wrong too, to see which Go reports.
		for i, number := range numbers {
			for j, value := range kind.wrong[number] {
				for _, other := range append([]int{0}, numbers[:i]...) {
					if other != 0 && j > 0 {
						continue
					}
					all := maps.Clone(kind.valid)
					all[number] = value
					if other != 0 {
						all[other] = kind.wrong[other][0]
					}
					propose(fmt.Sprintf("%s: %d is wrong (%d), and %d", kind.name, number, j, other), raw(url, encode(all)))
				}
			}
		}
	}
	// The same information about the code in a message
	for i, source := range sources {
		for j, builder := range builders {
			for k, hash := range hashes {
				inner := raw("/cosmwasm.wasm.v1.MsgStoreAndInstantiateContract", encode(fields{1: gov, 3: "code", 7: "label", 8: "{}", 10: source, 11: builder, 12: hash}))
				proposal := &govv1.MsgSubmitProposal{Messages: []*codectypes.Any{inner}, InitialDeposit: stake, Proposer: user, Title: "Title", Summary: "Summary"}
				r.after(fmt.Sprintf("store and instantiate: %d %d %d", i, j, k), proposal, fund)
				r.reset()
			}
		}
	}
}
