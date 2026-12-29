// Writes validator_edits.json, which src/router.rs reads: how Gaia edits
// validators if fields of the message are there but empty, or there twice. In a
// checkout of Gaia v29.2.1, put this file, recorder_test.go, limits_test.go and
// client_code_test.go into a directory of their own below app/ and run
//
//	OUT=<path of validator_edits.json> go test -run ValidatorEdits ./app/<directory>/
//	OUT=<path of validator_commission_limits.json> go test -run ValidatorCommissionLimits ./app/<directory>/
package clientcode

import (
	"fmt"
	"maps"
	"slices"
	"testing"
	"time"

	"github.com/stretchr/testify/require"

	"cosmossdk.io/math"

	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	"github.com/cosmos/cosmos-sdk/x/authz"
	staking "github.com/cosmos/cosmos-sdk/x/staking/types"
)

func TestValidatorEdits(t *testing.T) {
	app, start := setup(t)
	validators, err := app.StakingKeeper.GetAllValidators(start)
	require.NoError(t, err)
	r := newRecorder(t, app, start)
	const kind = "/cosmos.staking.v1beta1.MsgEditValidator"
	field := func(number int, value string) string {
		return string([]byte{byte(number<<3 | 2), byte(len(value))}) + value
	}
	// The commission can only change once a day
	change := func(ctx sdk.Context) {
		for _, validator := range validators {
			validator.Commission.UpdateTime = start.BlockTime().Add(-48 * time.Hour)
			validator.Commission.MaxChangeRate = math.LegacyOneDec()
			validator.Commission.MaxRate = math.LegacyOneDec()
			require.NoError(t, app.StakingKeeper.SetValidator(ctx, validator))
		}
	}
	rates := map[string]string{
		"no rate": "", "an empty rate": field(3, ""), "a rate": field(3, "100000000000000000"), "a rate, then an empty one": field(3, "100000000000000000") + field(3, ""),
		"an empty rate, then one": field(3, "") + field(3, "100000000000000000"), "a rate of zero": field(3, "0"), "a rate above one": field(3, "1000000000000000001"), "a negative rate": field(3, "-1"),
	}
	least := map[string]string{
		"no minimum": "", "an empty minimum": field(4, ""), "a minimum": field(4, "2"), "a minimum, then an empty one": field(4, "2") + field(4, ""),
		"an empty minimum, then one": field(4, "") + field(4, "2"), "a minimum of zero": field(4, "0"), "a huge minimum": field(4, "99999999999999999999999"), "a negative minimum": field(4, "-1"),
	}
	who := map[string]string{"a validator": validators[0].OperatorAddress, "nobody": sdk.ValAddress(authtypes.NewModuleAddress("nobody")).String()}
	descriptions := map[string]string{"no description": "", "an empty description": field(1, ""), "a name": field(1, field(1, "name"))}
	for _, address := range []string{"a validator", "nobody"} {
		operator, err := sdk.ValAddressFromBech32(who[address])
		require.NoError(t, err)
		for _, description := range []string{"no description", "an empty description", "a name"} {
			for _, rate := range sorted(rates) {
				for _, minimum := range sorted(least) {
					name := fmt.Sprintf("%s: %s, %s, %s", address, description, rate, minimum)
					value := []byte(descriptions[description] + field(2, who[address]) + rates[rate] + least[minimum])
					r.bytes(name, kind, value, true, change)
					r.reset()
					exec := authz.MsgExec{Grantee: sdk.AccAddress(operator).String(), Msgs: []*codectypes.Any{{TypeUrl: kind, Value: value}}}
					bz, err := exec.Marshal()
					require.NoError(t, err)
					r.bytes("exec: "+name, "/cosmos.authz.v1beta1.MsgExec", bz, true, change)
					r.reset()
				}
			}
		}
	}
	r.save()
}

// sorted returns the names in the same order every time.
func sorted(names map[string]string) []string {
	return slices.Sorted(maps.Keys(names))
}

// Gaia applies the validator's own rate ceiling. A commission over
// 60% must pass the message checks when that ceiling permits it.
func TestValidatorCommissionLimits(t *testing.T) {
	app, start := setup(t)
	validators, err := app.StakingKeeper.GetAllValidators(start)
	require.NoError(t, err)
	require.NotEmpty(t, validators)
	base := validators[0]
	r := newRecorder(t, app, start)
	for _, tc := range []struct {
		name, rate, limit string
		age               time.Duration
	}{
		{"above sixty percent", "0.600000000000000001", "1", 24 * time.Hour},
		{"at the maximum", "1", "1", 24 * time.Hour},
		{"over the validator maximum", "0.600000000000000001", "0.6", 24 * time.Hour},
		{"one nanosecond early", "0.7", "1", 24*time.Hour - time.Nanosecond},
	} {
		change := func(ctx sdk.Context) {
			v := base
			v.Commission.UpdateTime = start.BlockTime().Add(-tc.age)
			v.Commission.MaxRate = math.LegacyMustNewDecFromStr(tc.limit)
			v.Commission.MaxChangeRate = v.Commission.MaxRate
			require.NoError(t, app.StakingKeeper.SetValidator(ctx, v))
		}
		rate := math.LegacyMustNewDecFromStr(tc.rate)
		desc := staking.NewDescription(staking.DoNotModifyDesc, "", "", "", "commission update")
		msg := staking.NewMsgEditValidator(base.OperatorAddress, desc, &rate, nil)
		value, err := msg.Marshal()
		require.NoError(t, err)
		r.bytes(tc.name, "/cosmos.staking.v1beta1.MsgEditValidator", value, true, change)
		r.reset()
	}
	r.save()
}
