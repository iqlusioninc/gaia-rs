// Writes module_queries.json, which src/query.rs reads: how Gaia answers
// queries of the modules that it does not have from the Cosmos SDK, or has in
// other versions than Celestia. In a checkout of Gaia v29.2.1, put this file,
// recorder_test.go, limits_test.go and client_code_test.go into a directory of
// their own below app/ and run
//
//	OUT=<path of module_queries.json> go test -run ModuleQueries ./app/<directory>/
package clientcode

import (
	"bytes"
	"fmt"
	"math"
	"strings"
	"testing"
	"time"

	"github.com/cosmos/gogoproto/proto"
	tokenfactory "github.com/cosmos/tokenfactory/x/tokenfactory/types"
	feemarket "github.com/skip-mev/feemarket/x/feemarket/types"
	"github.com/stretchr/testify/require"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"

	errorsmod "cosmossdk.io/errors"
	sdkmath "cosmossdk.io/math"
	evidence "cosmossdk.io/x/evidence/types"

	abci "github.com/cometbft/cometbft/abci/types"

	wasm "github.com/CosmWasm/wasmd/x/wasm/types"
	ratelimit "github.com/cosmos/ibc-apps/modules/rate-limiting/v10/types"
	ibcwasm "github.com/cosmos/ibc-go/modules/light-clients/08-wasm/v10/types"
	controller "github.com/cosmos/ibc-go/v10/modules/apps/27-interchain-accounts/controller/types"
	host "github.com/cosmos/ibc-go/v10/modules/apps/27-interchain-accounts/host/types"
	ica "github.com/cosmos/ibc-go/v10/modules/apps/27-interchain-accounts/types"
	transfer "github.com/cosmos/ibc-go/v10/modules/apps/transfer/types"
	clientv1 "github.com/cosmos/ibc-go/v10/modules/core/02-client/types"
	clientv2 "github.com/cosmos/ibc-go/v10/modules/core/02-client/v2/types"
	channelv1 "github.com/cosmos/ibc-go/v10/modules/core/04-channel/types"
	channelv2 "github.com/cosmos/ibc-go/v10/modules/core/04-channel/v2/types"

	sdk "github.com/cosmos/cosmos-sdk/types"
	sdkerrors "github.com/cosmos/cosmos-sdk/types/errors"
	"github.com/cosmos/cosmos-sdk/types/query"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	mint "github.com/cosmos/cosmos-sdk/x/mint/types"
	staking "github.com/cosmos/cosmos-sdk/x/staking/types"

	liquid "github.com/cosmos/gaia/v29/x/liquid/types"
)

// asABCI is gRPCErrorToSDKError in baseapp.
func asABCI(err error) error {
	s, ok := status.FromError(err)
	if !ok {
		return errorsmod.Wrap(sdkerrors.ErrInvalidRequest, err.Error())
	}
	switch s.Code() {
	case codes.NotFound:
		return errorsmod.Wrap(sdkerrors.ErrKeyNotFound, err.Error())
	case codes.InvalidArgument, codes.FailedPrecondition:
		return errorsmod.Wrap(sdkerrors.ErrInvalidRequest, err.Error())
	case codes.Unauthenticated:
		return errorsmod.Wrap(sdkerrors.ErrUnauthorized, err.Error())
	default:
		return errorsmod.Wrap(sdkerrors.ErrUnknownRequest, err.Error())
	}
}

// ask records the answer to a query. The state stays as it is.
func (r *Recorder) ask(path string, request []byte) []byte {
	handler := r.app.GRPCQueryRouter().Route(path)
	require.NotNil(r.t, handler, path)
	c := Case{Name: fmt.Sprintf("%s %x", path, request), Type: path, Value: append([]byte{}, request...), Events: [][]any{}}
	ctx, _ := r.ctx.CacheContext()
	func() {
		defer func() {
			if caught := recover(); caught != nil {
				c.Error = []any{"undefined", 111222, fmt.Sprintf("%v: panic", caught)}
			}
		}()
		res, err := handler(ctx, &abci.RequestQuery{Data: request, Path: path})
		if err != nil {
			space, code, log := errorsmod.ABCIInfo(asABCI(err), false)
			c.Error = []any{space, code, strings.ReplaceAll(log, "\u00a0", " ")}
			return
		}
		c.Data = res.Value
	}()
	r.cases = append(r.cases, c)
	return c.Data
}

