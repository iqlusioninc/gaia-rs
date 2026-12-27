// Writes queries.json, which a test in src/interchain/queries.rs repeats: how
// Gaia answers the queries of interchain accounts. In a checkout of Gaia
// v29.2.1, put this file, limits_test.go, recorder_test.go and client_code_test.go into a
// directory of their own below app/ and run
//
//	OUT=<path of queries.json> go test -run Queries ./app/<directory>/
package clientcode

import (
	"bytes"
	"encoding/base64"
	"encoding/binary"
	"encoding/hex"
	"fmt"
	"math"
	"testing"
	"time"

	"github.com/cosmos/gogoproto/proto"
	"github.com/stretchr/testify/require"

	wasmkeeper "github.com/CosmWasm/wasmd/x/wasm/keeper"
	wasmtypes "github.com/CosmWasm/wasmd/x/wasm/types"
	abci "github.com/cometbft/cometbft/abci/types"
	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"
	dbm "github.com/cosmos/cosmos-db"

	"cosmossdk.io/log"
	sdkmath "cosmossdk.io/math"
	"cosmossdk.io/store/metrics"
	"cosmossdk.io/store/rootmulti"
	storetypes "cosmossdk.io/store/types"

	"github.com/cosmos/cosmos-sdk/crypto/keys/ed25519"
	"github.com/cosmos/cosmos-sdk/crypto/keys/secp256k1"
	sdk "github.com/cosmos/cosmos-sdk/types"
	"github.com/cosmos/cosmos-sdk/types/address"
	"github.com/cosmos/cosmos-sdk/types/query"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	vesting "github.com/cosmos/cosmos-sdk/x/auth/vesting/types"
	bank "github.com/cosmos/cosmos-sdk/x/bank/types"
	staking "github.com/cosmos/cosmos-sdk/x/staking/types"

	ibcwasm "github.com/cosmos/ibc-go/modules/light-clients/08-wasm/v10/types"
	hosttypes "github.com/cosmos/ibc-go/v10/modules/apps/27-interchain-accounts/host/types"
	icatypes "github.com/cosmos/ibc-go/v10/modules/apps/27-interchain-accounts/types"
	clientv1 "github.com/cosmos/ibc-go/v10/modules/core/02-client/types"
	commitment "github.com/cosmos/ibc-go/v10/modules/core/23-commitment/types"
	commitmentv2 "github.com/cosmos/ibc-go/v10/modules/core/23-commitment/types/v2"
	tm "github.com/cosmos/ibc-go/v10/modules/light-clients/07-tendermint"

	liquid "github.com/cosmos/gaia/v29/x/liquid/types"
)

// pageOf reads the page of a response, which is in field 2 or 99.
func pageOf(bz []byte) (*query.PageResponse, error) {
	var found query.PageResponse
	for len(bz) > 0 {
		tag, n := binary.Uvarint(bz)
		size, m := binary.Uvarint(bz[n:])
		field := bz[n+m:][:size]
		if tag == 2<<3|2 || tag == 99<<3|2 {
			return &found, proto.Unmarshal(field, &found)
		}
		bz = bz[n+m:][size:]
	}
	return &found, nil
}

