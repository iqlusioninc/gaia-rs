// Writes signed.json, which src/go_cases.rs reads: what Gaia does with whole
// transactions, from their signatures to paying the fee. In a checkout of Gaia
// v29.2.1, put this file, limits_test.go, recorder_test.go and
// client_code_test.go into a directory of their own below app/ and run
//
//	OUT=<path of signed.json> go test -run Signed ./app/<directory>/
//
// SEED and MARKETS change the random settings of the fee market, and how many
// there are.
package clientcode

import (
	"fmt"
	"math/rand"
	"os"
	"slices"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/encoding/protowire"
	"google.golang.org/protobuf/types/known/anypb"

	"cosmossdk.io/core/header"
	errorsmod "cosmossdk.io/errors"
	"cosmossdk.io/math"
	"cosmossdk.io/x/feegrant"
	txsigning "cosmossdk.io/x/tx/signing"

	abci "github.com/cometbft/cometbft/abci/types"
	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"

	"github.com/cosmos/cosmos-sdk/baseapp"
	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	"github.com/cosmos/cosmos-sdk/crypto/keys/ed25519"
	"github.com/cosmos/cosmos-sdk/crypto/keys/multisig"
	"github.com/cosmos/cosmos-sdk/crypto/keys/secp256k1"
	"github.com/cosmos/cosmos-sdk/crypto/keys/secp256r1"
	cryptotypes "github.com/cosmos/cosmos-sdk/crypto/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
	sdkerrors "github.com/cosmos/cosmos-sdk/types/errors"
	"github.com/cosmos/cosmos-sdk/types/tx"
	"github.com/cosmos/cosmos-sdk/types/tx/signing"
	authsigning "github.com/cosmos/cosmos-sdk/x/auth/signing"
	"github.com/cosmos/cosmos-sdk/x/authz"
	bank "github.com/cosmos/cosmos-sdk/x/bank/types"
	govv1 "github.com/cosmos/cosmos-sdk/x/gov/types/v1"

	clienttypes "github.com/cosmos/ibc-go/v10/modules/core/02-client/types"

	feemarket "github.com/skip-mev/feemarket/x/feemarket/types"

	gaia "github.com/cosmos/gaia/v29/app"
)

const (
	direct    = signing.SignMode_SIGN_MODE_DIRECT
	aminoJSON = signing.SignMode_SIGN_MODE_LEGACY_AMINO_JSON
	directAux = signing.SignMode_SIGN_MODE_DIRECT_AUX
	textual   = signing.SignMode_SIGN_MODE_TEXTUAL
)

// signer is an account that signs, with one key or with several.
type signer struct {
	key  cryptotypes.PrivKey
	mode signing.SignMode
	// For several keys, of which those in `signs` sign.
	parts     []signer
	signs     []int
	threshold int
	// What it signs, if it is not what the chain has
	sequence, number uint64
	chain            string
	noKey            bool
}

func (s signer) public() cryptotypes.PubKey {
	if s.parts == nil {
		return s.key.PubKey()
	}
	keys := []cryptotypes.PubKey{}
	for _, part := range s.parts {
		keys = append(keys, part.public())
	}
	packed := make([]*codectypes.Any, len(keys))
	for i, key := range keys {
		packed[i], _ = codectypes.NewAnyWithValue(key)
	}
	return &multisig.LegacyAminoPubKey{Threshold: uint32(s.threshold), PubKeys: packed}
}

func (s signer) address() sdk.AccAddress { return sdk.AccAddress(s.public().Address()) }

func (s signer) modes() *tx.ModeInfo {
	if s.parts == nil {
		return &tx.ModeInfo{Sum: &tx.ModeInfo_Single_{Single: &tx.ModeInfo_Single{Mode: s.mode}}}
	}
	multi := &tx.ModeInfo_Multi{Bitarray: cryptotypes.NewCompactBitArray(len(s.parts))}
	for _, i := range s.signs {
		if i < len(s.parts) {
			multi.Bitarray.SetIndex(i, true)
		}
		multi.ModeInfos = append(multi.ModeInfos, s.parts[i%len(s.parts)].modes())
	}
	return &tx.ModeInfo{Sum: &tx.ModeInfo_Multi_{Multi: multi}}
}

// sign returns the signature of what `of` gives for a mode.
func (s signer) sign(t *testing.T, of func(signing.SignMode) []byte) []byte {
	if s.parts == nil {
		signature, err := s.key.Sign(of(s.mode))
		require.NoError(t, err)
		return signature
	}
	all := &cryptotypes.MultiSignature{}
	for _, i := range s.signs {
		all.Signatures = append(all.Signatures, s.parts[i%len(s.parts)].sign(t, of))
	}
	bz, err := all.Marshal()
	require.NoError(t, err)
	return bz
}

// spec is a transaction before it is signed.
type spec struct {
	body    tx.TxBody
	fee     *tx.Fee
	signers []signer
	// Changes to the bytes, before and after they are signed
	bytes  func(*tx.TxRaw)
	signed func(*tx.TxRaw)
}

type signedRecorder struct {
	*Recorder
	// "Tx" for blocks, "Check" or "Recheck" for the mempool, or "Simulate"
	mode string

	alice, bob, carol, dave, edwards, r1 signer
}

func pack(t *testing.T, msgs ...sdk.Msg) []*codectypes.Any {
	out := []*codectypes.Any{}
	for _, msg := range msgs {
		packed, err := codectypes.NewAnyWithValue(msg)
		require.NoError(t, err)
		out = append(out, packed)
	}
	return out
}

