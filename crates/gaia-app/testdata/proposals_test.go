// Writes proposals.json, which src/gov.rs reads: what Gaia stores when proposals
// that passed run their messages, most of which fail. In a checkout of Gaia
// v29.2.1, put this file, recorder_test.go and what that needs into a directory
// of their own below app/ and run
//
//	OUT=<path of proposals.json> IN=<path of json_messages.json> go test -run Proposals ./app/<directory>/
//
// MOST is the number of messages of each type, if it is not 7.
package clientcode

import (
	"encoding/json"
	"fmt"
	"os"
	"reflect"
	"slices"
	"sort"
	"strconv"
	"testing"
	"time"

	"github.com/stretchr/testify/require"

	"cosmossdk.io/collections"

	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	authz "github.com/cosmos/cosmos-sdk/x/authz"
	bank "github.com/cosmos/cosmos-sdk/x/bank/types"
	distribution "github.com/cosmos/cosmos-sdk/x/distribution/types"
	"github.com/cosmos/cosmos-sdk/x/gov"
	govv1 "github.com/cosmos/cosmos-sdk/x/gov/types/v1"

	feemarket "github.com/skip-mev/feemarket/x/feemarket/types"
)

// Who sends messages, by the names of the fields.
var senders = []string{"Authority", "Signer", "Sender", "Creator", "FromAddress", "Grantee", "Granter", "DelegatorAddress", "Depositor", "Voter", "Proposer", "Owner", "TokenizedShareOwner"}

// sentBy makes governance the sender.
func sentBy(msg sdk.Msg, sender string) {
	value := reflect.ValueOf(msg).Elem()
	if value.Kind() != reflect.Struct {
		return
	}
	for _, name := range senders {
		if field := value.FieldByName(name); field.IsValid() && field.Kind() == reflect.String {
			field.SetString(sender)
		}
	}
}

func TestProposals(t *testing.T) {
	recorded = append(slices.Clone(recorded), "consensus", "wasm", "evidence")
	app, start := setup(t)
	r := newRecorder(t, app, start)
	account := authtypes.NewModuleAddress("gov")
	sender, user := account.String(), authtypes.NewModuleAddress("user").String()
	coins := func(amount int64) sdk.Coins { return sdk.NewCoins(sdk.NewInt64Coin("stake", amount)) }
	validators, err := app.StakingKeeper.GetAllValidators(start)
	require.NoError(t, err)
	operator, err := sdk.ValAddressFromBech32(validators[0].OperatorAddress)
	require.NoError(t, err)
	propose := func(ctx sdk.Context, id uint64, messages ...sdk.Msg) {
		proposal, err := govv1.NewProposal(messages, id, ctx.BlockTime().Add(-time.Hour), ctx.BlockTime(), "", "a title", "a summary", account, false)
		require.NoError(t, err)
		began, ends := ctx.BlockTime().Add(-time.Minute), ctx.BlockTime()
		proposal.Status, proposal.VotingStartTime, proposal.VotingEndTime = govv1.StatusVotingPeriod, &began, &ends
		require.NoError(t, app.GovKeeper.SetProposal(ctx, proposal))
		require.NoError(t, app.GovKeeper.ActiveProposalsQueue.Set(ctx, collections.Join(ends, id), id))
		require.NoError(t, app.GovKeeper.AddVote(ctx, id, sdk.AccAddress(operator), govv1.NewNonSplitVoteOption(govv1.OptionYes), ""))
	}
	run := func(name string, prepare func(sdk.Context)) {
		r.run(name, "Proposals", []byte{}, func(ctx sdk.Context) {
			require.NoError(t, app.BankKeeper.MintCoins(ctx, "mint", coins(1000)))
			require.NoError(t, app.BankKeeper.SendCoinsFromModuleToModule(ctx, "mint", "gov", coins(1000)))
			prepare(ctx)
		}, func(ctx sdk.Context) (*sdk.Result, error) {
			err := gov.EndBlocker(ctx, app.GovKeeper)
			return &sdk.Result{Events: ctx.EventManager().ABCIEvents()}, err
		})
		r.reset()
	}
	one := func(name string, messages ...sdk.Msg) {
		run(name, func(ctx sdk.Context) { propose(ctx, 1, messages...) })
	}
	send := func(amount int64) sdk.Msg {
		return &bank.MsgSend{FromAddress: sender, ToAddress: user, Amount: coins(amount)}
	}
	spend := &distribution.MsgCommunityPoolSpend{Authority: sender, Recipient: user, Amount: coins(1 << 60)}
	exec := func(messages ...sdk.Msg) sdk.Msg {
		msg := authz.NewMsgExec(account, messages)
		return &msg
	}
	one("nothing")
	one("send", send(1))
	one("send too much", send(1<<60))
	one("send, then too much", send(1), send(1<<60))
	one("spend too much", spend)
	one("in another message", exec(send(1), send(1<<60)))
	one("in two others", exec(exec(send(1<<60))))
	one("in another message, sent by someone else", exec(&bank.MsgSend{FromAddress: user, ToAddress: sender, Amount: coins(1)}))
	run("three", func(ctx sdk.Context) {
		propose(ctx, 1, send(600))
		propose(ctx, 2, send(600))
		propose(ctx, 3, send(300))
	})

	bz, err := os.ReadFile(os.Getenv("IN"))
	require.NoError(t, err)
	var from []jsonCase
	require.NoError(t, json.Unmarshal(bz, &from))
	all := []*jsonMessage{}
	for _, url := range app.InterfaceRegistry().ListImplementations(sdk.MsgInterfaceProtoName) {
		all = append(all, &jsonMessage{URL: url})
	}
	sort.Slice(all, func(i, j int) bool { return all[i].URL < all[j].URL })
	for _, c := range from {
		for _, message := range c.Messages {
			if message != nil && len(message.Value) > 0 && len(message.Value) < 3000 {
				all = append(all, message)
			}
		}
	}
	seen, most := map[string]int{}, 7
	if n, err := strconv.Atoi(os.Getenv("MOST")); err == nil {
		most = n
	}
	for _, message := range all {
		var msg sdk.Msg
		if seen[message.URL] >= most || app.InterfaceRegistry().UnpackAny(&codectypes.Any{TypeUrl: message.URL, Value: message.Value}, &msg) != nil {
			continue
		}
		if app.MsgServiceRouter().Handler(msg) == nil {
			continue
		}
		if fees, ok := msg.(*feemarket.MsgParams); ok && fees.Params.Window > 1_000_000 && fees.Params.Window <= 1<<45 {
			// Go takes that much memory, or crashes.
			continue
		}
		seen[message.URL]++
		if seen[message.URL]%3 > 0 {
			sentBy(msg, sender)
		}
		one(fmt.Sprintf("%s %d", message.URL, seen[message.URL]), msg)
	}
	r.save()
}