func TestQueries(t *testing.T) {
	recorded = append(recorded, "wasm")
	app, start := setup(t)
	must := func(err error) { require.NoError(t, err) }
	module := func(name string) sdk.AccAddress { return authtypes.NewModuleAddress(name) }
	user, relayer := module("user"), module("relayer")
	str := func(a sdk.AccAddress) string { return a.String() }
	n := sdkmath.NewInt

	// Accounts and balances
	const metadenom = "factory/cosmos1abc/x"
	coins := sdk.NewCoins(sdk.NewInt64Coin("stake", 1_000_000), sdk.NewInt64Coin("uatom", 77), sdk.NewInt64Coin(metadenom, 5), sdk.NewInt64Coin("ibc/ABCD", 9))
	fund := func(to sdk.AccAddress, coins sdk.Coins) {
		must(app.BankKeeper.MintCoins(start, "mint", coins))
		must(app.BankKeeper.SendCoins(start, module("mint"), to, coins))
	}
	fund(user, coins)
	base := func(name string) *authtypes.BaseAccount {
		return app.AccountKeeper.NewAccount(start, authtypes.NewBaseAccountWithAddress(module(name))).(*authtypes.BaseAccount)
	}
	locked := sdk.NewCoins(sdk.NewInt64Coin("stake", 600), sdk.NewInt64Coin("uatom", 100))
	continuous, err := vesting.NewContinuousVestingAccount(base("continuous"), locked, now-100, now+200)
	must(err)
	app.AccountKeeper.SetAccount(start, continuous)
	delayed, err := vesting.NewDelayedVestingAccount(base("delayed"), locked, now+200)
	must(err)
	app.AccountKeeper.SetAccount(start, delayed)
	periodic, err := vesting.NewPeriodicVestingAccount(base("periodic"), locked, now-100, vesting.Periods{
		{Length: 50, Amount: sdk.NewCoins(sdk.NewInt64Coin("stake", 200))},
		{Length: 500, Amount: sdk.NewCoins(sdk.NewInt64Coin("stake", 400), sdk.NewInt64Coin("uatom", 100))},
	})
	must(err)
	app.AccountKeeper.SetAccount(start, periodic)
	permanent, err := vesting.NewPermanentLockedAccount(base("permanent"), locked)
	must(err)
	permanent.DelegatedVesting = sdk.NewCoins(sdk.NewInt64Coin("stake", 100))
	app.AccountKeeper.SetAccount(start, permanent)
	for _, name := range []string{"continuous", "delayed", "periodic", "permanent"} {
		// Less than what is locked, for some
		fund(module(name), sdk.NewCoins(sdk.NewInt64Coin("stake", 500), sdk.NewInt64Coin("uatom", 150)))
	}
	keyed := base("keyed")
	must(keyed.SetPubKey(secp256k1.GenPrivKeyFromSecret([]byte("keyed")).PubKey()))
	must(keyed.SetSequence(12))
	app.AccountKeeper.SetAccount(start, keyed)
	interchain := icatypes.NewInterchainAccount(base("interchain"), "icacontroller-owner")
	app.AccountKeeper.SetAccount(start, interchain)
	// As x/bank stored it before v0.46
	old := sdk.NewInt64Coin("aold", 31)
	bz, err := old.Marshal()
	must(err)
	oldKey := append(append([]byte{2}, address.MustLengthPrefix(user)...), "aold"...)
	start.KVStore(app.GetKey("bank")).Set(oldKey, bz)
	for i, denom := range []string{"stake", "uatom", metadenom, "aold"} {
		app.BankKeeper.SetDenomMetaData(start, bank.Metadata{
			Description: fmt.Sprintf("the %s", denom), Base: denom, Display: fmt.Sprintf("display%d", i), Name: denom, Symbol: "S\xff",
			DenomUnits: []*bank.DenomUnit{{Denom: denom, Exponent: 0, Aliases: []string{"a", "b"}}, {Denom: "x", Exponent: 6}},
		})
	}
	app.BankKeeper.SetSendEnabled(start, "stake", true)
	app.BankKeeper.SetSendEnabled(start, "uatom", false)
	app.BankKeeper.SetSendEnabled(start, metadenom, false)

	// Validators in every state, and delegations
	stakingKeeper := app.StakingKeeper
	vals := []sdk.ValAddress{}
	states := []staking.BondStatus{staking.Bonded, staking.Unbonding, staking.Unbonded, staking.Bonded}
	for i, status := range states {
		operator := sdk.ValAddress(module(fmt.Sprintf("operator%d", i)))
		key := ed25519.GenPrivKeyFromSecret([]byte{byte(i)}).PubKey()
		validator, err := staking.NewValidator(operator.String(), key, staking.Description{Moniker: fmt.Sprintf("validator %d", i)})
		must(err)
		validator.Status = status
		validator.Tokens = n(int64(900 + 100*i))
		validator.DelegatorShares = sdkmath.LegacyNewDec(1000)
		if i == 1 {
			validator.UnbondingHeight, validator.UnbondingTime = 50, time.Unix(now+500, 7).UTC()
			validator.UnbondingIds, validator.UnbondingOnHoldRefCount = []uint64{1, 300}, 2
			validator.Jailed = true
		}
		must(stakingKeeper.SetValidator(start, validator))
		vals = append(vals, operator)
	}
	empty, err := staking.NewValidator(sdk.ValAddress(module("empty")).String(), ed25519.GenPrivKeyFromSecret([]byte("empty")).PubKey(), staking.Description{})
	must(err)
	must(stakingKeeper.SetValidator(start, empty))
	ac, vc := app.AccountKeeper.AddressCodec(), stakingKeeper.ValidatorAddressCodec()
	for i, delegator := range []sdk.AccAddress{user, relayer, module("delayed")} {
		for j, val := range vals {
			if i+j == 4 {
				continue
			}
			shares := sdkmath.LegacyNewDecWithPrec(int64(1234567*(i+1)+j), 4)
			must(stakingKeeper.SetDelegation(start, staking.NewDelegation(str(delegator), val.String(), shares)))
			ubd := staking.NewUnbondingDelegation(delegator, val, 90, time.Unix(now+int64(j), 5).UTC(), n(int64(10+i)), uint64(j), vc, ac)
			ubd.Entries = append(ubd.Entries, staking.UnbondingDelegationEntry{CreationHeight: 91, CompletionTime: time.Unix(now+99, 0).UTC(), InitialBalance: n(4), Balance: n(3), UnbondingId: 77, UnbondingOnHoldRefCount: 1})
			must(stakingKeeper.SetUnbondingDelegation(start, ubd))
			red := staking.NewRedelegation(delegator, val, vals[(j+1)%4], 92, time.Unix(now+int64(i), 0).UTC(), n(8), shares, uint64(9+j), vc, ac)
			red.Entries = append(red.Entries, staking.RedelegationEntry{CreationHeight: 93, CompletionTime: time.Unix(now+98, 0).UTC(), InitialBalance: n(4), SharesDst: sdkmath.LegacyNewDec(3), UnbondingId: 78, UnbondingOnHoldRefCount: 1})
			must(stakingKeeper.SetRedelegation(start, red))
		}
	}
	// To a validator that is not there, and to one without shares
	must(stakingKeeper.SetDelegation(start, staking.NewDelegation(str(module("lost")), sdk.ValAddress(module("nobody")).String(), sdkmath.LegacyNewDec(5))))
	must(stakingKeeper.SetDelegation(start, staking.NewDelegation(str(module("odd")), empty.OperatorAddress, sdkmath.LegacyNewDec(5))))
	all, err := stakingKeeper.GetAllValidators(start)
	must(err)
	history := staking.NewHistoricalInfo(cmtproto.Header{Height: 99, ChainID: "gaia-app", Time: time.Unix(now-6, 3).UTC(), AppHash: []byte{1, 2}}, staking.Validators{Validators: all, ValidatorCodec: vc}, stakingKeeper.PowerReduction(start))
	must(stakingKeeper.SetHistoricalInfo(start, 99, &history))
	for i, val := range vals[:3] {
		must(app.LiquidKeeper.SetLiquidValidator(start, liquid.LiquidValidator{OperatorAddress: val.String(), LiquidShares: sdkmath.LegacyNewDecWithPrec(int64(i)*15, 1)}))
	}

	// Contracts
	wasm := start.KVStore(app.GetKey("wasm"))
	answer := func(status string) string {
		text := fmt.Sprintf(`{"status":%q,"timestamp":%d}`, status, (now-10)*int64(1e9))
		return `{"ok":"` + base64.StdEncoding.EncodeToString([]byte(text)) + `"}`
	}
	const fine = `{"ok":{"messages":[],"attributes":[],"events":[],"data":null}}`
	code := Contract{response: fine, answer: answer("Active")}.code()
	contractKeeper := wasmkeeper.NewDefaultPermissionKeeper(app.WasmKeeper)
	_, _, err = contractKeeper.Create(start, user, code, &wasmtypes.AccessConfig{Permission: wasmtypes.AccessTypeAnyOfAddresses, Addresses: []string{str(user), str(relayer)}})
	must(err)
	long := append(append([]byte{}, module("contract")...), make([]byte, 12)...)
	short := sdk.AccAddress(long[:20])
	put := func(key []byte, value proto.Message) {
		bz, err := proto.Marshal(value)
		must(err)
		wasm.Set(key, bz)
	}
	other := wasmtypes.CodeInfo{CodeHash: checksumOf([]byte("other")), Creator: str(relayer), InstantiateConfig: wasmtypes.AllowEverybody}
	for _, id := range []uint64{2, 3, 300} {
		put(wasmtypes.GetCodeKey(id), &other)
	}
	put(wasmtypes.GetCodeKey(4), &wasmtypes.CodeInfo{})
	for _, id := range []uint64{1, 3, 300} {
		wasm.Set(wasmtypes.GetPinnedCodeIndexPrefix(id), []byte{})
	}
	contracts := []sdk.AccAddress{long, short}
	for i := 0; i < 103; i++ {
		contracts = append(contracts, checksumOf([]byte{byte(i)}))
	}
	for i, contract := range contracts {
		created := wasmtypes.AbsoluteTxPosition{BlockHeight: uint64(i / 5), TxIndex: uint64(i % 5)}
		info := wasmtypes.ContractInfo{CodeID: 1, Creator: str(user), Label: "a label", Created: &created}
		if i%2 == 1 {
			info.Admin, info.IBCPortID = str(relayer), "wasm."+str(contract)
		}
		if i == 4 {
			info.Created = nil
		}
		put(wasmtypes.GetContractAddressKey(contract), &info)
		entry := wasmtypes.ContractCodeHistoryEntry{Operation: wasmtypes.ContractCodeHistoryOperationTypeInit, CodeID: 1, Updated: &created, Msg: []byte(`{"a":1}`)}
		wasm.Set(wasmtypes.GetContractByCreatedSecondaryIndexKey(contract, entry), []byte{})
		wasm.Set(wasmtypes.GetContractByCreatorSecondaryIndexKey(user, created.Bytes(), contract), []byte{})
		for j := uint64(0); j < 3 && i < 6; j++ {
			put(wasmtypes.GetContractCodeHistoryElementKey(contract, j), &entry)
			entry.Operation, entry.CodeID = wasmtypes.ContractCodeHistoryOperationTypeMigrate, 300
		}
	}
	for i := 0; i < 105; i++ {
		wasm.Set(append(wasmtypes.GetContractStorePrefix(long), fmt.Sprintf("key %03d", i)...), []byte(fmt.Sprintf("value %d", i)))
	}
	wasm.Set(append(wasmtypes.GetContractStorePrefix(short), "key"...), []byte{0xff, 0})
	wasm.Set(wasmtypes.GetContractStorePrefix(short), []byte("without a key"))

	// Light clients
	clients := app.IBCKeeper.ClientKeeper
	height := clientv1.NewHeight(0, 50)
	client := func(id string, contract Contract, isStored bool) {
		checksum := checksumOf(contract.code())
		clients.SetClientState(start, id, &ibcwasm.ClientState{Data: []byte("data"), Checksum: checksum, LatestHeight: height})
		if isStored {
			must(app.WasmClientKeeper.GetChecksums().Set(start, checksum))
		}
	}
	lights := []Contract{
		{response: fine, answer: answer("Active"), records: "message"},
		{response: `{"error":"no such <proof>"}`, answer: answer("Active")},
		{response: fine, answer: answer("Frozen")},
		{response: fine, answer: answer("Expired")},
	}
	for i, light := range lights {
		client(fmt.Sprintf("08-wasm-%d", i), light, i != 3)
	}
	remote := rootmulti.NewStore(dbm.NewMemDB(), log.NewNopLogger(), metrics.NewNoOpMetrics())
	remoteKey := storetypes.NewKVStoreKey("ibc")
	remote.MountStoreWithDB(remoteKey, storetypes.StoreTypeIAVL, nil)
	remote.MountStoreWithDB(storetypes.NewKVStoreKey("bank"), storetypes.StoreTypeIAVL, nil)
	must(remote.LoadLatestVersion())
	for i := 0; i < 20; i++ {
		remote.GetCommitKVStore(remoteKey).Set([]byte(fmt.Sprintf("there/%d", i)), []byte(fmt.Sprintf("value %d", i)))
	}
	root := remote.Commit()
	proven, err := remote.Query(&storetypes.RequestQuery{Path: "/ibc/key", Data: []byte("there/7"), Height: root.Version, Prove: true})
	must(err)
	merkle, err := commitment.ConvertProofs(proven.ProofOps)
	must(err)
	proof, err := proto.Marshal(&merkle)
	must(err)
	hash := checksumOf([]byte("validators"))
	for id, trusting := range map[string]time.Duration{"07-tendermint-0": 14 * 24 * time.Hour, "07-tendermint-1": time.Second} {
		clients.SetClientState(start, id, tm.NewClientState("other-0", tm.DefaultTrustLevel, trusting, 21*24*time.Hour, time.Minute, height, commitment.GetSDKSpecs(), nil))
		clients.SetClientConsensusState(start, id, height, tm.NewConsensusState(start.BlockTime().Add(-10*time.Second), commitment.NewMerkleRoot(root.Hash), hash))
		store := clients.ClientStore(start, id)
		tm.SetProcessedTime(store, height, uint64(now-5)*1e9)
		tm.SetProcessedHeight(store, height, clientv1.NewHeight(0, 99))
		tm.SetIterationKey(store, height)
	}

	r := newRecorder(t, app, start)
	nothing := func(sdk.Context) {}
	gov := module("gov").String()
	storeCode := func(msg proto.Message, change func(sdk.Context)) { r.after("store", msg, change); r.reset() }
	storeCode(&wasmtypes.MsgStoreCode{Sender: str(user), WASMByteCode: code}, nothing)
	for _, light := range lights {
		storeCode(ibcwasm.NewMsgStoreCode(gov, light.code()), func(ctx sdk.Context) {
			must(app.WasmClientKeeper.GetChecksums().Remove(ctx, checksumOf(light.code())))
		})
	}

	raw := func(name string, requests ...hosttypes.QueryRequest) {
		r.after(name, hosttypes.NewMsgModuleQuerySafe(str(user), requests), nothing)
	}
	marshal := func(request proto.Message) []byte {
		bz, err := proto.Marshal(request)
		must(err)
		return bz
	}
	ask := func(path string, request proto.Message) {
		raw(fmt.Sprintf("%s %v", path, request), hosttypes.QueryRequest{Path: path, Data: marshal(request)})
	}
	// Every kind of page
	paged := func(path string, request func(*query.PageRequest) proto.Message) {
		pages := []*query.PageRequest{
			nil, {}, {Limit: 1}, {Limit: 2, CountTotal: true}, {Offset: 1}, {Offset: 1, Limit: 1}, {Offset: 2, Limit: 1, CountTotal: true},
			{Offset: 1000}, {Offset: 1000, CountTotal: true, Limit: 3}, {Key: []byte{1}, Offset: 1}, {Reverse: true}, {Reverse: true, Limit: 2}, {Reverse: true, Limit: 1, Offset: 1, CountTotal: true},
			{Limit: math.MaxUint64}, {Limit: 200}, {Limit: 101}, {Limit: 100}, {Limit: math.MaxUint64, CountTotal: true}, {Limit: math.MaxUint64, Offset: 1}, {Key: []byte{0xff}}, {Key: []byte{0}, Limit: 2}, {Key: []byte{0xff, 0xff}, Reverse: true},
		}
		for _, limit := range []uint64{1, 2} {
			cached, _ := r.ctx.CacheContext()
			first := request(&query.PageRequest{Limit: limit})
			res, err := app.GRPCQueryRouter().Route(path)(cached, &abci.RequestQuery{Data: marshal(first)})
			must(err)
			found, err := pageOf(res.Value)
			must(err)
			if key := found.NextKey; len(key) > 0 {
				pages = append(pages, &query.PageRequest{Key: key}, &query.PageRequest{Key: key, Limit: 1}, &query.PageRequest{Key: key, CountTotal: true}, &query.PageRequest{Key: key, Reverse: true}, &query.PageRequest{Key: key, Reverse: true, Limit: 1})
			}
		}
		for _, page := range pages {
			ask(path, request(page))
		}
		// Go would not write a key that is empty. To it, that is no key.
		data, page := marshal(request(&query.PageRequest{Limit: 1})), []byte{2, 0x18, 1}
		require.Equal(t, 1, bytes.Count(data, page))
		for _, other := range [][]byte{{0x0a, 0}, {0x0a, 0, 0x10, 1}, {0x0a, 0, 0x28, 1}, {0x0a, 0, 0x18, 2, 0x28, 1}, {0x0a, 0, 0x10, 1, 0x18, 1, 0x20, 1, 0x28, 1}, {0x0a, 1, 7, 0x0a, 0, 0x10, 1}} {
			raw(fmt.Sprintf("%s %v with the page %x", path, request(nil), other), hosttypes.QueryRequest{Path: path, Data: bytes.Replace(data, page, append([]byte{byte(len(other))}, other...), 1)})
		}
	}
	addresses := []string{"", " ", "cosmos1", "cosmos1abc", vals[0].String(), str(user), str(relayer), str(module("nobody"))}
	for _, name := range []string{"continuous", "delayed", "periodic", "permanent", "keyed", "interchain", "gov", "lost", "odd"} {
		addresses = append(addresses, str(module(name)))
	}
	operators := []string{"", " ", "cosmosvaloper1", str(user), empty.OperatorAddress, sdk.ValAddress(module("nobody")).String()}
	for _, val := range vals {
		operators = append(operators, val.String())
	}
	denoms := []string{"", "a", "1a", "a b", "a\xffb", "stake", "uatom", metadenom, "aold", "ibc/ABCD", "none"}

	const auth = "/cosmos.auth.v1beta1.Query/"
	paged(auth+"Accounts", func(p *query.PageRequest) proto.Message { return &authtypes.QueryAccountsRequest{Pagination: p} })
	for _, a := range addresses {
		ask(auth+"Account", &authtypes.QueryAccountRequest{Address: a})
		ask(auth+"AccountInfo", &authtypes.QueryAccountInfoRequest{Address: a})
	}
	for _, id := range []uint64{0, 1, 2, 5, 9, 1000, math.MaxUint64} {
		ask(auth+"AccountAddressByID", &authtypes.QueryAccountAddressByIDRequest{AccountId: id})
	}
	ask(auth+"AccountAddressByID", &authtypes.QueryAccountAddressByIDRequest{Id: 1}) //nolint:staticcheck
	ask(auth+"Params", &authtypes.QueryParamsRequest{})
	for _, name := range []string{"", "gov", "mint", "user", "tokenfactory", "transfer", "hyperlane", "feemarket", "consumer_rewards_pool"} {
		ask(auth+"ModuleAccountByName", &authtypes.QueryModuleAccountByNameRequest{Name: name})
		r.reset()
	}
	for i := 0; i < 2; i++ {
		ask(auth+"ModuleAccounts", &authtypes.QueryModuleAccountsRequest{})
	}
	r.reset()

	const banking = "/cosmos.bank.v1beta1.Query/"
	for _, a := range []string{str(user), str(module("delayed")), str(module("nobody"))} {
		for _, resolve := range []bool{false, true} {
			paged(banking+"AllBalances", func(p *query.PageRequest) proto.Message {
				return &bank.QueryAllBalancesRequest{Address: a, Pagination: p, ResolveDenom: resolve}
			})
		}
		paged(banking+"SpendableBalances", func(p *query.PageRequest) proto.Message {
			return &bank.QuerySpendableBalancesRequest{Address: a, Pagination: p}
		})
	}
	paged(banking+"TotalSupply", func(p *query.PageRequest) proto.Message { return &bank.QueryTotalSupplyRequest{Pagination: p} })
	paged(banking+"DenomsMetadata", func(p *query.PageRequest) proto.Message { return &bank.QueryDenomsMetadataRequest{Pagination: p} })
	paged(banking+"SendEnabled", func(p *query.PageRequest) proto.Message { return &bank.QuerySendEnabledRequest{Pagination: p} })
	for _, denom := range []string{"stake", "uatom"} {
		paged(banking+"DenomOwners", func(p *query.PageRequest) proto.Message {
			return &bank.QueryDenomOwnersRequest{Denom: denom, Pagination: p}
		})
		paged(banking+"DenomOwnersByQuery", func(p *query.PageRequest) proto.Message {
			return &bank.QueryDenomOwnersByQueryRequest{Denom: denom, Pagination: p}
		})
	}
	ask(banking+"SendEnabled", &bank.QuerySendEnabledRequest{Denoms: denoms})
	ask(banking+"SendEnabled", &bank.QuerySendEnabledRequest{Denoms: []string{"uatom", "stake", "uatom"}, Pagination: &query.PageRequest{Limit: 1}})
	ask(banking+"Params", &bank.QueryParamsRequest{})
	for _, a := range addresses {
		ask(banking+"AllBalances", &bank.QueryAllBalancesRequest{Address: a})
		ask(banking+"SpendableBalances", &bank.QuerySpendableBalancesRequest{Address: a})
		for _, denom := range denoms {
			ask(banking+"Balance", &bank.QueryBalanceRequest{Address: a, Denom: denom})
			ask(banking+"SpendableBalanceByDenom", &bank.QuerySpendableBalanceByDenomRequest{Address: a, Denom: denom})
		}
	}
	for _, denom := range denoms {
		ask(banking+"SupplyOf", &bank.QuerySupplyOfRequest{Denom: denom})
		ask(banking+"DenomMetadata", &bank.QueryDenomMetadataRequest{Denom: denom})
		ask(banking+"DenomMetadataByQueryString", &bank.QueryDenomMetadataByQueryStringRequest{Denom: denom})
		ask(banking+"DenomOwners", &bank.QueryDenomOwnersRequest{Denom: denom})
		ask(banking+"DenomOwnersByQuery", &bank.QueryDenomOwnersByQueryRequest{Denom: denom})
	}

	const stake = "/cosmos.staking.v1beta1.Query/"
	for _, status := range []string{"", "BOND_STATUS_BONDED", "BOND_STATUS_UNBONDED"} {
		paged(stake+"Validators", func(p *query.PageRequest) proto.Message {
			return &staking.QueryValidatorsRequest{Status: status, Pagination: p}
		})
	}
	for _, status := range []string{"BOND_STATUS_UNBONDING", "BOND_STATUS_UNSPECIFIED", "bond_status_bonded", "x"} {
		ask(stake+"Validators", &staking.QueryValidatorsRequest{Status: status})
	}
	paged(stake+"ValidatorDelegations", func(p *query.PageRequest) proto.Message {
		return &staking.QueryValidatorDelegationsRequest{ValidatorAddr: vals[0].String(), Pagination: p}
	})
	paged(stake+"ValidatorUnbondingDelegations", func(p *query.PageRequest) proto.Message {
		return &staking.QueryValidatorUnbondingDelegationsRequest{ValidatorAddr: vals[0].String(), Pagination: p}
	})
	paged(stake+"DelegatorDelegations", func(p *query.PageRequest) proto.Message {
		return &staking.QueryDelegatorDelegationsRequest{DelegatorAddr: str(user), Pagination: p}
	})
	paged(stake+"DelegatorUnbondingDelegations", func(p *query.PageRequest) proto.Message {
		return &staking.QueryDelegatorUnbondingDelegationsRequest{DelegatorAddr: str(user), Pagination: p}
	})
	paged(stake+"DelegatorValidators", func(p *query.PageRequest) proto.Message {
		return &staking.QueryDelegatorValidatorsRequest{DelegatorAddr: str(user), Pagination: p}
	})
	paged(stake+"Redelegations", func(p *query.PageRequest) proto.Message {
		return &staking.QueryRedelegationsRequest{DelegatorAddr: str(user), Pagination: p}
	})
	paged(stake+"Redelegations", func(p *query.PageRequest) proto.Message {
		return &staking.QueryRedelegationsRequest{SrcValidatorAddr: vals[0].String(), Pagination: p}
	})
	for _, v := range operators {
		ask(stake+"Validator", &staking.QueryValidatorRequest{ValidatorAddr: v})
		ask(stake+"ValidatorDelegations", &staking.QueryValidatorDelegationsRequest{ValidatorAddr: v})
		ask(stake+"ValidatorUnbondingDelegations", &staking.QueryValidatorUnbondingDelegationsRequest{ValidatorAddr: v})
		ask(stake+"Redelegations", &staking.QueryRedelegationsRequest{SrcValidatorAddr: v})
		for _, a := range []string{"", "x", str(user), str(relayer), str(module("lost")), str(module("odd"))} {
			ask(stake+"Delegation", &staking.QueryDelegationRequest{DelegatorAddr: a, ValidatorAddr: v})
			ask(stake+"UnbondingDelegation", &staking.QueryUnbondingDelegationRequest{DelegatorAddr: a, ValidatorAddr: v})
			ask(stake+"DelegatorValidator", &staking.QueryDelegatorValidatorRequest{DelegatorAddr: a, ValidatorAddr: v})
			ask(stake+"Redelegations", &staking.QueryRedelegationsRequest{DelegatorAddr: a, SrcValidatorAddr: v})
			ask(stake+"Redelegations", &staking.QueryRedelegationsRequest{DelegatorAddr: a, SrcValidatorAddr: v, DstValidatorAddr: vals[1].String()})
			ask(stake+"Redelegations", &staking.QueryRedelegationsRequest{DelegatorAddr: a, DstValidatorAddr: v})
		}
	}
	for _, a := range addresses {
		ask(stake+"DelegatorDelegations", &staking.QueryDelegatorDelegationsRequest{DelegatorAddr: a})
		ask(stake+"DelegatorUnbondingDelegations", &staking.QueryDelegatorUnbondingDelegationsRequest{DelegatorAddr: a})
		ask(stake+"DelegatorValidators", &staking.QueryDelegatorValidatorsRequest{DelegatorAddr: a})
	}
	for _, h := range []int64{-1, 0, 98, 99, 100} {
		ask(stake+"HistoricalInfo", &staking.QueryHistoricalInfoRequest{Height: h}) //nolint:staticcheck
	}
	ask(stake+"Pool", &staking.QueryPoolRequest{})
	r.reset()
	ask(stake+"Params", &staking.QueryParamsRequest{})

	const contract = "/cosmwasm.wasm.v1.Query/"
	paged(contract+"ContractHistory", func(p *query.PageRequest) proto.Message {
		return &wasmtypes.QueryContractHistoryRequest{Address: str(long), Pagination: p}
	})
	paged(contract+"ContractHistory", func(p *query.PageRequest) proto.Message {
		return &wasmtypes.QueryContractHistoryRequest{Address: str(short), Pagination: p}
	})
	paged(contract+"ContractsByCode", func(p *query.PageRequest) proto.Message {
		return &wasmtypes.QueryContractsByCodeRequest{CodeId: 1, Pagination: p}
	})
	paged(contract+"ContractsByCreator", func(p *query.PageRequest) proto.Message {
		return &wasmtypes.QueryContractsByCreatorRequest{CreatorAddress: str(user), Pagination: p}
	})
	for _, a := range []sdk.AccAddress{long, short} {
		paged(contract+"AllContractState", func(p *query.PageRequest) proto.Message {
			return &wasmtypes.QueryAllContractStateRequest{Address: str(a), Pagination: p}
		})
	}
	paged(contract+"Codes", func(p *query.PageRequest) proto.Message { return &wasmtypes.QueryCodesRequest{Pagination: p} })
	paged(contract+"PinnedCodes", func(p *query.PageRequest) proto.Message { return &wasmtypes.QueryPinnedCodesRequest{Pagination: p} })
	for _, id := range []uint64{0, 1, 4, 5, 300, math.MaxUint64} {
		ask(contract+"CodeInfo", &wasmtypes.QueryCodeInfoRequest{CodeId: id})
		ask(contract+"ContractsByCode", &wasmtypes.QueryContractsByCodeRequest{CodeId: id})
		if id != 4 && id != 300 { // Their code is not there.
			ask(contract+"Code", &wasmtypes.QueryCodeRequest{CodeId: id})
		}
	}
	ask(contract+"Params", &wasmtypes.QueryParamsRequest{})
	for _, a := range append(addresses, str(long), str(short), str(contracts[3]), str(contracts[4])) {
		ask(contract+"ContractInfo", &wasmtypes.QueryContractInfoRequest{Address: a})
		ask(contract+"ContractHistory", &wasmtypes.QueryContractHistoryRequest{Address: a})
		ask(contract+"ContractsByCreator", &wasmtypes.QueryContractsByCreatorRequest{CreatorAddress: a})
		ask(contract+"ContractsByCreator", &wasmtypes.QueryContractsByCreatorRequest{CreatorAddress: a, Pagination: &query.PageRequest{Offset: 1}})
		ask(contract+"AllContractState", &wasmtypes.QueryAllContractStateRequest{Address: a, Pagination: &query.PageRequest{Limit: 3}})
		for _, key := range []string{"", "key", "key 007", "none"} {
			ask(contract+"RawContractState", &wasmtypes.QueryRawContractStateRequest{Address: a, QueryData: []byte(key)})
		}
		bz := marshal(&wasmtypes.QueryRawContractStateRequest{Address: a, QueryData: []byte("key")})
		raw("raw state, empty key", hosttypes.QueryRequest{Path: contract + "RawContractState", Data: append(bz, 0x12, 0)})
	}
	sum := hex.EncodeToString(checksumOf(code))
	builds := []wasmtypes.QueryBuildAddressRequest{
		{CodeHash: sum, CreatorAddress: str(user), Salt: "00ff"},
		{CodeHash: sum, CreatorAddress: str(long), Salt: "00FF", InitArgs: []byte(`{"a":1}`)},
		{CodeHash: sum, CreatorAddress: str(user), Salt: "00ff", InitArgs: []byte(`{"a":1,"a":2}`)},
		{CodeHash: sum, CreatorAddress: str(user), Salt: "00ff", InitArgs: []byte(`{`)},
		{CodeHash: sum, CreatorAddress: str(user)},
		{CodeHash: sum, CreatorAddress: str(user), Salt: "0"},
		{CodeHash: sum, CreatorAddress: str(user), Salt: "0g"},
		{CodeHash: sum, CreatorAddress: str(user), Salt: hex.EncodeToString(make([]byte, 64))},
		{CodeHash: sum, CreatorAddress: str(user), Salt: hex.EncodeToString(make([]byte, 65))},
		{CodeHash: sum, Salt: "00"},
		{CodeHash: sum, CreatorAddress: "cosmos1abc", Salt: "00"},
		{CreatorAddress: str(user), Salt: "00"},
		{CodeHash: "zz", CreatorAddress: str(user), Salt: "00"},
		{CodeHash: "\xff\xff", CreatorAddress: str(user), Salt: "00"},
		{CodeHash: sum + "00", CreatorAddress: str(user), Salt: "00"},
	}
	for _, build := range builds {
		ask(contract+"BuildAddress", &build)
	}
	raw("address, empty arguments", hosttypes.QueryRequest{Path: contract + "BuildAddress", Data: append(marshal(&builds[0]), 0x22, 0)})

	const liquids = "/gaia.liquid.v1beta1.Query/"
	paged(liquids+"LiquidValidators", func(p *query.PageRequest) proto.Message { return &liquid.QueryLiquidValidatorsRequest{Pagination: p} })
	ask(liquids+"Params", &liquid.QueryParamsRequest{})

	const membership = "/ibc.core.client.v1.Query/VerifyMembership"
	there := commitmentv2.NewMerklePath([]byte("ibc"), []byte("there/7"))
	for _, id := range []string{"07-tendermint-0", "07-tendermint-1", "07-tendermint-9", "08-wasm-0", "08-wasm-1", "08-wasm-2", "08-wasm-3", "08-wasm-9", "09-localhost", "06-solomachine-0", "10-attestations-0", "tendermint", "", "a/b", "x-1"} {
		good := clientv1.QueryVerifyMembershipRequest{ClientId: id, Proof: proof, ProofHeight: height, MerklePath: there, Value: []byte("value 7")}
		ask(membership, &good)
		for i := 0; i < 10; i++ {
			bad := good
			switch i {
			case 0:
				bad.Proof = nil
			case 1:
				bad.ProofHeight = clientv1.ZeroHeight()
			case 2:
				bad.MerklePath = commitmentv2.MerklePath{}
			case 3:
				bad.Value = nil
			case 4:
				bad.Value = []byte("value 8")
			case 5:
				bad.ProofHeight = clientv1.NewHeight(0, 51)
			case 6:
				bad.TimeDelay = 6 * 1e9
			case 7:
				bad.BlockDelay = 2
			case 8:
				bad.Proof = []byte{1}
			case 9:
				bad.MerklePath = commitmentv2.NewMerklePath([]byte("ibc"), []byte("\xffthere/7"))
			}
			ask(membership, &bad)
		}
		delayed := good
		delayed.TimeDelay, delayed.BlockDelay = 5*1e9, 1
		ask(membership, &delayed)
	}

	// Requests that Go may not be able to read
	paths := []string{}
	seen := map[string]bool{}
	for _, c := range r.cases {
		var msg hosttypes.MsgModuleQuerySafe
		if c.Type != sdk.MsgTypeURL(&msg) {
			continue
		}
		must(proto.Unmarshal(c.Value, &msg))
		if !seen[msg.Requests[0].Path] {
			seen[msg.Requests[0].Path] = true
			paths = append(paths, msg.Requests[0].Path)
		}
	}
	require.Len(t, paths, 49)
	for _, path := range paths {
		for _, odd := range []string{"", "0a", "0a05", "0a02fffe", "0a0201ff", "1202fffe", "12020801", "08", "0801", "08ffffffffffffffffffff01", "0b", "0c", "0f00", "00", "1001", "120180", "7a00", "7801", "a00601", "a00612", "0a020aff"} {
			bz, err := hex.DecodeString(odd)
			must(err)
			raw(path+" with "+odd, hosttypes.QueryRequest{Path: path, Data: bz})
		}
		r.reset()
	}

	// Messages with other numbers of queries, and queries that nobody may make
	params := hosttypes.QueryRequest{Path: stake + "Params"}
	supply := hosttypes.QueryRequest{Path: banking + "SupplyOf", Data: marshal(&bank.QuerySupplyOfRequest{Denom: "stake"})}
	member := hosttypes.QueryRequest{Path: membership, Data: marshal(&clientv1.QueryVerifyMembershipRequest{ClientId: "07-tendermint-0", Proof: proof, ProofHeight: height, MerklePath: there, Value: []byte("value 7")})}
	raw("none")
	raw("two", params, supply)
	raw("two of the same", supply, supply)
	raw("proofs", supply, member, member, supply)
	raw("the second one fails", supply, hosttypes.QueryRequest{Path: banking + "SupplyOf"})
	for _, path := range []string{"", "x", "/", stake, stake + "params", stake + "Params/", "/cosmos.gov.v1.Query/Params", contract + "SmartContractState", contract + "WasmLimitsConfig", liquids + "LiquidValidator", auth + "Bech32Prefix", "/ibc.core.client.v1.Query/ClientState", "/cosmos.\xff"} {
		raw("path "+path, supply, hosttypes.QueryRequest{Path: path})
	}
	for _, signer := range []string{"", " ", "cosmos1abc", vals[0].String(), str(long)} {
		r.after("signer "+signer, hosttypes.NewMsgModuleQuerySafe(signer, []hosttypes.QueryRequest{params}), nothing)
	}
	r.after("odd signer and no queries", hosttypes.NewMsgModuleQuerySafe("x", nil), nothing)
	r.save()
}