func (r signedRecorder) encode(s spec) []byte {
	auth := &tx.AuthInfo{Fee: s.fee}
	for _, signer := range s.signers {
		info := &tx.SignerInfo{ModeInfo: signer.modes(), Sequence: signer.sequence}
		if account := r.app.AccountKeeper.GetAccount(r.ctx, signer.address()); account != nil {
			info.Sequence += account.GetSequence()
		}
		if !signer.noKey {
			info.PublicKey = pack2(r.t, signer.public())
		}
		auth.SignerInfos = append(auth.SignerInfos, info)
	}
	raw := &tx.TxRaw{}
	var err error
	raw.BodyBytes, err = s.body.Marshal()
	require.NoError(r.t, err)
	raw.AuthInfoBytes, err = auth.Marshal()
	require.NoError(r.t, err)
	if s.bytes != nil {
		s.bytes(raw)
	}
	unsigned, err := raw.Marshal()
	require.NoError(r.t, err)
	decoded, decodeErr := r.app.GetTxConfig().TxDecoder()(unsigned)
	for i, signer := range s.signers {
		number := signer.number
		if account := r.app.AccountKeeper.GetAccount(r.ctx, signer.address()); account != nil {
			number += account.GetAccountNumber()
		}
		key := pack2(r.t, signer.public())
		data := txsigning.SignerData{Address: signer.address().String(), ChainID: "gaia-app" + signer.chain, AccountNumber: number, Sequence: auth.SignerInfos[i].Sequence, PubKey: &anypb.Any{TypeUrl: key.TypeUrl, Value: key.Value}}
		raw.Signatures = append(raw.Signatures, signer.sign(r.t, func(mode signing.SignMode) (bz []byte) {
			defer func() {
				if recover() != nil {
					bz = []byte("cannot be read")
				}
			}()
			if decodeErr != nil {
				return []byte("cannot be read")
			}
			bz, err := authsigning.GetSignBytesAdapter(r.ctx, r.app.GetTxConfig().SignModeHandler(), mode, authsigning.SignerData{Address: data.Address, ChainID: data.ChainID, AccountNumber: data.AccountNumber, Sequence: data.Sequence, PubKey: signer.public()}, decoded)
			if err != nil {
				return []byte("cannot be signed")
			}
			return bz
		}))
	}
	if s.signed != nil {
		s.signed(raw)
	}
	bz, err := raw.Marshal()
	require.NoError(r.t, err)
	return bz
}

func pack2(t *testing.T, key cryptotypes.PubKey) *codectypes.Any {
	packed, err := codectypes.NewAnyWithValue(key)
	require.NoError(t, err)
	return packed
}

func set(ctx sdk.Context, app *gaia.GaiaApp, all []KV) {
	for _, kv := range all {
		store := ctx.KVStore(app.GetKey(kv.Store))
		if kv.Value == nil {
			store.Delete(kv.Key)
		} else {
			store.Set(kv.Key, kv.Value)
		}
	}
}

// deliver runs a transaction as FinalizeBlock or CheckTx does. The state stays
// unless it is reset.
func (r signedRecorder) deliver(name string, bz []byte, change func(sdk.Context)) {
	previous := r.dump(r.ctx)
	if change != nil {
		change(r.ctx)
	}
	before := r.dump(r.ctx)
	block := r.state()
	if r.mode == "Tx" {
		// Every transaction is the first of its block.
		block.BlockGasMeter().RefundGas(block.BlockGasMeter().GasConsumed(), "")
	}
	original := r.dump(block)
	set(block, r.app, kvs(original, before))
	c := Case{Name: name, Type: r.mode, Value: bz, Events: [][]any{}, Before: kvs(previous, before)}
	switch r.mode {
	case "Tx":
		r.finalize(&c)
	case "Simulate":
		info, result, err := r.app.Simulate(bz)
		c.add(info, result, err)
	default:
		r.check(&c)
	}
	after := r.dump(block)
	c.Changes = kvs(before, after)
	// What r.ctx has not changed is read from there.
	set(block, r.app, kvs(after, original))
	set(r.ctx, r.app, c.Changes)
	r.cases = append(r.cases, c)
}

// state is what the next transaction runs on.
func (r signedRecorder) state() sdk.Context {
	if r.mode == "Tx" {
		return r.app.GetContextForFinalizeBlock(nil)
	}
	return r.app.GetContextForCheckTx(nil)
}

func (c *Case) addEvents(all []abci.Event) {
	for _, e := range all {
		attributes := [][]string{}
		for _, a := range e.Attributes {
			attributes = append(attributes, []string{a.Key, a.Value})
		}
		c.Events = append(c.Events, []any{e.Type, attributes})
	}
}

func (r signedRecorder) check(c *Case) {
	kind := abci.CheckTxType_New
	if r.mode == "Recheck" {
		kind = abci.CheckTxType_Recheck
	}
	res, err := r.app.CheckTx(&abci.RequestCheckTx{Tx: c.Value, Type: kind})
	require.NoError(r.t, err)
	c.Gas, c.Wanted, c.Data = uint64(res.GasUsed), uint64(res.GasWanted), res.Data
	if res.Code != 0 {
		text, _, _ := strings.Cut(strings.ReplaceAll(res.Log, "\u00a0", " "), "\nstack:")
		c.Error = []any{res.Codespace, res.Code, text}
	}
	// Go has them after some errors as well.
	c.addEvents(res.Events)
}

