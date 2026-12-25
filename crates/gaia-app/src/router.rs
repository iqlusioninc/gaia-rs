//! `baseapp.MsgServiceRouter`: the messages that can be executed.

use celestia_proto::Any;
use celestia_proto::cosmos::{
    authz, bank, distribution, feegrant, gov, slashing, staking, vesting,
};
use prost::{Message, Name};
use sdk::error::sdk as errors;
use sdk::router::MsgRouter;
use sdk::{Context, Result};

use crate::{distribution as rewards, ibc, unsupported};

fn decode<M: Message + Default>(msg: &Any) -> Result<M> {
    M::decode(msg.value.as_slice()).map_err(|e| errors::tx_decode(e.to_string()))
}

macro_rules! routes {
    ($($message:ty => $handler:expr,)*) => {
        fn is_routed(type_url: &str) -> bool {
            [$(<$message>::type_url()),*].iter().any(|url| url == type_url)
        }

        fn route(ctx: &mut Context<'_>, msg: &Any) -> Result<Any> {
            $(if msg.type_url == <$message>::type_url() {
                let response = $handler(ctx, &decode::<$message>(msg)?)?;
                return Ok(Any::pack(&response));
            })*
            Err(unsupported(&msg.type_url))
        }
    };
}

routes! {
    bank::v1beta1::MsgSend => x_bank::msgs::handle_send,
    bank::v1beta1::MsgMultiSend => x_bank::msgs::handle_multi_send,
    staking::v1beta1::MsgCreateValidator => x_staking::handle_create_validator,
    staking::v1beta1::MsgDelegate => x_staking::handle_delegate,
    staking::v1beta1::MsgBeginRedelegate => x_staking::handle_begin_redelegate,
    staking::v1beta1::MsgUndelegate => x_staking::handle_undelegate,
    staking::v1beta1::MsgCancelUnbondingDelegation =>
        x_staking::handle_cancel_unbonding_delegation,
    distribution::v1beta1::MsgSetWithdrawAddress => x_distribution::handle_set_withdraw_address,
    distribution::v1beta1::MsgWithdrawDelegatorReward =>
        rewards::withdraw_delegator_reward,
    distribution::v1beta1::MsgWithdrawValidatorCommission =>
        rewards::withdraw_validator_commission,
    distribution::v1beta1::MsgFundCommunityPool => x_distribution::handle_fund_community_pool,
    distribution::v1beta1::MsgCommunityPoolSpend => x_distribution::handle_community_pool_spend,
    slashing::v1beta1::MsgUnjail => x_slashing::handle_unjail,
    gov::v1::MsgSubmitProposal => |ctx: &mut _, msg: &_| {
        x_gov::msgs::submit_proposal(ctx, &Router, msg)
    },
    gov::v1::MsgDeposit => x_gov::msgs::deposit,
    gov::v1::MsgCancelProposal => x_gov::msgs::cancel_proposal,
    gov::v1beta1::MsgDeposit => x_gov::msgs::legacy_deposit,
    authz::v1beta1::MsgGrant => |ctx: &mut _, msg: &_| x_authz::handle_grant(ctx, &Router, msg),
    authz::v1beta1::MsgExec => |ctx: &mut _, msg: &_| x_authz::handle_exec(ctx, &Router, msg),
    authz::v1beta1::MsgRevoke => x_authz::handle_revoke,
    feegrant::v1beta1::MsgGrantAllowance => x_feegrant::handle_grant_allowance,
    feegrant::v1beta1::MsgRevokeAllowance => x_feegrant::handle_revoke_allowance,
    feegrant::v1beta1::MsgPruneAllowances => x_feegrant::handle_prune_allowances,
    vesting::v1beta1::MsgCreateVestingAccount =>
        x_bank::vesting_msgs::handle_create_vesting_account,
    vesting::v1beta1::MsgCreatePermanentLockedAccount =>
        x_bank::vesting_msgs::handle_create_permanent_locked_account,
    vesting::v1beta1::MsgCreatePeriodicVestingAccount =>
        x_bank::vesting_msgs::handle_create_periodic_vesting_account,
    ibc::MsgUpdateClient => ibc::update_client,
    ibc::MsgRecvPacket => ibc::recv_packet,
}

/// Runs a transaction's or a proposal's messages, and those inside them.
pub(crate) struct Router;

impl MsgRouter for Router {
    fn has_handler(&self, type_url: &str) -> bool {
        // Gaia may well know a message that is not routed here.
        is_routed(type_url) || {
            unsupported(type_url);
            false
        }
    }

    fn validate_basic(&self, msg: &Any) -> Result<()> {
        x_ibc::msgs::validate_basic(msg).unwrap_or(Ok(()))
    }

    fn handle(&self, ctx: &mut Context<'_>, msg: &Any) -> Result<Any> {
        let compatible = txdecode::prost_compatible(msg);
        let msg = compatible.as_ref().unwrap_or(msg);
        self.validate_basic(msg)?;
        route(ctx, msg)
    }
}
