//! `baseapp.MsgServiceRouter`: the messages that can be executed.

use celestia_proto::Any;
use celestia_proto::cosmos::{
    authz, bank, distribution, evidence, feegrant, gov, slashing, staking, upgrade, vesting,
};
use prost::{Message, Name};
use sdk::error::sdk as errors;
use sdk::router::MsgRouter;
use sdk::{Context, Result};

use crate::ibc::clients;
use crate::liquid::messages as liquid;
use crate::transfer::send as transfer;
use crate::wasm::light_client::code;
use crate::wasm::{self, Contracts};
use crate::{
    distribution as rewards, feemarket, gov as votes, handshake, ibc, ibc_v2, interchain, mint,
    multisend, params, ratelimit, sdk_messages, tokenfactory, unsupported,
};

pub(crate) fn decode<M: Message + Default>(msg: &Any) -> Result<M> {
    M::decode(msg.value.as_slice()).map_err(|e| errors::tx_decode(e.to_string()))
}

macro_rules! routes {
    ($router:ident; $($message:ty => $handler:expr,)*) => {
        fn is_routed(type_url: &str) -> bool {
            [$(<$message>::type_url()),*].iter().any(|url| url == type_url)
        }

        fn route($router: &Router<'_>, ctx: &mut Context<'_>, msg: &Any) -> Result<Any> {
            $(if msg.type_url == <$message>::type_url() {
                let response = $handler(ctx, &decode::<$message>(msg)?)?;
                return Ok(Any::pack(&response));
            })*
            Err(unsupported(&msg.type_url))
        }
    };
}