func (r signedRecorder) finalize(c *Case) {
	bz := c.Value
	var info sdk.GasInfo
	var result *sdk.Result
	_, err := r.app.GetTxConfig().TxDecoder()(bz)
	if err != nil {
		err = sdkerrors.ErrTxDecode
	} else {
		info, result, err = r.app.SimTxFinalizeBlock(func(sdk.Tx) ([]byte, error) { return bz, nil }, nil)
	}
	c.add(info, result, err)
}

func (c *Case) add(info sdk.GasInfo, result *sdk.Result, err error) {
	c.Gas, c.Wanted = info.GasUsed, info.GasWanted
	if err != nil {
		space, code, _ := errorsmod.ABCIInfo(err, true)
		// protobuf-go has either kind of space here, depending on the build.
		text := strings.ReplaceAll(err.Error(), "\u00a0", " ")
		if code == 111222 {
			text, _, _ = strings.Cut(text, "\nstack:")
		}
		c.Error = []any{space, code, text}
	} else {
		c.Data = result.Data
		c.addEvents(result.Events)
	}
}

func newSignedRecorder(t *testing.T, mode string) signedRecorder {
	all := recorded
	recorded = append(slices.Clone(recorded), "consensus", "wasm")
	t.Cleanup(func() { recorded = all })
	app, _ := setup(t)
	baseapp.SetChainID("gaia-app")(app.BaseApp)
	_, err := app.Commit()
	require.NoError(t, err)
	_, err = app.FinalizeBlock(&abci.RequestFinalizeBlock{Height: app.LastBlockHeight() + 1, Time: time.Unix(now, 0).UTC(), NextValidatorsHash: slices.Repeat([]byte{7}, 32), ProposerAddress: slices.Repeat([]byte{9}, 20)})
	require.NoError(t, err)
	if mode != "Tx" {
		// The mempool has the state after a block, with that block's header.
		_, err = app.Commit()
		require.NoError(t, err)
	}
	r := signedRecorder{Recorder: &Recorder{t: t, app: app}, mode: mode}
	block := r.state()
	market, err := app.FeeMarketKeeper.GetParams(block)
	require.NoError(t, err)
	market.Enabled, market.FeeDenom, market.DistributeFees = true, "stake", true
	market.MinBaseGasPrice = math.LegacyNewDecWithPrec(5, 3)
	market.MaxBlockUtilization = 100000000
	require.NoError(t, app.FeeMarketKeeper.SetParams(block, market))
	state, err := app.FeeMarketKeeper.GetState(block)
	require.NoError(t, err)
	state.BaseGasPrice = market.MinBaseGasPrice
	require.NoError(t, app.FeeMarketKeeper.SetState(block, state))
	start := app.NewUncachedContext(false, cmtproto.Header{Height: block.BlockHeight(), Time: block.BlockTime(), ChainID: "gaia-app"})
	start = start.WithHeaderInfo(header.Info{Height: block.BlockHeight(), Time: block.BlockTime(), ChainID: "gaia-app"}).WithMultiStore(block.MultiStore().CacheMultiStore())
	r.alice, r.bob, r.carol, r.dave = keyOf("alice"), keyOf("bob"), keyOf("carol"), keyOf("dave")
	r.edwards = signer{key: ed25519.GenPrivKeyFromSecret([]byte("edwards")), mode: direct}
	nist, err := secp256r1.GenPrivKey()
	require.NoError(t, err)
	r.r1 = signer{key: nist, mode: direct}
	for _, who := range []signer{r.alice, r.bob, r.carol, r.edwards, r.r1} {
		r.fund(who.address(), "10000000other,10000000stake")(start)
	}
	r.Recorder = newRecorder(t, app, start)
	return r
}

func keyOf(name string) signer {
	return signer{key: secp256k1.GenPrivKeyFromSecret([]byte(name)), mode: direct}
}

func coinsOf(t *testing.T, text string) sdk.Coins {
	out := sdk.Coins{}
	for _, part := range strings.Split(text, ",") {
		if text == "" {
			break
		}
		n := strings.IndexFunc(part, func(r rune) bool { return r >= 'a' })
		amount, ok := math.NewIntFromString(part[:n])
		require.True(t, ok)
		out = append(out, sdk.Coin{Denom: part[n:], Amount: amount})
	}
	return out
}

func (r signedRecorder) fund(who sdk.AccAddress, amount string) func(sdk.Context) {
	return func(ctx sdk.Context) {
		coins := coinsOf(r.t, amount)
		require.NoError(r.t, r.app.BankKeeper.MintCoins(ctx, "mint", coins))
		require.NoError(r.t, r.app.BankKeeper.SendCoinsFromModuleToAccount(ctx, "mint", who, coins))
	}
}

// once runs a transaction after a change, on its own.
func (r signedRecorder) once(name string, s spec, change func(sdk.Context)) {
	if change != nil {
		change(r.ctx)
	}
	bz := r.encode(s)
	// The change belongs to the case.
	r.ctx, _ = r.start.CacheContext()
	r.deliver(name, bz, change)
	r.reset()
}

func TestSigned(t *testing.T) {
	r := newSignedRecorder(t, "Tx")
	r.signed(300)
	r.save()
}

