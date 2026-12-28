// Writes checks.json, which src/go_cases.rs reads: what Gaia's CheckTx does
// with transactions, the first time and again after a block. In a checkout of
// Gaia v29.2.1, put this file, signed_test.go, limits_test.go, recorder_test.go
// and client_code_test.go into a directory of their own below app/ and run
//
//	OUT=<path of checks.json> go test -run Checks ./app/<directory>/
package clientcode

import (
	"slices"
	"testing"
	"time"

	"github.com/stretchr/testify/require"

	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"
	cmtversion "github.com/cometbft/cometbft/proto/tendermint/version"
	cmttypes "github.com/cometbft/cometbft/types"

	sdk "github.com/cosmos/cosmos-sdk/types"
	"github.com/cosmos/cosmos-sdk/types/tx"
	bank "github.com/cosmos/cosmos-sdk/x/bank/types"
	ibcwasm "github.com/cosmos/ibc-go/modules/light-clients/08-wasm/v10/types"
	transfer "github.com/cosmos/ibc-go/v10/modules/apps/transfer/types"
	client "github.com/cosmos/ibc-go/v10/modules/core/02-client/types"
	clientv2 "github.com/cosmos/ibc-go/v10/modules/core/02-client/v2/types"
	connection "github.com/cosmos/ibc-go/v10/modules/core/03-connection/types"
	channel "github.com/cosmos/ibc-go/v10/modules/core/04-channel/types"
	channelv2 "github.com/cosmos/ibc-go/v10/modules/core/04-channel/v2/types"
	commitment "github.com/cosmos/ibc-go/v10/modules/core/23-commitment/types"
	host "github.com/cosmos/ibc-go/v10/modules/core/24-host"
	tm "github.com/cosmos/ibc-go/v10/modules/light-clients/07-tendermint"
)

func TestChecks(t *testing.T) {
	r := newSignedRecorder(t, "Check")
	for _, r.mode = range []string{"Check", "Recheck"} {
		r.signed(40)
		r.relayed()
	}
	r.save()
}