routes! {
    router;
    bank::v1beta1::MsgSend => x_bank::msgs::handle_send,
    bank::v1beta1::MsgMultiSend => multisend::multi_send,
    staking::v1beta1::MsgCreateValidator => x_staking::handle_create_validator,
    staking::v1beta1::MsgEditValidator => x_staking::handle_edit_validator,
    staking::v1beta1::MsgDelegate =>
        |ctx, msg| rewards::strictly(ctx, msg, x_staking::handle_delegate),
    staking::v1beta1::MsgBeginRedelegate =>
        |ctx, msg| rewards::strictly(ctx, msg, x_staking::handle_begin_redelegate),
    staking::v1beta1::MsgUndelegate =>
        |ctx, msg| rewards::strictly(ctx, msg, x_staking::handle_undelegate),
    staking::v1beta1::MsgCancelUnbondingDelegation =>
        |ctx, msg| rewards::strictly(ctx, msg, x_staking::handle_cancel_unbonding_delegation),
    distribution::v1beta1::MsgSetWithdrawAddress => rewards::set_withdraw_address,
    distribution::v1beta1::MsgWithdrawDelegatorReward =>
        rewards::withdraw_delegator_reward,
    distribution::v1beta1::MsgWithdrawValidatorCommission =>
        rewards::withdraw_validator_commission,
    distribution::v1beta1::MsgFundCommunityPool => x_distribution::handle_fund_community_pool,
    distribution::v1beta1::MsgCommunityPoolSpend => x_distribution::handle_community_pool_spend,
    distribution::v1beta1::MsgDepositValidatorRewardsPool =>
        x_distribution::handle_deposit_validator_rewards_pool,
    evidence::v1beta1::MsgSubmitEvidence => x_evidence::handle_submit_evidence,
    slashing::v1beta1::MsgUnjail => x_slashing::handle_unjail,
    gov::v1::MsgSubmitProposal => |ctx: &mut _, msg: &_| {
        x_gov::msgs::submit_proposal(ctx, router, msg)
    },
    gov::v1beta1::MsgSubmitProposal => |ctx: &mut _, msg: &_| {
        sdk_messages::submit_legacy_proposal(ctx, router, msg)
    },
    gov::v1::MsgExecLegacyContent => sdk_messages::exec_legacy_content,
    gov::v1::MsgDeposit => x_gov::msgs::deposit,
    gov::v1::MsgCancelProposal => x_gov::msgs::cancel_proposal,
    gov::v1beta1::MsgDeposit => x_gov::msgs::legacy_deposit,
    gov::v1::MsgVote => votes::vote,
    gov::v1::MsgVoteWeighted => votes::vote_weighted,
    gov::v1beta1::MsgVote => votes::legacy_vote,
    gov::v1beta1::MsgVoteWeighted => votes::legacy_vote_weighted,
    authz::v1beta1::MsgGrant => |ctx: &mut _, msg: &_| wasm::grant(ctx, router, msg),
    authz::v1beta1::MsgExec => |ctx: &mut _, msg: &_| wasm::exec(ctx, router, msg),
    authz::v1beta1::MsgRevoke => x_authz::handle_revoke,
    feegrant::v1beta1::MsgGrantAllowance => x_feegrant::handle_grant_allowance,
    feegrant::v1beta1::MsgRevokeAllowance => x_feegrant::handle_revoke_allowance,
    feegrant::v1beta1::MsgPruneAllowances => x_feegrant::handle_prune_allowances,
    vesting::v1beta1::MsgCreateVestingAccount => x_bank::vesting_msgs::handle_create_vesting_account,
    vesting::v1beta1::MsgCreatePermanentLockedAccount => x_bank::vesting_msgs::handle_create_permanent_locked_account,
    vesting::v1beta1::MsgCreatePeriodicVestingAccount => x_bank::vesting_msgs::handle_create_periodic_vesting_account,
    bank::v1beta1::MsgUpdateParams => x_bank::msgs::handle_update_params,
    bank::v1beta1::MsgSetSendEnabled => x_bank::msgs::handle_set_send_enabled,
    staking::v1beta1::MsgUpdateParams => x_staking::msgs::handle_update_params,
    slashing::v1beta1::MsgUpdateParams => x_slashing::handle_update_params,
    distribution::v1beta1::MsgUpdateParams => x_distribution::msgs::handle_update_params,
    gov::v1::MsgUpdateParams => x_gov::msgs::update_params,
    mint::MsgUpdateParams => mint::update_params,
    params::Auth => params::auth,
    params::Consensus => params::consensus,
    params::Clients => params::clients,
    params::Connections => params::connections,
    params::Transfer => params::transfer,
    params::Host => params::host,
    interchain::MsgUpdateParams => interchain::update_params,
    interchain::queries::MsgModuleQuerySafe => |ctx: &mut _, msg: &_| {
        interchain::queries::answer(ctx, router.contracts, msg)
    },
    tokenfactory::MsgUpdateParams => tokenfactory::update_params,
    feemarket::MsgParams => feemarket::update_params,
    liquid::MsgUpdateParams => liquid::update_params,
    ratelimit::MsgAddRateLimit => |ctx: &mut _, msg: &_| {
        ratelimit::add(ctx, router.contracts, msg)
    },
    ratelimit::MsgUpdateRateLimit => ratelimit::update,
    ratelimit::MsgRemoveRateLimit => ratelimit::remove,
    ratelimit::MsgResetRateLimit => ratelimit::reset_now,
    upgrade::v1beta1::MsgSoftwareUpgrade => x_upgrade::handle_software_upgrade,
    upgrade::v1beta1::MsgCancelUpgrade => x_upgrade::handle_cancel_upgrade,
    liquid::MsgTokenizeShares => liquid::tokenize,
    liquid::MsgRedeemTokensForShares => liquid::redeem,
    liquid::MsgTransferTokenizeShareRecord => liquid::transfer_record,
    liquid::MsgDisableTokenizeShares => liquid::disable,
    liquid::MsgEnableTokenizeShares => liquid::enable,
    liquid::MsgWithdrawTokenizeShareRecordReward => liquid::withdraw,
    liquid::MsgWithdrawAllTokenizeShareRecordReward => liquid::withdraw_all,
    ibc::MsgUpdateClient => |ctx: &mut _, msg: &_| {
        ibc::update_client(ctx, router.contracts, msg)
    },
    ibc::MsgSubmitMisbehaviour => |ctx: &mut _, msg: &_| {
        ibc::submit_misbehaviour(ctx, router.contracts, msg)
    },
    ibc::MsgUpgradeClient => |ctx: &mut _, msg: &_| {
        ibc::upgrade_client(ctx, router.contracts, msg)
    },
    ibc::MsgRecoverClient => |ctx: &mut _, msg: &_| {
        ibc::recover_client(ctx, router.contracts, msg)
    },
    clients::MsgRegisterCounterparty => clients::register_counterparty,
    clients::MsgUpdateClientConfig => clients::update_config,
    clients::MsgDeleteClientCreator => clients::delete_creator,
    clients::MsgIbcSoftwareUpgrade => clients::software_upgrade,
    code::MsgStoreCode => |ctx: &mut _, msg: &_| code::store(ctx, router.contracts, msg),
    code::MsgRemoveChecksum => code::remove,
    code::MsgMigrateContract => |ctx: &mut _, msg: &_| code::migrate(ctx, router.contracts, msg),
    ibc::MsgRecvPacket => |ctx: &mut _, msg: &_| ibc::recv_packet(ctx, router, msg),
    ibc::MsgAcknowledgement => |ctx: &mut _, msg: &_| ibc::acknowledge(ctx, router, msg),
    ibc::MsgTimeout => |ctx: &mut _, msg: &_| ibc::time_out(ctx, router, msg),
    ibc::MsgTimeoutOnClose => |ctx: &mut _, msg: &_| {
        ibc::time_out_on_close(ctx, router, msg)
    },
    handshake::MsgCreateClient => |ctx: &mut _, msg: &_| {
        handshake::create_client(ctx, router.contracts, msg)
    },
    handshake::MsgConnectionOpenInit => |ctx: &mut _, msg: &_| {
        handshake::connection_open_init(ctx, router.contracts, msg)
    },
    handshake::MsgConnectionOpenTry => |ctx: &mut _, msg: &_| {
        handshake::connection_open_try(ctx, router.contracts, msg)
    },
    handshake::MsgConnectionOpenAck => |ctx: &mut _, msg: &_| {
        handshake::connection_open_ack(ctx, router.contracts, msg)
    },
    handshake::MsgConnectionOpenConfirm => |ctx: &mut _, msg: &_| {
        handshake::connection_open_confirm(ctx, router.contracts, msg)
    },
    handshake::MsgChannelOpenInit => |ctx: &mut _, msg: &_| {
        handshake::channel_open_init(ctx, router, msg)
    },
    handshake::MsgChannelOpenTry => |ctx: &mut _, msg: &_| {
        handshake::channel_open_try(ctx, router, msg)
    },
    handshake::MsgChannelOpenAck => |ctx: &mut _, msg: &_| {
        handshake::channel_open_ack(ctx, router, msg)
    },
    handshake::MsgChannelOpenConfirm => |ctx: &mut _, msg: &_| {
        handshake::channel_open_confirm(ctx, router, msg)
    },
    handshake::MsgChannelCloseInit => |ctx: &mut _, msg: &_| {
        handshake::channel_close_init(ctx, router, msg)
    },
    handshake::MsgChannelCloseConfirm => |ctx: &mut _, msg: &_| {
        handshake::channel_close_confirm(ctx, router, msg)
    },
    ibc_v2::MsgSendPacket => |ctx: &mut _, msg: &_| {
        ibc_v2::send_packet(ctx, router.contracts, msg)
    },
    ibc_v2::MsgRecvPacket => |ctx: &mut _, msg: &_| ibc_v2::receive_packet(ctx, router, msg),
    ibc_v2::MsgAcknowledgement => |ctx: &mut _, msg: &_| ibc_v2::acknowledge(ctx, router, msg),
    ibc_v2::MsgTimeout => |ctx: &mut _, msg: &_| ibc_v2::time_out(ctx, router, msg),
    interchain::MsgRegisterInterchainAccount => |ctx: &mut _, msg: &_| {
        interchain::register(ctx, router.contracts, msg)
    },
    interchain::MsgSendTx => |ctx: &mut _, msg: &_| {
        interchain::send(ctx, router.contracts, msg)
    },
    transfer::MsgTransfer => |ctx: &mut _, msg: &_| transfer::transfer(ctx, *router, msg),
    tokenfactory::MsgMint => tokenfactory::handle_mint,
    tokenfactory::MsgBurn => tokenfactory::handle_burn,
    tokenfactory::MsgCreateDenom => tokenfactory::handle_create_denom,
    tokenfactory::MsgForceTransfer => tokenfactory::handle_force_transfer,
    tokenfactory::MsgChangeAdmin => tokenfactory::handle_change_admin,
    tokenfactory::MsgSetDenomMetadata => tokenfactory::handle_set_denom_metadata,
}

