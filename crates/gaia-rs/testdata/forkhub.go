// Command forkhub makes a test network from the Hub's state: the largest validators get
// new keys and nearly all of the voting power, and new accounts get ATOM.
//
//	forkhub <home with the state, which is changed> <new directory> <validators>
//
// CometBFT only starts from an application that has a state already if its own state is
// in its database, as after InitChain. This saves it there:
//
//	forkhub state <genesis.json> <home of a node>
package main

import (
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"time"

	cmtdb "github.com/cometbft/cometbft-db"
	"github.com/cometbft/cometbft/crypto/ed25519"
	"github.com/cometbft/cometbft/crypto/merkle"
	"github.com/cometbft/cometbft/p2p"
	"github.com/cometbft/cometbft/privval"
	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"
	sm "github.com/cometbft/cometbft/state"
	cmttypes "github.com/cometbft/cometbft/types"
	dbm "github.com/cosmos/cosmos-db"

	"cosmossdk.io/log"
	"cosmossdk.io/math"
	storetypes "cosmossdk.io/store/types"

	"github.com/cosmos/cosmos-sdk/baseapp"
	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	cryptocodec "github.com/cosmos/cosmos-sdk/crypto/codec"
	"github.com/cosmos/cosmos-sdk/crypto/keys/secp256k1"
	simtestutil "github.com/cosmos/cosmos-sdk/testutil/sims"
	sdk "github.com/cosmos/cosmos-sdk/types"
	minttypes "github.com/cosmos/cosmos-sdk/x/mint/types"
	slashingtypes "github.com/cosmos/cosmos-sdk/x/slashing/types"
	stakingtypes "github.com/cosmos/cosmos-sdk/x/staking/types"

	gaia "github.com/cosmos/gaia/v29/app"
)

func check(err error) {
	if err != nil {
		panic(err)
	}
}

func must[T any](v T, err error) T {
	check(err)
	return v
}

const chainID = "gaia-rs-test-1"

func saveState(genesis, home string) {
	state := must(sm.MakeGenesisStateFromFile(genesis))
	state.LastResultsHash = merkle.HashFromByteSlices(nil)
	db := must(cmtdb.NewGoLevelDB("state", filepath.Join(home, "data")))
	check(sm.NewStore(db, sm.StoreOptions{}).Save(state))
	check(db.Close())
}