// query is the same for a request that is not encoded yet.
func (r *Recorder) query(request proto.Message) []byte {
	name := proto.MessageName(request)
	dot := strings.LastIndex(name, ".")
	method := strings.TrimSuffix(strings.TrimPrefix(name[dot+1:], "Query"), "Request")
	value, err := proto.Marshal(request)
	require.NoError(r.t, err)
	return r.ask("/"+name[:dot]+".Query/"+method, value)
}

func pages() []*query.PageRequest {
	return []*query.PageRequest{
		nil,
		{},
		{Limit: 1},
		{Limit: 2, CountTotal: true},
		{Limit: 1, Offset: 1},
		{Limit: 1, Offset: 1, CountTotal: true},
		{Limit: 2, Reverse: true},
		{Limit: 1, Offset: 1, Reverse: true},
		{Limit: 5, Offset: 100},
		{Limit: math.MaxUint64},
		{Limit: math.MaxUint64, Offset: 1},
		{Offset: math.MaxUint64, Limit: 2},
		{Key: []byte{1}},
		{Key: []byte{0, 0, 0, 0, 0, 0, 0, 2}, Limit: 1},
		{Key: []byte{0, 0, 0, 0, 0, 0, 0, 2}, Limit: 1, Reverse: true},
		{Key: []byte{255}},
		{Key: []byte{1}, Offset: 1},
	}
}