/// Runs a transaction's or a proposal's messages, and those inside them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Router<'a> {
    pub(crate) contracts: &'a Contracts,
    /// The transaction's position in the block, which contracts can see.
    pub(crate) tx_index: Option<u32>,
    /// How many contracts are waiting for the messages they sent.
    pub(crate) call_depth: u32,
    /// How many contracts are waiting for a contract's answer.
    pub(crate) query_depth: u32,
    /// The gas that the block's earlier transactions consumed.
    pub(crate) block_gas: u64,
    /// Whether this is for a contract that governance instantiated, which may
    /// instantiate others from any code.
    pub(crate) for_governance: bool,
}

impl<'a> Router<'a> {
    pub(crate) fn new(contracts: &'a Contracts, tx_index: Option<u32>, block_gas: u64) -> Self {
        Self {
            contracts,
            tx_index,
            call_depth: 0,
            query_depth: 0,
            block_gas,
            for_governance: false,
        }
    }
}

pub(crate) fn has_handler(type_url: &str) -> bool {
    is_routed(type_url) || wasm::is_wasm_message(type_url)
}

/// `ValidateBasic` of IBC v2's messages and those that only governance may send.
fn validate_others(msg: &Any) -> Option<Result<()>> {
    macro_rules! checks {
        ($($message:ty => $check:expr,)*) => {
            $(if msg.type_url == <$message>::type_url() {
                return Some(decode::<$message>(msg).and_then(|msg| $check(&msg)));
            })*
        };
    }
    checks! {
        clients::MsgRegisterCounterparty => clients::validate_register,
        clients::MsgUpdateClientConfig => clients::validate_config,
        clients::MsgDeleteClientCreator => clients::validate_delete_creator,
        clients::MsgIbcSoftwareUpgrade => clients::validate_software_upgrade,
        ibc::MsgUpgradeClient => handshake::validate_upgrade,
        code::MsgStoreCode => code::validate_store,
        code::MsgRemoveChecksum => code::validate_remove,
        code::MsgMigrateContract => code::validate_migrate,
        feemarket::MsgParams => |msg: &feemarket::MsgParams| {
            sdk::address::acc_from_bech32(&msg.authority).map(|_| ())
        },
        gov::v1::MsgExecLegacyContent => x_gov::msgs::validate_basic_exec_legacy_content,
        handshake::MsgCreateClient => handshake::validate_create,
        handshake::MsgConnectionOpenInit => handshake::validate_open_init,
        handshake::MsgConnectionOpenTry => handshake::validate_open_try,
        handshake::MsgConnectionOpenAck => handshake::validate_open_ack,
        ibc_v2::MsgSendPacket => ibc_v2::validate_send,
        ibc_v2::MsgRecvPacket => ibc_v2::validate_receive,
        ibc_v2::MsgAcknowledgement => ibc_v2::validate_acknowledgement,
        ibc_v2::MsgTimeout => ibc_v2::validate_timeout,
        params::Clients => params::validate_clients,
        params::Transfer => params::validate_transfer,
        params::Host => params::validate_host,
        interchain::MsgUpdateParams => |msg: &interchain::MsgUpdateParams| {
            params::validate_signer(&msg.signer)
        },
        interchain::queries::MsgModuleQuerySafe => interchain::queries::validate,
        tokenfactory::MsgUpdateParams => tokenfactory::validate_update_params,
        ratelimit::MsgAddRateLimit => ratelimit::validate_add,
        ratelimit::MsgUpdateRateLimit => ratelimit::validate_update,
        ratelimit::MsgRemoveRateLimit => ratelimit::validate_remove,
        ratelimit::MsgResetRateLimit => ratelimit::validate_reset,
    }
    None
}

