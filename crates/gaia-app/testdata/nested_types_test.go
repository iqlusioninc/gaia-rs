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
	"slices"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"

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
			if strings.HasPrefix(url, "/cosmwasm.") {
				continue // gaia-rs stops there
			}
			r.after("old proposal "+url+what, &govv1beta1.MsgSubmitProposal{Content: content, InitialDeposit: stake, Proposer: user.String()}, fund)
			r.reset()
		}
	}
	r.save()
}