func TestModuleQueries(t *testing.T) {
	recorded = append(recorded, "evidence", "consensus")
	app, start := setup(t)
	all, err := app.StakingKeeper.GetAllDelegations(start)
	require.NoError(t, err)
	delegator, validator := all[0].DelegatorAddress, all[0].ValidatorAddress
	other := authtypes.NewModuleAddress("other").String()
	nobody := authtypes.NewModuleAddress("nobody").String()
	r := newRecorder(t, app, start)

	addresses := []string{delegator, other, nobody, "", "x", validator, strings.ToUpper(delegator)}
	denoms := []string{"stake", "uatom", "nothing", "", "a/b", "factory/" + delegator + "/one", "factory/" + delegator + "/two", "factory/" + other + "/three", "factory/x/one", validator + "/1", validator + "/2", validator + "/9", "ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2"}
	clients := []string{"07-tendermint-0", "07-tendermint-1", "08-wasm-0", "client-2", "07-tendermint-99", "", "x", "a/b", strings.Repeat("c", 65)}
	channels := []string{"channel-0", "channel-1", "07-tendermint-0", "channel-99", "", "x"}
	hashes := []string{}

	askAll := func() {
		for _, message := range []proto.Message{
			&mint.QueryParamsRequest{}, &mint.QueryInflationRequest{}, &mint.QueryAnnualProvisionsRequest{},
			&feemarket.ParamsRequest{}, &feemarket.StateRequest{}, &feemarket.GasPricesRequest{},
			&tokenfactory.QueryParamsRequest{},
			&ratelimit.QueryAllRateLimitsRequest{}, &ratelimit.QueryAllBlacklistedDenomsRequest{}, &ratelimit.QueryAllWhitelistedAddressesRequest{},
			&transfer.QueryParamsRequest{}, &controller.QueryParamsRequest{}, &host.QueryParamsRequest{},
			&liquid.QueryParamsRequest{}, &liquid.QueryLastTokenizeShareRecordIdRequest{}, &liquid.QueryTotalTokenizeSharedAssetsRequest{}, &liquid.QueryTotalLiquidStaked{},
			&wasm.QueryWasmLimitsConfigRequest{},
		} {
			name := proto.MessageName(message)
			switch {
			case strings.HasPrefix(name, "feemarket"):
				dot := strings.LastIndex(name, ".")
				r.ask("/"+name[:dot]+".Query/"+strings.TrimSuffix(name[dot+1:], "Request"), nil)
			case strings.HasSuffix(name, "QueryTotalLiquidStaked"):
				r.ask("/gaia.liquid.v1beta1.Query/TotalLiquidStaked", nil)
			default:
				r.query(message)
			}
		}
		for _, denom := range denoms {
			value, err := (&feemarket.GasPriceRequest{Denom: denom}).Marshal()
			require.NoError(t, err)
			r.ask("/feemarket.feemarket.v1.Query/GasPrice", value)
			r.query(&tokenfactory.QueryDenomAuthorityMetadataRequest{Denom: denom})
			r.query(&transfer.QueryTotalEscrowForDenomRequest{Denom: denom})
			r.query(&transfer.QueryDenomRequest{Hash: denom})
			r.query(&transfer.QueryDenomHashRequest{Trace: denom})
			r.query(&liquid.QueryTokenizeShareRecordByDenomRequest{Denom: denom})
			for _, id := range append(channels, clients...) {
				r.query(&ratelimit.QueryRateLimitRequest{Denom: denom, ChannelOrClientId: id})
			}
		}
		for _, trace := range []string{"transfer/channel-0/uatom", "transfer/channel-0/transfer/channel-1/uosmo", "transfer/channel-0/nothing", "transfer/channel-0", "transfer//uatom", "/", " ", "transfer/channel-0/ "} {
			r.query(&transfer.QueryDenomHashRequest{Trace: trace})
		}
		for _, hash := range append(hashes, "ibc/", "zz", "00", strings.Repeat("00", 32), strings.Repeat("0", 63)) {
			for _, text := range []string{hash, "ibc/" + hash, strings.ToLower(hash)} {
				r.query(&transfer.QueryDenomRequest{Hash: text})
			}
		}
		for _, address := range addresses {
			r.query(&tokenfactory.QueryDenomsFromCreatorRequest{Creator: address})
			r.query(&tokenfactory.QueryDenomsFromAdminRequest{Admin: address})
			r.query(&liquid.QueryLiquidValidatorRequest{ValidatorAddr: address})
			r.query(&liquid.QueryTokenizeShareRecordsOwnedRequest{Owner: address})
			r.query(&liquid.QueryTokenizeShareRecordRewardRequest{OwnerAddress: address})
			r.query(&liquid.QueryTokenizeShareLockInfo{Address: address})
			for _, connection := range []string{"connection-0", "connection-1", "", "x"} {
				r.query(&controller.QueryInterchainAccountRequest{Owner: address, ConnectionId: connection})
			}
		}
		for _, id := range []uint64{0, 1, 2, 3, 9, math.MaxUint64} {
			r.query(&liquid.QueryTokenizeShareRecordByIdRequest{Id: id})
		}
		for _, chain := range []string{"chain-0", "chain-1", "chain-9", ""} {
			r.query(&ratelimit.QueryRateLimitsByChainIdRequest{ChainId: chain})
		}
		for _, port := range []string{"transfer", "", "x", "a/b"} {
			for _, channel := range append(channels, clients...) {
				r.query(&transfer.QueryEscrowAddressRequest{PortId: port, ChannelId: channel})
			}
		}
		for _, id := range append(channels, clients...) {
			r.query(&ratelimit.QueryRateLimitsByChannelOrClientIdRequest{ChannelOrClientId: id})
			r.query(&clientv1.QueryClientCreatorRequest{ClientId: id})
			r.query(&clientv2.QueryCounterpartyInfoRequest{ClientId: id})
			r.query(&clientv2.QueryConfigRequest{ClientId: id})
			r.query(&channelv2.QueryNextSequenceSendRequest{ClientId: id})
			for _, sequence := range []uint64{0, 1, 2, 3, 300} {
				r.query(&channelv2.QueryPacketCommitmentRequest{ClientId: id, Sequence: sequence})
				r.query(&channelv2.QueryPacketAcknowledgementRequest{ClientId: id, Sequence: sequence})
				r.query(&channelv2.QueryPacketReceiptRequest{ClientId: id, Sequence: sequence})
			}
			for _, sequences := range [][]uint64{nil, {0}, {1}, {1, 2, 3, 300}, {300, 3, 3, 1}, {1, 0, 2}} {
				r.query(&channelv2.QueryUnreceivedPacketsRequest{ClientId: id, Sequences: sequences})
				r.query(&channelv2.QueryUnreceivedAcksRequest{ClientId: id, PacketAckSequences: sequences})
				r.query(&channelv2.QueryPacketAcknowledgementsRequest{ClientId: id, PacketCommitmentSequences: sequences})
			}
		}
		for _, page := range pages() {
			r.query(&transfer.QueryDenomsRequest{Pagination: page})
			r.query(&liquid.QueryLiquidValidatorsRequest{Pagination: page})
			r.query(&liquid.QueryAllTokenizeShareRecordsRequest{Pagination: page})
			r.query(&evidence.QueryAllEvidenceRequest{Pagination: page})
			r.query(&ibcwasm.QueryChecksumsRequest{Pagination: page})
			for _, id := range []string{"07-tendermint-0", "07-tendermint-1", "07-tendermint-99"} {
				r.query(&channelv2.QueryPacketCommitmentsRequest{ClientId: id, Pagination: page})
				r.query(&channelv2.QueryPacketAcknowledgementsRequest{ClientId: id, Pagination: page})
			}
		}
		for _, checksum := range []string{"", "x", "00", strings.Repeat("00", 32), strings.Repeat("0", 64) + "0"} {
			r.query(&ibcwasm.QueryCodeRequest{Checksum: checksum})
			r.query(&evidence.QueryEvidenceRequest{Hash: checksum})
		}
	}
	// What a chain has that has just started.
	askAll()
	first := len(r.cases)

	r.ctx, _ = start.CacheContext()
	ctx := r.ctx
	run := func(message sdk.Msg) {
		_, err := app.MsgServiceRouter().Handler(message)(ctx, message)
		require.NoError(t, err, proto.MessageName(message))
	}
	params, err := app.LiquidKeeper.GetParams(ctx)
	require.NoError(t, err)
	params.GlobalLiquidStakingCap, params.ValidatorLiquidStakingCap = sdkmath.LegacyOneDec(), sdkmath.LegacyOneDec()
	require.NoError(t, app.LiquidKeeper.SetParams(ctx, params))
	// The validator starts with a single share, for a million tokens.
	run(&staking.MsgDelegate{DelegatorAddress: delegator, ValidatorAddress: validator, Amount: sdk.NewInt64Coin(sdk.DefaultBondDenom, 1e13)})
	for i, owner := range []string{delegator, other, delegator} {
		run(&liquid.MsgTokenizeShares{DelegatorAddress: delegator, ValidatorAddress: validator, Amount: sdk.NewInt64Coin(sdk.DefaultBondDenom, int64(1e9+7*i)), TokenizedShareOwner: owner})
	}
	run(&liquid.MsgDisableTokenizeShares{DelegatorAddress: delegator})
	run(&liquid.MsgDisableTokenizeShares{DelegatorAddress: other})
	run(&liquid.MsgEnableTokenizeShares{DelegatorAddress: other})

	for _, name := range []string{"one", "two"} {
		run(&tokenfactory.MsgCreateDenom{Sender: delegator, Subdenom: name})
	}
	require.NoError(t, app.BankKeeper.SendCoins(ctx, sdk.MustAccAddressFromBech32(delegator), sdk.MustAccAddressFromBech32(other), sdk.NewCoins(sdk.NewInt64Coin(sdk.DefaultBondDenom, 1_000_000_000))))
	run(&tokenfactory.MsgCreateDenom{Sender: other, Subdenom: "three"})
	run(&tokenfactory.MsgChangeAdmin{Sender: delegator, Denom: "factory/" + delegator + "/two", NewAdmin: other})

	percent, amount := sdkmath.NewInt(10), sdkmath.NewInt(1000)
	for _, path := range [][2]string{{"stake", "channel-0"}, {"uatom", "channel-0"}, {"stake", "07-tendermint-0"}, {"a/b", "channel-1"}} {
		app.RatelimitKeeper.SetRateLimit(ctx, ratelimit.RateLimit{
			Path:  &ratelimit.Path{Denom: path[0], ChannelOrClientId: path[1]},
			Quota: &ratelimit.Quota{MaxPercentSend: percent, MaxPercentRecv: percent, DurationHours: 24},
			Flow:  &ratelimit.Flow{Inflow: sdkmath.ZeroInt(), Outflow: amount, ChannelValue: amount},
		})
	}
	app.RatelimitKeeper.AddDenomToBlacklist(ctx, "uatom")
	app.RatelimitKeeper.AddDenomToBlacklist(ctx, "bad")
	app.RatelimitKeeper.SetWhitelistedAddressPair(ctx, ratelimit.WhitelistedAddressPair{Sender: other, Receiver: nobody})
	app.RatelimitKeeper.SetWhitelistedAddressPair(ctx, ratelimit.WhitelistedAddressPair{Sender: delegator, Receiver: "x"})

	for _, denom := range []transfer.Denom{
		transfer.NewDenom("uatom", transfer.NewHop("transfer", "channel-0")),
		transfer.NewDenom("uosmo", transfer.NewHop("transfer", "channel-0"), transfer.NewHop("transfer", "channel-1")),
		transfer.NewDenom("a/b", transfer.NewHop("transfer", "07-tendermint-0")),
	} {
		app.TransferKeeper.SetDenom(ctx, denom)
		hashes = append(hashes, denom.Hash().String())
	}
	app.IBCKeeper.ChannelKeeper.SetChannel(ctx, "transfer", "channel-0", channelv1.NewChannel(channelv1.OPEN, channelv1.UNORDERED, channelv1.NewCounterparty("transfer", "channel-7"), []string{"connection-0"}, transfer.V1))
	app.TransferKeeper.SetTotalEscrowForDenom(ctx, sdk.NewInt64Coin("stake", 5))
	app.TransferKeeper.SetTotalEscrowForDenom(ctx, sdk.NewInt64Coin("a/b", 7))
	port, err := ica.NewControllerPortID(delegator)
	require.NoError(t, err)
	app.ICAControllerKeeper.SetInterchainAccountAddress(ctx, "connection-0", port, other)

	app.IBCKeeper.ClientKeeper.SetClientCreator(ctx, "07-tendermint-0", sdk.MustAccAddressFromBech32(other))
	v2 := app.IBCKeeper.ClientV2Keeper
	v2.SetClientCounterparty(ctx, "07-tendermint-0", clientv2.NewCounterpartyInfo([][]byte{[]byte("ibc"), {}}, "client-2"))
	v2.SetClientCounterparty(ctx, "07-tendermint-1", clientv2.NewCounterpartyInfo(nil, "08-wasm-0"))
	v2.SetConfig(ctx, "07-tendermint-0", clientv2.NewConfig(other, delegator))
	packets := app.IBCKeeper.ChannelKeeperV2
	packets.SetNextSequenceSend(ctx, "07-tendermint-0", 300)
	packets.SetNextSequenceSend(ctx, "07-tendermint-1", 1)
	for _, sequence := range []uint64{1, 3, 256, 300} {
		packets.SetPacketCommitment(ctx, "07-tendermint-0", sequence, bytes.Repeat([]byte{byte(sequence)}, 32))
		packets.SetPacketAcknowledgement(ctx, "07-tendermint-0", sequence, bytes.Repeat([]byte{byte(sequence), 1}, 16))
		packets.SetPacketReceipt(ctx, "07-tendermint-0", sequence)
	}
	packets.SetPacketCommitment(ctx, "07-tendermint-1", 2, []byte{1})

	for i := range byte(3) {
		require.NoError(t, app.WasmClientKeeper.GetChecksums().Set(ctx, bytes.Repeat([]byte{i + 1}, 32)))
		proof := &evidence.Equivocation{Height: int64(i) + 1, Time: time.Unix(now, 5).UTC(), Power: 7, ConsensusAddress: sdk.ConsAddress(bytes.Repeat([]byte{i}, 20)).String()}
		require.NoError(t, app.EvidenceKeeper.Evidences.Set(ctx, proof.Hash(), proof))
	}
	bonded, err := app.StakingKeeper.Validator(ctx, sdk.ValAddress(sdk.MustAccAddressFromBech32(delegator)))
	if err != nil {
		address, err := sdk.ValAddressFromBech32(validator)
		require.NoError(t, err)
		bonded, err = app.StakingKeeper.Validator(ctx, address)
		require.NoError(t, err)
	}
	require.NoError(t, app.DistrKeeper.AllocateTokensToValidator(ctx, bonded, sdk.NewDecCoins(sdk.NewInt64DecCoin("stake", 123_456_789), sdk.NewInt64DecCoin("uatom", 77_777_777))))
	market, err := app.FeeMarketKeeper.GetState(ctx)
	require.NoError(t, err)
	market.BaseGasPrice, market.LearningRate, market.Window = sdkmath.LegacyMustNewDecFromStr("0.012345678901234567"), sdkmath.LegacyMustNewDecFromStr("0.125"), []uint64{0, 5, 1 << 40}
	require.NoError(t, app.FeeMarketKeeper.SetState(ctx, market))

	before, count := kvs(r.base, r.dump(ctx)), len(r.cases)
	askAll()
	require.NotEmpty(t, before)
	// The state stays, as nothing changes it.
	r.cases[count].Before = before
	r.cases[first-1].Reset = true
	r.save()
}