impl MsgRouter for Router<'_> {
    fn has_handler(&self, type_url: &str) -> bool {
        has_handler(type_url)
    }

    fn validate_basic(&self, msg: &Any) -> Result<()> {
        validate(&as_held_by_go(msg))
    }

    fn handle(&self, ctx: &mut Context<'_>, msg: &Any) -> Result<Any> {
        let msg = &as_held_by_go(msg);
        if let Some(handled) = self.handle_wasm(ctx, msg) {
            return handled.map_err(|failure| failure.error);
        }
        if msg.type_url == staking::v1beta1::MsgEditValidator::type_url()
            && [3, 4]
                .iter()
                .any(|field| x_staking::msgs::empty_field(&msg.value, *field))
        {
            // Go tells it from one that is not there.
            validate(msg)?;
            let response = x_staking::handle_edit_validator_wire(ctx, &decode(msg)?, &msg.value)?;
            return Ok(Any::pack(&response));
        }
        validate(msg)?;
        route(self, ctx, msg)
    }

    fn msg_text(&self, msg: &Any) -> String {
        text(msg)
    }
}

/// How Go prints a message, for errors. That of a proposal that failed is stored.
pub(crate) fn text(msg: &Any) -> String {
    if sdk_messages::is_removed(&msg.type_url) {
        return "{}".to_owned();
    }
    let msg = txdecode::gogo_marshaled_wire_repacked(msg);
    x_ante::gogotext::compact_text(&msg.type_url, &msg.value, crate::SHARED_MODULE_RULES)
        .unwrap_or_else(|| msg.type_url.clone())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod texts {
    use celestia_proto::Any;
    use cosmwasm_std::Binary;

    #[derive(serde::Deserialize)]
    struct Case {
        url: String,
        value: Option<Binary>,
        text: Binary,
    }

    #[test]
    fn prints_messages_as_go_does() {
        crate::configure_shared_crates().unwrap();
        let cases: Vec<Case> =
            serde_json::from_str(include_str!("../testdata/texts.json")).unwrap();
        assert!(cases.len() > 500);
        let mut differences = vec![];
        for case in cases {
            let message = Any {
                type_url: case.url,
                value: case.value.unwrap_or_default().to_vec(),
            };
            let (ours, gos) = (super::text(&message), String::from_utf8(case.text.to_vec()));
            if Ok(&ours) != gos.as_ref() {
                differences.push(format!(
                    "{}: {ours}\n    instead of {gos:?}",
                    message.type_url
                ));
            }
        }
        let count = differences.len();
        assert!(count == 0, "{count}:\n{}", differences.join("\n"));
    }
}

#[cfg(test)]
mod edited_validators {
    #[test]
    fn edits_validators_as_gaia_does() {
        let fixtures = include_str!("../testdata/validator_edits.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }

    // Even above 60%, Gaia checks the validator's own maximum. Match
    // the complete v29.2.1 state changes, events, errors and gas.
    #[test]
    fn commission_limits_follow_the_gaia_keeper() {
        let fixtures = include_str!("../testdata/validator_commission_limits.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }
}

/// The message after cosmos-sdk decoded it, in an encoding that prost reads
/// like Go. Since v0.53 that encodes it again, which has a side effect: numbers
/// of the type `Int` that the message does not have become zero. Those of the
/// type `LegacyDec` do not.
pub(crate) fn as_held_by_go(msg: &Any) -> Any {
    let compatible = txdecode::prost_compatible_repacked(msg);
    txdecode::gogo_marshaled(compatible.as_ref().unwrap_or(msg))
}

/// `ValidateBasic`.
pub(crate) fn validate(msg: &Any) -> Result<()> {
    let checked = wasm::validate(msg).or_else(|| sdk_messages::validate_removed(msg));
    if let Some(checked) = checked {
        return checked;
    }
    if msg.type_url == transfer::MsgTransfer::type_url() {
        return transfer::validate_message(&decode(msg)?);
    }
    if msg.type_url == tokenfactory::MsgMint::type_url() {
        return tokenfactory::validate_mint(&decode(msg)?).map(|_| ());
    }
    if msg.type_url == tokenfactory::MsgBurn::type_url() {
        return tokenfactory::validate_burn(&decode(msg)?).map(|_| ());
    }
    if msg.type_url == tokenfactory::MsgCreateDenom::type_url() {
        return tokenfactory::validate_create_denom(&decode(msg)?).map(|_| ());
    }
    if msg.type_url == tokenfactory::MsgForceTransfer::type_url() {
        return tokenfactory::validate_force_transfer(&decode(msg)?);
    }
    if msg.type_url == tokenfactory::MsgChangeAdmin::type_url() {
        return tokenfactory::validate_change_admin(&decode(msg)?);
    }
    if msg.type_url == tokenfactory::MsgSetDenomMetadata::type_url() {
        return tokenfactory::validate_set_denom_metadata(&decode(msg)?);
    }
    if msg.type_url == interchain::MsgRegisterInterchainAccount::type_url() {
        return interchain::validate_register(&decode(msg)?);
    }
    if msg.type_url == interchain::MsgSendTx::type_url() {
        return interchain::validate_send(&decode(msg)?);
    }
    if let Some(checked) = validate_others(msg) {
        return checked;
    }
    let update = if msg.type_url == ibc::MsgUpdateClient::type_url() {
        let msg: ibc::MsgUpdateClient = decode(msg)?;
        ibc::validate_wasm_update(&msg.client_id, msg.client_message.as_ref(), &msg.signer)
    } else if msg.type_url == ibc::MsgSubmitMisbehaviour::type_url() {
        let msg: ibc::MsgSubmitMisbehaviour = decode(msg)?;
        ibc::validate_wasm_update(&msg.client_id, msg.misbehaviour.as_ref(), &msg.signer)
    } else {
        None
    };
    if let Some(checked) = update {
        return checked;
    }
    ibc::validate_basic(msg)
}

#[cfg(test)]
mod tests;