// signed runs all kinds of transactions, with this many settings of the fee
// market.
func (r signedRecorder) signed(markets int) {
	t, app := r.t, r.app
	alice, bob, carol, dave, edwards, r1 := r.alice, r.bob, r.carol, r.dave, r.edwards, r.r1
	key, fund, run := keyOf, r.fund, r.once
	in := func(s signer, mode signing.SignMode) signer {
		s.mode = mode
		return s
	}
	group := func(threshold int, signs []int, parts ...signer) signer {
		return signer{parts: parts, signs: signs, threshold: threshold}
	}
	coins := func(text string) sdk.Coins { return coinsOf(t, text) }
	send := func(from signer, amount string) sdk.Msg {
		return &bank.MsgSend{FromAddress: from.address().String(), ToAddress: dave.address().String(), Amount: coins(amount)}
	}
	normal := func(signers ...signer) spec {
		s := spec{fee: &tx.Fee{Amount: coins("5000stake"), GasLimit: 300000}, signers: signers}
		for _, signer := range signers {
			s.body.Messages = append(s.body.Messages, pack(t, send(signer, "5stake"))...)
		}
		return s
	}
	modes := []signing.SignMode{direct, aminoJSON, directAux, textual}
	describe := func(display string, exponent uint32) func(sdk.Context) {
		return func(ctx sdk.Context) {
			app.BankKeeper.SetDenomMetaData(ctx, bank.Metadata{Base: "stake", Display: display, DenomUnits: []*bank.DenomUnit{{Denom: "stake"}, {Denom: display, Exponent: exponent}}})
		}
	}

	// Several in a row, without a reset
	for i, mode := range []signing.SignMode{direct, aminoJSON, direct} {
		r.deliver(fmt.Sprint("in a row: ", i), r.encode(normal(in(alice, mode))), nil)
	}
	// The same once more
	again := r.encode(normal(alice))
	r.deliver("once", again, nil)
	r.deliver("twice", again, nil)
	r.reset()

	at := func(seconds, nanos int64) *time.Time {
		out := time.Unix(seconds, nanos).UTC()
		return &out
	}
	long := func(n int) string { return strings.Repeat("a", n) }
	grant := func(allowance feegrant.FeeAllowanceI) func(sdk.Context) {
		return func(ctx sdk.Context) {
			require.NoError(t, app.FeeGrantKeeper.GrantAllowance(ctx, bob.address(), alice.address(), allowance))
		}
	}
	field := func(number protowire.Number, value string) []byte {
		return protowire.AppendString(protowire.AppendTag(nil, number, protowire.BytesType), value)
	}
	extension := pack(t, send(alice, "1stake"))[0]
	extension.TypeUrl = "/cosmos.tx.v1beta1.TxBody"
	changes := []struct {
		name   string
		change func(*spec)
		state  func(sdk.Context)
	}{
		{"nothing", func(*spec) {}, nil},
		{"a memo", func(s *spec) { s.body.Memo = "a \"é\" <&>\n\u2028" }, nil},
		{"the longest memo", func(s *spec) { s.body.Memo = long(256) }, nil},
		{"a longer memo", func(s *spec) { s.body.Memo = long(257) }, nil},
		{"height before", func(s *spec) { s.body.TimeoutHeight = 1 }, nil},
		{"height now", func(s *spec) { s.body.TimeoutHeight = 2 }, nil},
		{"height after", func(s *spec) { s.body.TimeoutHeight = 1 << 63 }, nil},
		{"time before", func(s *spec) { s.body.TimeoutTimestamp = at(now-1, 999999999) }, nil},
		{"time now", func(s *spec) { s.body.TimeoutTimestamp = at(now, 0) }, nil},
		{"time after", func(s *spec) { s.body.TimeoutTimestamp = at(now, 1) }, nil},
		{"time later", func(s *spec) { s.body.TimeoutTimestamp = at(now+12345678, 120000000) }, nil},
		{"last time", func(s *spec) { s.body.TimeoutTimestamp = at(253402300799, 999999999) }, nil},
		{"time 1970", func(s *spec) { s.body.TimeoutTimestamp = at(0, 0) }, nil},
		{"time 1970 later", func(s *spec) { s.body.TimeoutTimestamp = at(0, 5) }, nil},
		{"time 1969", func(s *spec) { s.body.TimeoutTimestamp = at(-1, 5) }, nil},
		{"no time", func(s *spec) { s.body.TimeoutTimestamp = &time.Time{} }, nil},
		{"two times", func(s *spec) {
			s.bytes = func(raw *tx.TxRaw) {
				raw.BodyBytes = append(raw.BodyBytes, 0x2a, 6, 8, 0xff, 0xff, 0xff, 0xff, 7, 0x2a, 8, 8, 0x80, 0xe2, 0xcf, 0xaa, 6, 0x10, 1)
			}
		}, nil},
		{"times that merge", func(s *spec) {
			s.bytes = func(raw *tx.TxRaw) {
				raw.BodyBytes = append(raw.BodyBytes, 0x2a, 2, 0x10, 5, 0x2a, 6, 8, 0xff, 0xff, 0xff, 0xff, 7)
			}
		}, nil},
		{"unordered", func(s *spec) { s.body.Unordered = true }, nil},
		{"unordered with a time", func(s *spec) { s.body.Unordered, s.body.TimeoutTimestamp = true, at(now+5, 0) }, nil},
		{"no fee", func(s *spec) { s.fee.Amount = nil }, nil},
		{"no fee at all", func(s *spec) { s.fee = nil }, nil},
		{"fee of zero", func(s *spec) { s.fee.Amount = coins("0stake") }, nil},
		{"low fee", func(s *spec) { s.fee.Amount = coins("1499stake") }, nil},
		{"exact fee", func(s *spec) { s.fee.Amount = coins("1500stake") }, nil},
		{"negative fee", func(s *spec) { s.fee.Amount = coins("-1stake") }, nil},
		{"other fee", func(s *spec) { s.fee.Amount = coins("5000other") }, nil},
		{"unknown fee", func(s *spec) { s.fee.Amount = coins("5000unknown") }, nil},
		{"described fee", func(*spec) {}, describe("STAKE", 6)},
		{"fee described with a comma", func(*spec) {}, describe("S,T", 6)},
		{"fee described with a large unit", func(*spec) {}, describe("STAKE", 80)},
		{"two fees", func(s *spec) { s.fee.Amount = coins("5000other,5000stake") }, nil},
		{"unsorted fees", func(s *spec) { s.fee.Amount = coins("5000stake,5000other") }, nil},
		{"same fees", func(s *spec) { s.fee.Amount = coins("5stake,5stake") }, nil},
		{"fee without a valid denom", func(s *spec) { s.fee.Amount = coins("5a") }, nil},
		{"too large fee", func(s *spec) { s.fee.Amount = coins("10000001stake") }, nil},
		{"whole balance as fee", func(s *spec) { s.fee.Amount = coins("10000000stake") }, nil},
		{"no gas", func(s *spec) { s.fee.GasLimit = 0 }, nil},
		{"much gas", func(s *spec) { s.fee.GasLimit = 1<<63 - 1 }, nil},
		{"too much gas", func(s *spec) { s.fee.GasLimit = 1 << 63 }, nil},
		{"payer", func(s *spec) { s.fee.Payer = alice.address().String() }, nil},
		{"payer that does not sign", func(s *spec) { s.fee.Payer = bob.address().String() }, nil},
		{"payer that is no address", func(s *spec) { s.fee.Payer = "a" }, nil},
		{"payer that signs", func(s *spec) { s.fee.Payer = bob.address().String(); s.signers = append(s.signers, bob) }, nil},
		{"payer that signs too, in other modes", func(s *spec) {
			s.fee.Payer = bob.address().String()
			s.signers = append(s.signers, in(bob, aminoJSON))
		}, nil},
		{"granter without a grant", func(s *spec) { s.fee.Granter = bob.address().String() }, nil},
		{"granter that is no address", func(s *spec) { s.fee.Granter = "a" }, nil},
		{"granter that does not exist", func(s *spec) { s.fee.Granter = dave.address().String() }, nil},
		{"granter that signs", func(s *spec) { s.fee.Granter = alice.address().String() }, nil},
		{"granter", func(s *spec) { s.fee.Granter = bob.address().String() }, grant(&feegrant.BasicAllowance{})},
		{"granter with a limit", func(s *spec) { s.fee.Granter = bob.address().String() }, grant(&feegrant.BasicAllowance{SpendLimit: coins("6000stake")})},
		{"granter with a low limit", func(s *spec) { s.fee.Granter = bob.address().String() }, grant(&feegrant.BasicAllowance{SpendLimit: coins("4999stake")})},
		{"granter with the exact limit", func(s *spec) { s.fee.Granter = bob.address().String() }, grant(&feegrant.BasicAllowance{SpendLimit: coins("5000stake")})},
		{"no messages", func(s *spec) { s.body.Messages = nil }, nil},
		{"message that fails", func(s *spec) { s.body.Messages = pack(t, send(alice, "10000000stake")) }, nil},
		{"second message fails", func(s *spec) {
			s.body.Messages = pack(t, send(alice, "10stake"), send(alice, "100000000stake"), send(alice, "10stake"))
		}, nil},
		{"invalid message", func(s *spec) { s.body.Messages = pack(t, send(alice, "0stake")) }, nil},
		{"message of another", func(s *spec) { s.body.Messages = pack(t, send(bob, "5stake")) }, nil},
		{"message with another", func(s *spec) { s.body.Messages = pack(t, send(alice, "5stake"), send(bob, "5stake")) }, nil},
		{"exec", func(s *spec) {
			s.body.Messages = pack(t, &authz.MsgExec{Grantee: alice.address().String(), Msgs: pack(t, send(alice, "5stake"), send(bob, "5stake"))})
		}, nil},
		{"vote", func(s *spec) {
			s.body.Messages = pack(t, &govv1.MsgVote{ProposalId: 1, Voter: alice.address().String(), Option: govv1.OptionYes})
		}, nil},
		{"not critical extension", func(s *spec) { s.body.NonCriticalExtensionOptions = []*codectypes.Any{extension} }, nil},
		{"extension", func(s *spec) { s.body.ExtensionOptions = []*codectypes.Any{extension} }, nil},
		{"not critical field", func(s *spec) {
			s.bytes = func(raw *tx.TxRaw) { raw.BodyBytes = append(raw.BodyBytes, field(1024, "a")...) }
		}, nil},
		{"critical field", func(s *spec) {
			s.bytes = func(raw *tx.TxRaw) { raw.BodyBytes = append(raw.BodyBytes, field(1023, "a")...) }
		}, nil},
		{"tip", func(s *spec) {
			s.bytes = func(raw *tx.TxRaw) { raw.AuthInfoBytes = append(raw.AuthInfoBytes, field(3, "\x12\x01a")...) }
		}, nil},
		{"no signature", func(s *spec) { s.signed = func(raw *tx.TxRaw) { raw.Signatures = nil } }, nil},
		{"empty signature", func(s *spec) { s.signed = func(raw *tx.TxRaw) { raw.Signatures[0] = nil } }, nil},
		{"wrong signature", func(s *spec) { s.signed = func(raw *tx.TxRaw) { raw.Signatures[0][5]++ } }, nil},
		{"long signature", func(s *spec) {
			s.signed = func(raw *tx.TxRaw) { raw.Signatures[0] = append(raw.Signatures[0], 0) }
		}, nil},
		{"one more signature", func(s *spec) {
			s.signed = func(raw *tx.TxRaw) { raw.Signatures = append(raw.Signatures, raw.Signatures[0]) }
		}, nil},
		{"one more signer", func(s *spec) { s.signers = append(s.signers, bob) }, nil},
		{"no signer", func(s *spec) { s.signers = nil }, nil},
		{"one more signer info", func(s *spec) {
			s.signed = func(raw *tx.TxRaw) { raw.AuthInfoBytes = append(raw.AuthInfoBytes, 0x0a, 0) }
		}, nil},
		{"no signer info", func(s *spec) {
			s.signed = func(raw *tx.TxRaw) {
				info := &tx.AuthInfo{}
				require.NoError(t, info.Unmarshal(raw.AuthInfoBytes))
				info.SignerInfos = nil
				bz, err := info.Marshal()
				require.NoError(t, err)
				raw.AuthInfoBytes = bz
			}
		}, nil},
		{"another signer", func(s *spec) { s.signers = []signer{bob} }, nil},
		{"wrong sequence", func(s *spec) { s.signers[0].sequence = 1 }, nil},
		{"wrong number", func(s *spec) { s.signers[0].number = 1 }, nil},
		{"wrong chain", func(s *spec) { s.signers[0].chain = "-1" }, nil},
		{"no key", func(s *spec) { s.signers[0].noKey = true }, nil},
		{"known key", func(s *spec) { s.signers[0].noKey = true }, func(ctx sdk.Context) {
			account := app.AccountKeeper.GetAccount(ctx, alice.address())
			require.NoError(t, account.SetPubKey(alice.public()))
			require.NoError(t, account.SetSequence(7))
			app.AccountKeeper.SetAccount(ctx, account)
		}},
		{"account that does not exist", func(s *spec) {
			s.signers[0].key = dave.key
			s.body.Messages = pack(t, &bank.MsgSend{FromAddress: dave.address().String(), ToAddress: alice.address().String(), Amount: coins("5stake")})
		}, nil},
	}
	for _, mode := range modes {
		for _, c := range changes {
			s := normal(in(alice, mode))
			c.change(&s)
			run(fmt.Sprintf("%s: %s", mode, c.name), s, c.state)
		}
	}
	// Other settings of the fee market, which nothing checks
	seed := int64(1)
	if n, err := strconv.ParseInt(os.Getenv("SEED"), 10, 64); err == nil {
		seed = n
	}
	rng := rand.New(rand.NewSource(seed))
	if n, err := strconv.Atoi(os.Getenv("MARKETS")); err == nil {
		markets = n
	}
	pick := func(usual string, others ...string) string {
		if rng.Intn(3) > 0 {
			return usual
		}
		return others[rng.Intn(len(others))]
	}
	for i := range markets {
		// More than the balances above, for calculations that are too large
		rich := rng.Intn(8) == 0
		huge := "1" + strings.Repeat("0", 60)
		denom := pick("stake", "other", "stake", "unknown", "", "a", "x/y")
		enabled := rng.Intn(2) == 0
		price := pick("0.005", "0", "0", "0", "0.000000000000000001", "0.01", "1", "-0.005", "100000000000000000000000000000000000000")
		least := pick("0.005", "0", "0.000000000000000001", "0.01", "-0.005", "100000000000000000000000000000000000000")
		window := []uint64{0, 1, 5}[rng.Intn(3)]
		index := uint64(rng.Intn(3)) * uint64(rng.Intn(2))
		if rng.Intn(4) > 0 {
			window, index = 5, 1
		}
		most := pick("100000000", "0", "80000", "90000")
		distribute, height := rng.Intn(2) == 0, int64(rng.Intn(4))
		state := func(ctx sdk.Context) {
			params, err := app.FeeMarketKeeper.GetParams(ctx)
			require.NoError(t, err)
			params.Enabled, params.FeeDenom, params.DistributeFees = enabled, denom, distribute
			params.MinBaseGasPrice = math.LegacyMustNewDecFromStr(least)
			params.MaxBlockUtilization, err = strconv.ParseUint(most, 10, 64)
			require.NoError(t, err)
			require.NoError(t, app.FeeMarketKeeper.SetParams(ctx, params))
			market := feemarket.NewState(window, math.LegacyMustNewDecFromStr(price), params.MinLearningRate)
			market.Index = index
			require.NoError(t, app.FeeMarketKeeper.SetState(ctx, market))
			if height > 0 {
				app.FeeMarketKeeper.SetEnabledHeight(ctx, height)
			}
			if rich {
				fund(alice.address(), huge+"stake")(ctx)
				fund(bob.address(), huge+"stake")(ctx)
			}
			if i%3 == 0 {
				grant(&feegrant.BasicAllowance{})(ctx)
			}
		}
		s := normal(alice)
		amount := pick("5000", "0", "1500", "1499", "3000", "10000001", "9223372036854775807", "9223372036854775808", huge)
		if rich && rng.Intn(2) == 0 {
			amount = huge
		}
		s.fee.Amount = coins(amount + pick("stake", "other", "a", "unknown"))
		switch rng.Intn(12) {
		case 0:
			s.fee.Amount = nil
		case 1:
			s.fee.Amount = coins("5000other,5000stake")
		case 2:
			s.fee.GasLimit = uint64(50000 + rng.Intn(60000))
		case 3:
			s.fee.GasLimit = 1<<63 - 1
		case 4:
			s.body.Messages = pack(t, send(alice, "1stake"), send(alice, "10000000000other"))
		}
		if rng.Intn(4) == 0 || i%3 == 0 {
			s.fee.Granter = pick(bob.address().String(), dave.address().String(), alice.address().String())
		}
		run(fmt.Sprint("fee market ", i), s, state)
	}
	for _, mode := range []int32{0, 4, 100, 127, 191, -1} {
		run(fmt.Sprint("mode ", mode), normal(in(alice, signing.SignMode(mode))), nil)
	}
	// With less gas
	for gas := uint64(0); gas < 110000; gas += 1500 {
		s := normal(alice)
		s.fee.GasLimit = gas
		run(fmt.Sprint("gas ", gas), s, nil)
	}
	for gas := uint64(60000); gas < 72000; gas += 250 {
		s := normal(in(alice, textual))
		s.fee.GasLimit = gas
		run(fmt.Sprint("textual, gas ", gas), s, describe("STAKE", 6))
	}
	// Several signers
	run("two signers", normal(alice, bob), nil)
	run("two signers in other modes", normal(alice, in(bob, aminoJSON)), nil)
	run("the second does not see the fee", normal(alice, in(bob, directAux)), nil)
	run("the first does not see the fee", normal(in(alice, directAux), bob), nil)
	run("one signer of two messages", spec{body: tx.TxBody{Messages: pack(t, send(alice, "1stake"), send(alice, "2stake"))}, fee: normal(alice).fee, signers: []signer{alice}}, nil)
	swapped := normal(alice, bob)
	slices.Reverse(swapped.signers)
	run("signers in another order", swapped, nil)
	many := []signer{}
	for i := range 8 {
		many = append(many, key(fmt.Sprint("many ", i)))
	}
	fundAll := func(all []signer) func(sdk.Context) {
		return func(ctx sdk.Context) {
			for _, who := range all {
				fund(who.address(), "100000stake")(ctx)
			}
		}
	}
	for n := 6; n <= 8; n++ {
		s := normal(many[:n]...)
		s.fee.GasLimit = 900000
		run(fmt.Sprint(n, " signers"), s, fundAll(many))
	}

	// Other keys
	for _, mode := range modes {
		run(fmt.Sprint("ed25519 ", mode), normal(in(edwards, mode)), nil)
		run(fmt.Sprint("secp256r1 ", mode), normal(in(r1, mode)), nil)
	}
	wrong := normal(edwards)
	wrong.signed = func(raw *tx.TxRaw) { raw.Signatures[0][5]++ }
	run("wrong ed25519", wrong, nil)
	wrong = normal(r1)
	wrong.signed = func(raw *tx.TxRaw) { raw.Signatures[0][5]++ }
	run("wrong secp256r1", wrong, nil)

	// Several keys
	three := func(mode signing.SignMode) []signer {
		return []signer{in(alice, mode), in(bob, mode), in(carol, mode)}
	}
	groups := map[string]signer{}
	for _, mode := range modes {
		for threshold := range 5 {
			for _, signs := range [][]int{{}, {0}, {0, 2}, {1, 2}, {0, 1, 2}, {0, 1, 3}, {2, 0}} {
				groups[fmt.Sprintf("%s: %d of 3, %v", mode, threshold, signs)] = group(threshold, signs, three(mode)...)
			}
		}
	}
	groups["mixed modes with a text"] = group(2, []int{0, 1}, in(alice, textual), in(bob, aminoJSON))
	groups["mixed modes"] = group(2, []int{0, 1}, alice, in(bob, aminoJSON))
	groups["mixed keys"] = group(2, []int{0, 1}, in(alice, aminoJSON), in(edwards, aminoJSON))
	groups["with secp256r1"] = group(1, []int{0}, in(alice, aminoJSON), in(r1, aminoJSON))
	groups["same keys"] = group(2, []int{0, 1}, in(alice, aminoJSON), in(alice, aminoJSON))
	groups["no keys"] = group(0, []int{}, []signer{}...)
	groups["one key"] = group(1, []int{0}, in(alice, aminoJSON))
	groups["seven keys"] = group(7, []int{0, 1, 2, 3, 4, 5, 6}, many[:7]...)
	groups["eight keys"] = group(1, []int{0}, many[:8]...)
	nested := in(alice, aminoJSON)
	for depth := 1; depth <= 7; depth++ {
		nested = group(1, []int{0}, nested, in(bob, aminoJSON))
		groups[fmt.Sprint("nested ", depth)] = nested
	}
	names := []string{}
	for name := range groups {
		names = append(names, name)
	}
	slices.Sort(names)
	for _, name := range names {
		who := groups[name]
		if name == "with secp256r1" {
			// Its address cannot be computed.
			require.Panics(t, func() { who.address() })
			continue
		}
		run("several keys: "+name, normal(who), fundAll([]signer{who}))
	}
	single := normal(group(2, []int{0, 1}, three(aminoJSON)...))
	single.bytes = func(raw *tx.TxRaw) {
		info := &tx.AuthInfo{}
		require.NoError(t, info.Unmarshal(raw.AuthInfoBytes))
		info.SignerInfos[0].ModeInfo = alice.modes()
		bz, err := info.Marshal()
		require.NoError(t, err)
		raw.AuthInfoBytes = bz
	}
	run("several keys, but the mode of one", single, fundAll(single.signers))
	malformed := map[string]func(*tx.ModeInfo_Multi, *tx.TxRaw){
		"no bits":           func(m *tx.ModeInfo_Multi, _ *tx.TxRaw) { m.Bitarray = nil },
		"fewer bits":        func(m *tx.ModeInfo_Multi, _ *tx.TxRaw) { m.Bitarray = cryptotypes.NewCompactBitArray(2) },
		"more bits":         func(m *tx.ModeInfo_Multi, _ *tx.TxRaw) { m.Bitarray = cryptotypes.NewCompactBitArray(4) },
		"no bytes for bits": func(m *tx.ModeInfo_Multi, _ *tx.TxRaw) { m.Bitarray.Elems = nil },
		"all bits":          func(m *tx.ModeInfo_Multi, _ *tx.TxRaw) { m.Bitarray.Elems = []byte{0xff} },
		"other bits":        func(m *tx.ModeInfo_Multi, _ *tx.TxRaw) { m.Bitarray.Elems = []byte{0x60} },
		"fewer modes":       func(m *tx.ModeInfo_Multi, _ *tx.TxRaw) { m.ModeInfos = m.ModeInfos[1:] },
		"more modes":        func(m *tx.ModeInfo_Multi, _ *tx.TxRaw) { m.ModeInfos = append(m.ModeInfos, m.ModeInfos...) },
		"a mode of several": func(m *tx.ModeInfo_Multi, _ *tx.TxRaw) {
			m.ModeInfos[0] = &tx.ModeInfo{Sum: &tx.ModeInfo_Multi_{Multi: &tx.ModeInfo_Multi{Bitarray: cryptotypes.NewCompactBitArray(1)}}}
		},
		"no mode": func(m *tx.ModeInfo_Multi, _ *tx.TxRaw) { m.ModeInfos[0] = &tx.ModeInfo{} },
		"more signatures": func(m *tx.ModeInfo_Multi, raw *tx.TxRaw) {
			m.ModeInfos = append(m.ModeInfos, m.ModeInfos...)
			raw.Signatures[0] = append(raw.Signatures[0], raw.Signatures[0]...)
		},
		"32 signatures": func(m *tx.ModeInfo_Multi, raw *tx.TxRaw) {
			m.ModeInfos = slices.Repeat(m.ModeInfos[:1], 32)
			raw.Signatures[0] = slices.Repeat([]byte{10, 1, 5}, 32)
		},
		"33 signatures": func(m *tx.ModeInfo_Multi, raw *tx.TxRaw) {
			m.ModeInfos = slices.Repeat(m.ModeInfos[:1], 33)
			raw.Signatures[0] = slices.Repeat([]byte{10, 1, 5}, 33)
		},
		"unknown bytes": func(_ *tx.ModeInfo_Multi, raw *tx.TxRaw) { raw.Signatures[0] = append(raw.Signatures[0], 0x18, 1) },
		"wrong bytes":   func(_ *tx.ModeInfo_Multi, raw *tx.TxRaw) { raw.Signatures[0] = append(raw.Signatures[0], 10, 9) },
		"one signature": func(_ *tx.ModeInfo_Multi, raw *tx.TxRaw) { raw.Signatures[0] = raw.Signatures[0][:66] },
	}
	names = names[:0]
	for name := range malformed {
		names = append(names, name)
	}
	slices.Sort(names)
	for _, name := range names {
		s := normal(group(2, []int{0, 1}, three(aminoJSON)...))
		s.signed = func(raw *tx.TxRaw) {
			info := &tx.AuthInfo{}
			require.NoError(t, info.Unmarshal(raw.AuthInfoBytes))
			malformed[name](info.SignerInfos[0].ModeInfo.GetMulti(), raw)
			bz, err := info.Marshal()
			require.NoError(t, err)
			raw.AuthInfoBytes = bz
		}
		run("several keys with "+name, s, fundAll(s.signers))
	}

	// What cannot be decoded
	r.deliver("nothing", []byte{}, nil)
	r.deliver("other bytes", []byte("abc"), nil)
	r.deliver("a longer transaction", append(slices.Clone(again), 0), nil)
	r.deliver("signatures first", append([]byte{0x1a, 0}, again...), nil)
	client := &clienttypes.MsgCreateClient{
		ClientState: &codectypes.Any{TypeUrl: "/ibc.lightclients.solomachine.v3.ClientState"},
		Signer:      alice.address().String(),
	}
	unknown := normal(alice)
	unknown.body.Messages = pack(t, client)
	r.deliver("client of a type that is not there", r.encode(unknown), nil)
	unknown.body.Messages[0].TypeUrl = "/a.B"
	r.deliver("message of a type that is not there", r.encode(unknown), nil)
	r.reset()
}