func main() {
	if os.Args[1] == "state" {
		saveState(os.Args[2], os.Args[3])
		return
	}
	home, out := os.Args[1], os.Args[2]
	count := must(strconv.Atoi(os.Args[3]))
	check(os.Mkdir(out, 0o755))
	db := must(dbm.NewGoLevelDB("application", filepath.Join(home, "data"), nil))
	app := gaia.NewGaiaApp(log.NewLogger(os.Stderr, log.LevelOption(1)), db, nil, true, map[int64]bool{}, home,
		simtestutil.NewAppOptionsWithFlagHome(home), nil, baseapp.SetChainID(chainID))
	height, now := app.LastBlockHeight()+1, time.Now().UTC()

	cms := app.CommitMultiStore()
	keys := []storetypes.StoreKey{}
	for _, key := range app.GetKVStoreKey() {
		keys = append(keys, key)
	}
	cms.AddListeners(keys)
	cached := cms.CacheMultiStore()
	header := cmtproto.Header{ChainID: chainID, Height: height, Time: now}
	ctx := sdk.NewContext(cached, header, false, log.NewNopLogger())

	denom := must(app.StakingKeeper.BondDenom(ctx))
	fund := func(account sdk.AccAddress, amount math.Int) {
		coins := sdk.NewCoins(sdk.NewCoin(denom, amount))
		check(app.BankKeeper.MintCoins(ctx, minttypes.ModuleName, coins))
		check(app.BankKeeper.SendCoinsFromModuleToAccount(ctx, minttypes.ModuleName, account, coins))
	}
	users := []map[string]string{}
	for i := range 4 {
		key := secp256k1.GenPrivKeyFromSecret([]byte(fmt.Sprintf("a user of a test network %d", i)))
		account := sdk.AccAddress(key.PubKey().Address())
		fund(account, math.NewInt(1_000_000_000_000))
		users = append(users, map[string]string{"address": account.String(), "key": hex.EncodeToString(key.Bytes())})
	}
	staker := sdk.AccAddress(secp256k1.GenPrivKeyFromSecret([]byte("the staker of a test network")).PubKey().Address())

	// Each has more than the others of the Hub together, so that 3 of 4 are enough.
	stake := math.NewInt(5_000_000_000_000_000)
	operators := ""
	for i, validator := range must(app.StakingKeeper.GetBondedValidatorsByPower(ctx))[:count] {
		node := filepath.Join(out, strconv.Itoa(i))
		check(os.MkdirAll(filepath.Join(node, "config"), 0o755))
		check(os.MkdirAll(filepath.Join(node, "data"), 0o755))
		file := privval.NewFilePV(ed25519.GenPrivKey(), filepath.Join(node, "config", "priv_validator_key.json"),
			filepath.Join(node, "data", "priv_validator_state.json"))
		file.Save()
		id := must(p2p.LoadOrGenNodeKey(filepath.Join(node, "config", "node_key.json"))).ID()

		old := must(validator.GetConsAddr())
		key := must(cryptocodec.FromCmtPubKeyInterface(must(file.GetPubKey())))
		validator.ConsensusPubkey = must(codectypes.NewAnyWithValue(key))
		ctx.KVStore(app.GetKey(stakingtypes.StoreKey)).Delete(stakingtypes.GetValidatorByConsAddrKey(old))
		check(app.StakingKeeper.SetValidator(ctx, validator))
		check(app.StakingKeeper.SetValidatorByConsAddr(ctx, validator))
		check(app.SlashingKeeper.AddPubkey(ctx, key))
		info := slashingtypes.NewValidatorSigningInfo(sdk.ConsAddress(key.Address()), height, 0, time.Unix(0, 0), false, 0)
		check(app.SlashingKeeper.SetValidatorSigningInfo(ctx, sdk.ConsAddress(key.Address()), info))
		fund(staker, stake)
		_, err := app.StakingKeeper.Delegate(ctx, staker, stake, stakingtypes.Unbonded, validator, true)
		check(err)
		fmt.Println(id, validator.OperatorAddress)
		operators += validator.OperatorAddress + "\n"
	}
	must(app.StakingKeeper.ApplyAndReturnValidatorSetUpdates(ctx))

	params := app.GetConsensusParams(ctx)
	genesis := cmttypes.GenesisDoc{
		GenesisTime: now, ChainID: chainID, InitialHeight: height + 1,
		ConsensusParams: &cmttypes.ConsensusParams{
			Block:     cmttypes.BlockParams{MaxBytes: params.Block.MaxBytes, MaxGas: params.Block.MaxGas},
			Evidence:  cmttypes.EvidenceParams{MaxAgeNumBlocks: params.Evidence.MaxAgeNumBlocks, MaxAgeDuration: params.Evidence.MaxAgeDuration, MaxBytes: params.Evidence.MaxBytes},
			Validator: cmttypes.ValidatorParams{PubKeyTypes: params.Validator.PubKeyTypes},
		},
		AppState: json.RawMessage("{}"),
	}
	check(app.StakingKeeper.IterateLastValidators(ctx, func(_ int64, v stakingtypes.ValidatorI) bool {
		validator := v.(stakingtypes.Validator)
		power := must(app.StakingKeeper.GetLastValidatorPower(ctx, must(sdk.ValAddressFromBech32(validator.OperatorAddress))))
		genesis.Validators = append(genesis.Validators, cmttypes.GenesisValidator{
			PubKey: must(cryptocodec.ToCmtPubKeyInterface(must(validator.ConsPubKey()))), Power: power,
		})
		return false
	}))

	cached.Write()
	persisted := map[string]bool{}
	for name, key := range app.GetKVStoreKey() {
		persisted[name] = cms.GetCommitKVStore(key).GetStoreType() == storetypes.StoreTypeIAVL
	}
	changes := must(os.Create(filepath.Join(out, "changes.txt")))
	written := 0
	for _, pair := range cms.(interface {
		PopStateCache() []*storetypes.StoreKVPair
	}).PopStateCache() {
		if !persisted[pair.StoreKey] {
			continue
		}
		value := "-"
		if !pair.Delete {
			value = "=" + hex.EncodeToString(pair.Value)
		}
		fmt.Fprintf(changes, "%s %s %s\n", pair.StoreKey, hex.EncodeToString(pair.Key), value)
		written++
	}
	check(changes.Close())
	cms.(interface{ SetCommitHeader(cmtproto.Header) }).SetCommitHeader(header)
	commit := cms.Commit()
	genesis.AppHash = commit.Hash
	check(genesis.ValidateAndComplete())
	check(genesis.SaveAs(filepath.Join(out, "genesis.json")))
	check(os.WriteFile(filepath.Join(out, "validators.txt"), []byte(operators), 0o644))
	check(os.WriteFile(filepath.Join(out, "users.json"), must(json.MarshalIndent(users, "", " ")), 0o600))
	fmt.Printf("state %d app hash %X, %d changes, %d validators, %v\n", commit.Version, commit.Hash, written, len(genesis.Validators), params.Version)
	check(db.Close())
}
