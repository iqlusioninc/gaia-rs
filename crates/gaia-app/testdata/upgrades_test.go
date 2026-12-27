// Writes upgrades.json, which src/upgrade.rs reads: what Gaia does before a
// block if an upgrade is scheduled or done. In a checkout of Gaia v29.2.1, put
// this file, recorder_test.go and what that needs into a directory of their own
// below app/ and run
//
//	OUT=<path of upgrades.json> go test -run Upgrades ./app/<directory>/
package clientcode

import (
	"encoding/binary"
	"fmt"
	"slices"
	"testing"

	"github.com/stretchr/testify/require"

	"cosmossdk.io/x/upgrade"
	upgradetypes "cosmossdk.io/x/upgrade/types"

	sdk "github.com/cosmos/cosmos-sdk/types"
)

func TestUpgrades(t *testing.T) {
	recorded = []string{"upgrade"}
	app, start := setup(t)
	r := newRecorder(t, app, start)
	const handled = "v29.1.0"
	number := func(n uint64) []byte { return binary.BigEndian.AppendUint64(nil, n) }
	set := func(ctx sdk.Context, key string, value []byte) {
		ctx.KVStore(app.GetKey("upgrade")).Set([]byte(key), value)
	}
	plan := func(ctx sdk.Context, name string, height int64) {
		bz, err := app.AppCodec().Marshal(&upgradetypes.Plan{Name: name, Height: height, Info: `{"binaries":{}}`})
		require.NoError(t, err)
		set(ctx, "\x00", bz)
	}
	done := func(ctx sdk.Context, name string, height uint64) {
		set(ctx, "\x01"+string(number(height))+name, []byte{1})
	}
	// Other than in the first block after a start, Go does not look at the last upgrade.
	try := func(name string, isFirst bool, change func(sdk.Context)) {
		value := []byte{}
		if isFirst {
			value = []byte{1}
		}
		r.run(name, "Upgrade", value, change, func(ctx sdk.Context) (*sdk.Result, error) {
			app.UpgradeKeeper.SetDowngradeVerified(!isFirst)
			_, err := upgrade.PreBlocker(ctx, app.UpgradeKeeper)
			return &sdk.Result{Events: ctx.EventManager().ABCIEvents()}, err
		})
		r.reset()
	}
	for _, isFirst := range []bool{true, false} {
		for _, last := range []string{"", handled, "v29.0.0", "v30.0.0", "\xff%s\""} {
			for _, name := range []string{"", handled, "v29.1", "v30.0.0", "\xff\"\n"} {
				for _, height := range []int64{99, 100, 101} {
					if name == "" && height != 100 {
						continue
					}
					try(fmt.Sprintf("%q at %d after %q, first: %t", name, height, last, isFirst), isFirst, func(ctx sdk.Context) {
						if last != "" {
							done(ctx, last, 50)
							done(ctx, "v1", 20)
						}
						if name != "" {
							plan(ctx, name, height)
						}
					})
				}
			}
		}
	}
	due := func(name string, change func(sdk.Context)) {
		try(name, true, func(ctx sdk.Context) {
			plan(ctx, handled, 100)
			change(ctx)
		})
	}
	for _, version := range []uint64{0, 1, 37, 255, 1<<64 - 1} {
		due(fmt.Sprintf("protocol version %d", version), func(ctx sdk.Context) { set(ctx, "\x03", number(version)) })
	}
	due("a client and a consensus state for after the upgrade", func(ctx sdk.Context) {
		for _, height := range []int64{99, 100, 101} {
			require.NoError(t, app.UpgradeKeeper.SetUpgradedClient(ctx, height, []byte("client")))
			require.NoError(t, app.UpgradeKeeper.SetUpgradedConsensusState(ctx, height, []byte("state")))
		}
	})
	due("modules that are gone", func(ctx sdk.Context) {
		for _, name := range []string{"provider", "globalfee", "\xff", "Bank"} {
			set(ctx, "\x02"+name, number(8))
		}
	})
	versions, err := app.UpgradeKeeper.GetModuleVersionMap(start)
	require.NoError(t, err)
	names := []string{}
	for name := range versions {
		names = append(names, name)
	}
	slices.Sort(names)
	for _, name := range names {
		fmt.Printf("(%q, %d),\n", name, versions[name])
		// Lower versions need a migration, unless there is none for this module.
		for _, version := range []uint64{0, versions[name] + 1, 99} {
			if version < versions[name] && versions[name] > 1 {
				continue
			}
			due(fmt.Sprintf("%s at version %d", name, version), func(ctx sdk.Context) { set(ctx, "\x02"+name, number(version)) })
		}
	}
	r.save()
}