// relayed runs what relayers send. Only the mempool looks at whether another
// relayer was faster.
func (r signedRecorder) relayed() {
	t, app := r.t, r.app
	clients, channels, second := app.IBCKeeper.ClientKeeper, app.IBCKeeper.ChannelKeeper, app.IBCKeeper.ChannelKeeperV2
	user, relayer := r.bob.address().String(), r.alice.address().String()
	run := func(name string, change func(sdk.Context), msgs ...sdk.Msg) {
		s := spec{fee: &tx.Fee{Amount: coinsOf(t, "50000stake"), GasLimit: 2_000_000}, signers: []signer{r.alice}}
		s.body.Messages = pack(t, msgs...)
		r.once("relayed: "+name, s, change)
	}
	all := func(changes ...func(sdk.Context)) func(sdk.Context) {
		return func(ctx sdk.Context) {
			for _, change := range changes {
				change(ctx)
			}
		}
	}
	send := &bank.MsgSend{FromAddress: relayer, ToAddress: user, Amount: coinsOf(t, "1stake")}

	// Packets of the chain with itself, whose proofs are what it stores
	const link, port, from, to = "connection-localhost", "transfer", "channel-0", "channel-1"
	proof, at := []byte{1}, client.NewHeight(0, 2)
	timeout := uint64(now+100) * 1e9
	data := transfer.NewFungibleTokenPacketData("stake", "5", user, relayer, "").GetBytes()
	packet := func(n, timeout uint64) channel.Packet {
		return channel.NewPacket(data, n, port, from, port, to, client.ZeroHeight(), timeout)
	}
	good := channel.NewResultAcknowledgement([]byte{1}).Acknowledgement()
	late := uint64(now) * 1e9
	for _, order := range []channel.Order{channel.UNORDERED, channel.ORDERED} {
		open := func(state channel.State) func(sdk.Context) {
			return func(ctx sdk.Context) {
				channels.SetChannel(ctx, port, from, channel.NewChannel(channel.OPEN, order, channel.NewCounterparty(port, to), []string{link}, "ics20-1"))
				channels.SetChannel(ctx, port, to, channel.NewChannel(state, order, channel.NewCounterparty(port, from), []string{link}, "ics20-1"))
				for _, id := range []string{from, to} {
					channels.SetNextSequenceSend(ctx, port, id, 4)
					channels.SetNextSequenceRecv(ctx, port, id, 1)
					channels.SetNextSequenceAck(ctx, port, id, 1)
				}
				r.fund(transfer.GetEscrowAddress(port, from), "100stake")(ctx)
				app.TransferKeeper.SetTotalEscrowForDenom(ctx, sdk.NewInt64Coin("stake", 100))
			}
		}
		sent := func(all ...channel.Packet) func(sdk.Context) {
			return func(ctx sdk.Context) {
				for _, p := range all {
					channels.SetPacketCommitment(ctx, port, from, p.Sequence, channel.CommitPacket(p))
				}
			}
		}
		received := func(n uint64) func(sdk.Context) {
			return func(ctx sdk.Context) {
				for i := uint64(1); i <= n; i++ {
					channels.SetPacketReceipt(ctx, port, to, i)
					channels.SetPacketAcknowledgement(ctx, port, to, i, channel.CommitAcknowledgement(good))
				}
				channels.SetNextSequenceRecv(ctx, port, to, n+1)
			}
		}
		recv := func(n uint64) sdk.Msg { return channel.NewMsgRecvPacket(packet(n, timeout), proof, at, relayer) }
		ack := func(n uint64) sdk.Msg {
			return channel.NewMsgAcknowledgement(packet(n, timeout), good, proof, at, relayer)
		}
		start := all(open(channel.OPEN), sent(packet(1, timeout), packet(2, timeout)))
		what := order.String() + ": "
		run(what+"receive", start, recv(1))
		run(what+"receive two", start, recv(1), recv(2))
		run(what+"receive the same twice", start, recv(1), recv(1))
		run(what+"receive the second first", start, recv(2), recv(1))
		run(what+"receive again", all(start, received(1)), recv(1))
		run(what+"receive two again", all(start, received(2)), recv(1), recv(2))
		run(what+"receive an old and a new one", all(start, received(1)), recv(1), recv(2))
		run(what+"receive again and send", all(start, received(1)), recv(1), send)
		run(what+"send and receive again", all(start, received(1)), send, recv(1))
		run(what+"receive what was not sent", start, recv(3))
		run(what+"receive with a wrong proof", start, channel.NewMsgRecvPacket(packet(1, timeout), []byte{2}, at, relayer))
		run(what+"receive too late", all(start, sent(packet(3, late))), channel.NewMsgRecvPacket(packet(3, late), proof, at, relayer))
		run(what+"receive on a closed channel", all(open(channel.CLOSED), sent(packet(1, timeout))), recv(1))
		run(what+"receive on no channel", nil, recv(1))
		run(what+"receive from another channel", start, channel.NewMsgRecvPacket(channel.NewPacket(data, 1, port, "channel-5", port, to, client.ZeroHeight(), timeout), proof, at, relayer))
		run(what+"receive from before an upgrade", all(start, func(ctx sdk.Context) {
			ctx.KVStore(app.GetKey("ibc")).Set(host.RecvStartSequenceKey(port, to), sdk.Uint64ToBigEndian(2))
		}), recv(1))
		run(what+"acknowledge", all(start, received(1)), ack(1))
		run(what+"acknowledge again", all(open(channel.OPEN), received(1)), ack(1))
		run(what+"acknowledge the same twice", all(start, received(1)), ack(1), ack(1))
		run(what+"acknowledge what was not received", start, ack(1))
		run(what+"receive again and acknowledge", all(start, received(1)), recv(1), ack(1))
		expired := all(open(channel.OPEN), sent(packet(1, late)))
		run(what+"time out", expired, channel.NewMsgTimeout(packet(1, late), 1, proof, at, relayer))
		run(what+"time out again", open(channel.OPEN), channel.NewMsgTimeout(packet(1, late), 1, proof, at, relayer))
		run(what+"time out too early", start, channel.NewMsgTimeout(packet(1, timeout), 1, proof, at, relayer))
		closed := all(open(channel.CLOSED), sent(packet(1, timeout)))
		run(what+"time out on close", closed, channel.NewMsgTimeoutOnClose(packet(1, timeout), 1, proof, proof, at, relayer))
		run(what+"time out on close again", open(channel.CLOSED), channel.NewMsgTimeoutOnClose(packet(1, timeout), 1, proof, proof, at, relayer))
		run(what+"time out on close, not closed", start, channel.NewMsgTimeoutOnClose(packet(1, timeout), 1, proof, proof, at, relayer))
		for gas := uint64(60_000); gas < 260_000; gas += 6_000 {
			s := spec{fee: &tx.Fee{Amount: coinsOf(t, "50000stake"), GasLimit: gas}, signers: []signer{r.alice}}
			s.body.Messages = pack(t, recv(1), ack(1))
			r.once("relayed: "+what+"less gas", s, all(start, func(ctx sdk.Context) {
				channels.SetPacketAcknowledgement(ctx, port, to, 1, channel.CommitAcknowledgement(good))
			}))
		}
	}

	// The same with version 2
	const own = "09-localhost"
	payload := channelv2.NewPayload(port, port, "ics20-1", transfer.EncodingJSON, data)
	newer := func(n, timeout uint64) channelv2.Packet {
		return channelv2.NewPacket(n, own, own, timeout, payload)
	}
	connect := func(ctx sdk.Context) {
		app.IBCKeeper.ClientV2Keeper.SetClientCounterparty(ctx, own, clientv2.NewCounterpartyInfo([][]byte{[]byte("ibc"), {}}, own))
		r.fund(transfer.GetEscrowAddress(port, own), "100stake")(ctx)
		app.TransferKeeper.SetTotalEscrowForDenom(ctx, sdk.NewInt64Coin("stake", 100))
		second.SetPacketCommitment(ctx, own, 1, channelv2.CommitPacket(newer(1, now+100)))
		second.SetPacketCommitment(ctx, own, 2, channelv2.CommitPacket(newer(2, now)))
	}
	has := func(ctx sdk.Context) { second.SetPacketReceipt(ctx, own, 1) }
	gone := func(ctx sdk.Context) {
		second.DeletePacketCommitment(ctx, own, 1)
		second.DeletePacketCommitment(ctx, own, 2)
	}
	answer := channelv2.NewAcknowledgement(good)
	acknowledged := func(ctx sdk.Context) {
		second.SetPacketAcknowledgement(ctx, own, 1, channelv2.CommitAcknowledgement(answer))
	}
	recv := channelv2.NewMsgRecvPacket(newer(1, now+100), proof, at, relayer)
	ack := channelv2.NewMsgAcknowledgement(newer(1, now+100), answer, proof, at, relayer)
	expire := channelv2.NewMsgTimeout(newer(2, now), proof, at, relayer)
	run("v2: receive", connect, recv)
	run("v2: receive twice", connect, recv, recv)
	run("v2: receive again", all(connect, has), recv)
	run("v2: receive again and send", all(connect, has), recv, send)
	run("v2: acknowledge", all(connect, acknowledged), ack)
	run("v2: acknowledge again", all(connect, acknowledged, gone), ack)
	run("v2: acknowledge what has no answer", connect, ack)
	run("v2: time out", connect, expire)
	run("v2: time out again", all(connect, gone), expire)
	run("v2: receive again and time out", all(connect, has), recv, expire)
	run("v2: receive and acknowledge again", all(connect, has, gone), recv, ack)
	run("v2: receive without a connection", nil, recv)

	// Updates of a client
	const id = "07-tendermint-0"
	keys := map[string]cmttypes.PrivValidator{}
	validators := []*cmttypes.Validator{}
	for range 3 {
		key := cmttypes.NewMockPV()
		public, err := key.GetPubKey()
		require.NoError(t, err)
		keys[public.Address().String()] = key
		validators = append(validators, cmttypes.NewValidator(public, 10))
	}
	set := cmttypes.NewValidatorSet(validators)
	ago := func(seconds int64) time.Time { return time.Unix(now-seconds, 0).UTC() }
	hash := slices.Repeat([]byte{1}, 32)
	header := func(height, trusted, seconds int64, root []byte) *tm.Header {
		h := cmttypes.Header{
			Version: cmtversion.Consensus{Block: 11}, ChainID: "other-1", Height: height, Time: ago(seconds),
			LastBlockID:    cmttypes.BlockID{Hash: hash, PartSetHeader: cmttypes.PartSetHeader{Total: 1, Hash: hash}},
			LastCommitHash: hash, DataHash: hash, ValidatorsHash: set.Hash(), NextValidatorsHash: set.Hash(),
			ConsensusHash: hash, AppHash: root, LastResultsHash: hash, EvidenceHash: hash, ProposerAddress: set.Proposer.Address,
		}
		block := cmttypes.BlockID{Hash: h.Hash(), PartSetHeader: cmttypes.PartSetHeader{Total: 3, Hash: hash}}
		signers := []cmttypes.PrivValidator{}
		for _, v := range set.Validators {
			signers = append(signers, keys[v.Address.String()])
		}
		commit, err := cmttypes.MakeExtCommit(block, height, 1, cmttypes.NewVoteSet("other-1", height, 1, cmtproto.PrecommitType, set), signers, ago(seconds), false)
		require.NoError(t, err)
		known, err := set.ToProto()
		require.NoError(t, err)
		known.TotalVotingPower = set.TotalVotingPower()
		return &tm.Header{
			SignedHeader: &cmtproto.SignedHeader{Header: h.ToProto(), Commit: commit.ToCommit().ToProto()},
			ValidatorSet: known, TrustedHeight: client.NewHeight(1, uint64(trusted)), TrustedValidators: known,
		}
	}
	update := func(id string, message *tm.Header) sdk.Msg {
		msg, err := client.NewMsgUpdateClient(id, message, relayer)
		require.NoError(t, err)
		return msg
	}
	day := 24 * time.Hour
	create := func(change func(*tm.ClientState)) func(sdk.Context) {
		return func(ctx sdk.Context) {
			state := tm.NewClientState("other-1", tm.DefaultTrustLevel, 14*day, 21*day, time.Minute, client.NewHeight(1, 50), commitment.GetSDKSpecs(), nil)
			change(state)
			clients.SetClientState(ctx, id, state)
			store := clients.ClientStore(ctx, id)
			// The first one has expired, which a block prunes.
			for i, seconds := range []int64{15 * 86400, 3600} {
				height := client.NewHeight(1, uint64(49+i))
				clients.SetClientConsensusState(ctx, id, height, tm.NewConsensusState(ago(seconds), commitment.NewMerkleRoot(hash), set.Hash()))
				tm.SetProcessedTime(store, height, uint64(now-seconds)*1e9)
				tm.SetProcessedHeight(store, height, client.NewHeight(0, 1))
				tm.SetIterationKey(store, height)
			}
		}
	}
	usual := create(func(*tm.ClientState) {})
	next := header(60, 50, 60, hash)
	run("update", usual, update(id, next))
	run("update twice", usual, update(id, next), update(id, next))
	run("two updates", usual, update(id, next), update(id, header(61, 60, 30, hash)))
	run("two updates, the later one first", usual, update(id, header(61, 50, 30, hash)), update(id, next))
	run("update from a height that is not known", usual, update(id, header(61, 60, 30, hash)))
	run("two headers for one height", usual, update(id, next), update(id, header(60, 50, 60, slices.Repeat([]byte{2}, 32))))
	run("header from the future", usual, update(id, header(60, 50, -3600, hash)))
	run("earlier header with a later time", usual, update(id, header(48, 49, 10, hash)))
	broken := header(60, 50, 60, hash)
	broken.SignedHeader.Commit.Signatures[0].Signature[3] ^= 1
	run("update with a wrong signature", usual, update(id, broken))
	run("update of a frozen client", create(func(s *tm.ClientState) { s.FrozenHeight = client.NewHeight(0, 1) }), update(id, next))
	run("update of an expired client", create(func(s *tm.ClientState) { s.TrustingPeriod = time.Minute }), update(id, next))
	run("update of no client", nil, update(id, next))
	run("update of the chain itself", nil, update(own, next))
	run("update of a type that is not there", nil, update("06-solomachine-0", next))
	run("update that is not allowed", all(usual, func(ctx sdk.Context) {
		clients.SetParams(ctx, client.NewParams("08-wasm"))
	}), update(id, next))
	misbehaviour, err := client.NewMsgUpdateClient(id, tm.NewMisbehaviour(id, next, header(60, 50, 60, slices.Repeat([]byte{2}, 32))), relayer)
	require.NoError(t, err)
	run("misbehaviour", usual, misbehaviour)
	contract, err := client.NewMsgUpdateClient(id, &ibcwasm.ClientMessage{Data: []byte("message")}, relayer)
	require.NoError(t, err)
	run("update with a message for a contract", usual, contract)
	run("update with a message for a contract and more", usual, contract, update(id, next))
	old := func(ctx sdk.Context) {
		channels.SetChannel(ctx, port, to, channel.NewChannel(channel.OPEN, channel.UNORDERED, channel.NewCounterparty(port, from), []string{link}, "ics20-1"))
		channels.SetPacketCommitment(ctx, port, from, 1, channel.CommitPacket(packet(1, timeout)))
		channels.SetPacketReceipt(ctx, port, to, 1)
	}
	again := channel.NewMsgRecvPacket(packet(1, timeout), proof, at, relayer)
	run("update and receive again", all(usual, old), update(id, next), again)
	run("receive again and update", all(usual, old), again, update(id, next))
	// Its proof is wrong, but only the first check looks at it.
	connected := func(ctx sdk.Context) {
		app.IBCKeeper.ConnectionKeeper.SetConnection(ctx, "connection-0", connection.NewConnectionEnd(connection.OPEN, id, connection.NewCounterparty("07-tendermint-7", "connection-7", commitment.NewMerklePrefix([]byte("ibc"))), connection.GetCompatibleVersions(), 0))
		channels.SetChannel(ctx, port, to, channel.NewChannel(channel.OPEN, channel.UNORDERED, channel.NewCounterparty(port, from), []string{"connection-0"}, "ics20-1"))
	}
	run("update and receive with a wrong proof", all(usual, connected), update(id, next), channel.NewMsgRecvPacket(packet(1, timeout), proof, client.NewHeight(1, 60), relayer))
}
