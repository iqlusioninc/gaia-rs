// Writes evidence.json, which src/evidence.rs reads: how Gaia punishes
// validators that signed two blocks. In a checkout of Gaia v29.2.1, put this
// file, recorder_test.go, limits_test.go and client_code_test.go into a
// directory of their own below app/ and run
//
//	OUT=<path of evidence.json> go test -run Evidence ./app/<directory>/
package clientcode

import (
	"fmt"
	"testing"
	"time"

	"github.com/stretchr/testify/require"

	"cosmossdk.io/math"

	abci "github.com/cometbft/cometbft/abci/types"
	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"

	"github.com/cosmos/cosmos-sdk/baseapp"
	"github.com/cosmos/cosmos-sdk/crypto/keys/ed25519"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	distribution "github.com/cosmos/cosmos-sdk/x/distribution/types"
	slashing "github.com/cosmos/cosmos-sdk/x/slashing/types"
	staking "github.com/cosmos/cosmos-sdk/x/staking/types"

	liquid "github.com/cosmos/gaia/v29/x/liquid/types"
)

func TestEvidence(t *testing.T) {
	recorded = append(recorded, "evidence")
	app, start := setup(t)
	r := newRecorder(t, app, start)
	stake := func(amount int64) sdk.Coin { return sdk.NewInt64Coin("stake", amount) }
	send := func(ctx sdk.Context, msg sdk.Msg) {
		_, err := app.MsgServiceRouter().Handler(msg)(ctx, msg)
		require.NoError(t, err)
	}
	fund := func(ctx sdk.Context, to sdk.AccAddress) {
		coins := sdk.NewCoins(stake(1_000_000_000_000))
		require.NoError(t, app.BankKeeper.MintCoins(ctx, "mint", coins))
		require.NoError(t, app.BankKeeper.SendCoinsFromModuleToAccount(ctx, "mint", to, coins))
	}
	operators, keys := []sdk.ValAddress{}, []*ed25519.PrivKey{}
	users := []sdk.AccAddress{}
	for i := range 3 {
		operators = append(operators, sdk.ValAddress(authtypes.NewModuleAddress(fmt.Sprintf("operator %d", i))))
		keys = append(keys, ed25519.GenPrivKeyFromSecret([]byte{byte(i)}))
		users = append(users, authtypes.NewModuleAddress(fmt.Sprintf("user %d", i)))
	}
	cons := func(i int) sdk.ConsAddress { return sdk.ConsAddress(keys[i].PubKey().Address()) }
	// Validators with delegations, of which some end or moved lately
	prepare := func(ctx sdk.Context) {
		early := ctx.WithBlockHeight(10).WithBlockTime(ctx.BlockTime().Add(-time.Hour))
		for i, operator := range operators {
			fund(early, sdk.AccAddress(operator))
			fund(early, users[i])
			rates := staking.NewCommissionRates(math.LegacyNewDecWithPrec(10, 2), math.LegacyOneDec(), math.LegacyOneDec())
			msg, err := staking.NewMsgCreateValidator(operator.String(), keys[i].PubKey(), stake(5_000_000), staking.Description{Moniker: "a"}, rates, math.OneInt())
			require.NoError(t, err)
			send(early, msg)
		}
		for _, user := range users {
			for i, operator := range operators {
				send(early, staking.NewMsgDelegate(user.String(), operator.String(), stake(int64(1_234_567+i))))
			}
		}
		_, err := app.StakingKeeper.ApplyAndReturnValidatorSetUpdates(early)
		require.NoError(t, err)
		for i := range keys {
			require.NoError(t, app.SlashingKeeper.SetValidatorSigningInfo(ctx, cons(i), slashing.NewValidatorSigningInfo(cons(i), 10, 0, time.Unix(0, 0).UTC(), false, 0)))
		}
		for _, height := range []int64{70, 80, 90, 95} {
			at := ctx.WithBlockHeight(height).WithBlockTime(ctx.BlockTime().Add(time.Duration(height-100) * time.Second))
			send(at, staking.NewMsgUndelegate(users[0].String(), operators[0].String(), stake(100_001)))
			if height == 80 || height == 95 {
				send(at, staking.NewMsgBeginRedelegate(users[1].String(), operators[0].String(), operators[1].String(), stake(200_003)))
			}
		}
		send(ctx, &liquid.MsgTokenizeShares{DelegatorAddress: users[2].String(), ValidatorAddress: operators[0].String(), Amount: stake(300_007), TokenizedShareOwner: users[2].String()})
		// Rewards for them
		validator, err := app.StakingKeeper.GetValidator(ctx, operators[0])
		require.NoError(t, err)
		rewards := sdk.NewCoins(stake(777))
		require.NoError(t, app.BankKeeper.MintCoins(ctx, "mint", rewards))
		require.NoError(t, app.BankKeeper.SendCoinsFromModuleToModule(ctx, "mint", distribution.ModuleName, rewards))
		require.NoError(t, app.DistrKeeper.AllocateTokensToValidator(ctx, validator, sdk.NewDecCoinsFromCoins(rewards...)))
	}
	// Every case starts with that
	found := func(name string, change func(sdk.Context), all ...abci.Misbehavior) {
		block := abci.RequestFinalizeBlock{Misbehavior: all}
		bz, err := block.Marshal()
		require.NoError(t, err)
		r.run(name, "Evidence", bz, func(ctx sdk.Context) { prepare(ctx); change(ctx) }, func(ctx sdk.Context) (*sdk.Result, error) {
			params := cmtproto.ConsensusParams{Evidence: &cmtproto.EvidenceParams{MaxAgeNumBlocks: 50, MaxAgeDuration: 1000 * time.Second}}
			ctx = ctx.WithConsensusParams(params).WithCometInfo(baseapp.NewBlockInfo(all, nil, nil, abci.CommitInfo{}))
			err := app.EvidenceKeeper.BeginBlocker(ctx)
			return &sdk.Result{Events: ctx.EventManager().ABCIEvents()}, err
		})
		r.reset()
	}
	nothing := func(sdk.Context) {}
	signed := func(i int, height, power, ago int64) abci.Misbehavior {
		return abci.Misbehavior{
			Type: abci.MisbehaviorType_DUPLICATE_VOTE, Validator: abci.Validator{Address: cons(i), Power: power},
			Height: height, Time: start.BlockTime().Add(-time.Duration(ago) * time.Second), TotalVotingPower: 100,
		}
	}
	for _, height := range []int64{1, 60, 70, 71, 72, 80, 81, 82, 91, 96, 97, 99, 100, 101} {
		for _, power := range []int64{0, 1, 8, 1000} {
			found(fmt.Sprintf("height %d, power %d", height, power), nothing, signed(0, height, power, 5))
		}
	}
	for _, ago := range []int64{0, 999, 1000, 1001, -5} {
		for _, height := range []int64{49, 50, 51} {
			found(fmt.Sprintf("height %d, %d seconds ago", height, ago), nothing, signed(0, height, 8, ago))
		}
	}
	found("nothing", nothing)
	attack := signed(0, 90, 8, 5)
	attack.Type = abci.MisbehaviorType_LIGHT_CLIENT_ATTACK
	found("an attack", nothing, attack)
	fraction := signed(0, 90, 8, 5)
	fraction.Time = fraction.Time.Add(123456789)
	found("a fraction of a second", nothing, fraction)
	found("twice the same", nothing, signed(0, 90, 8, 5), signed(0, 90, 8, 5))
	found("twice", nothing, signed(0, 90, 8, 5), signed(0, 91, 8, 5))
	found("two validators", nothing, signed(0, 90, 8, 5), signed(1, 91, 8, 5))
	found("the target of a redelegation first", nothing, signed(1, 90, 8, 5), signed(0, 75, 8, 5))
	unknown := signed(0, 90, 8, 5)
	unknown.Validator.Address = make([]byte, 20)
	found("a validator that is gone", nothing, unknown)
	found("another and one that is gone", nothing, signed(0, 90, 8, 5), unknown)
	found("jailed", func(ctx sdk.Context) { require.NoError(t, app.SlashingKeeper.Jail(ctx, cons(0))) }, signed(0, 90, 8, 5))
	found("jailed and unbonding", func(ctx sdk.Context) {
		require.NoError(t, app.SlashingKeeper.Jail(ctx, cons(0)))
		_, err := app.StakingKeeper.ApplyAndReturnValidatorSetUpdates(ctx)
		require.NoError(t, err)
	}, signed(0, 90, 8, 5))
	found("unbonded", func(ctx sdk.Context) {
		validator, err := app.StakingKeeper.GetValidator(ctx, operators[0])
		require.NoError(t, err)
		validator.Status = staking.Unbonded
		require.NoError(t, app.StakingKeeper.SetValidator(ctx, validator))
	}, signed(0, 90, 8, 5))
	found("tombstoned", func(ctx sdk.Context) { require.NoError(t, app.SlashingKeeper.Tombstone(ctx, cons(0))) }, signed(0, 90, 8, 5))
	found("without its key", func(ctx sdk.Context) {
		ctx.KVStore(app.GetKey("slashing")).Delete(slashing.AddrPubkeyRelationKey(cons(0)))
	}, signed(0, 90, 8, 5))
	r.save()
}
