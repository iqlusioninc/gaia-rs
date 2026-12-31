//! The messages that contracts send, and the replies that they get.

use celestia_proto::Any;
use celestia_proto::cosmos::bank::v1beta1::MsgSend;
use celestia_proto::cosmos::distribution::v1beta1::{
    MsgFundCommunityPool, MsgSetWithdrawAddress, MsgWithdrawDelegatorReward,
};
use celestia_proto::cosmos::gov::v1::{MsgVote, MsgVoteWeighted, VoteOption, WeightedVoteOption};
use celestia_proto::cosmos::staking::v1beta1::{MsgBeginRedelegate, MsgDelegate, MsgUndelegate};
use celestia_proto::ibc::applications::transfer::v1::MsgTransfer;
use celestia_proto::ibc::core::channel::v1::MsgChannelCloseInit;
use cosmos_sdk_wasmd::submessage::{ChildExit, LimitedGas};
use cosmwasm_std::Binary;
use kvstore::unwind::{self, Unwind};
use kvstore::{ChargeError, GasMeter};
use math::{Int, LegacyDec};
use prost::{Message, Name};
use sdk::Context;
use sdk::coins::{Coin, Coins};
use sdk::error::sdk as errors;
use sdk::router::MsgRouter;
use serde::{Serialize, Serializer};

use super::manage::{
    MsgClearAdmin, MsgInstantiateContract, MsgInstantiateContract2, MsgMigrateContract,
    MsgUpdateAdmin,
};
use super::response::{
    self, Attribute, BankMsg, CosmosMsg, DistributionMsg, GovMsg, IbcMsg, ReplyOn, StakingMsg,
    SubMsg, WasmMsg,
};
use super::{MsgExecuteContract, Result, charge, fields, is_unwinding, packets, wasm_error};
use crate::interchain::host::read_message;
use crate::router::{Router, as_held_by_go};
use crate::{gov, tokenfactory};

/// `MaxAnyMsgValueSize`.
const MAX_ANY_SIZE: usize = 512 * 1024;

/// `Reply`, in Go's order.
#[derive(Serialize)]
pub(super) struct Reply {
    gas_used: u64,
    id: u64,
    result: SubMsgResult,
    #[serde(skip_serializing_if = "is_empty")]
    payload: Binary,
}

fn is_empty(data: &Binary) -> bool {
    data.is_empty()
}

#[derive(Serialize)]
enum SubMsgResult {
    #[serde(rename = "ok")]
    Ok(SubMsgResponse),
    #[serde(rename = "error")]
    Err(String),
}

#[derive(Serialize)]
struct SubMsgResponse {
    events: Vec<Event>,
    #[serde(skip_serializing_if = "is_empty")]
    data: Binary,
    msg_responses: Vec<MsgResponse>,
}

#[derive(Serialize)]
struct Event {
    #[serde(rename = "type")]
    kind: String,
    #[serde(serialize_with = "attributes")]
    attributes: Vec<Attribute>,
}

/// Without relying on cosmwasm-std's field order.
fn attributes<S: Serializer>(attributes: &[Attribute], to: S) -> Result2<S> {
    #[derive(Serialize)]
    struct Pair<'a> {
        key: &'a str,
        value: &'a str,
    }
    to.collect_seq(attributes.iter().map(|a| Pair {
        key: &a.key,
        value: &a.value,
    }))
}

type Result2<S> = core::result::Result<<S as Serializer>::Ok, <S as Serializer>::Error>;

#[derive(Serialize)]
struct MsgResponse {
    type_url: String,
    value: Binary,
}

impl Reply {
    /// `ReplyCosts`.
    pub(super) fn cost(&self) -> u64 {
        let events = match &self.result {
            SubMsgResult::Ok(response) => response.events.as_slice(),
            SubMsgResult::Err(_) => &[],
        };
        cosmos_sdk_wasmd::events::reply_costs(
            true,
            events
                .iter()
                .map(|event| (event.kind.as_str(), fields(&event.attributes))),
        )
    }
}

impl Router<'_> {
    /// `DispatchSubmessages`. Returns the data of the last reply that set it.
    pub(super) fn dispatch_submessages(
        self,
        ctx: &mut Context<'_>,
        contract: &[u8],
        port: &str,
        messages: Vec<SubMsg>,
    ) -> Result<Option<Binary>> {
        use cosmos_sdk_wasmd::submessage::{Action, ChildEvents, ReplyOn as Policy};

        let mut data = None;
        for message in messages {
            let policy = match message.reply_on {
                ReplyOn::Never => Policy::Never,
                ReplyOn::Success => Policy::Success,
                ReplyOn::Error => Policy::Error,
                ReplyOn::Always => Policy::Always,
                ReplyOn::Unset => return Err(wasm_error(14, "replyOn value").into()),
            };
            let is_wasm = message.msg.wasm.is_some();
            let gas_limit =
                LimitedGas::select(ctx.gas.limit(), ctx.gas.consumed(), message.gas_limit);

            let before = ctx.events.take();
            let branch = ctx.branch();
            let result = match gas_limit {
                Some(limit) => with_gas_limit(ctx, limit, |ctx| {
                    self.dispatch(ctx, contract, port, message.msg)
                }),
                None => self.dispatch(ctx, contract, port, message.msg),
            };
            let mut events = ctx.events.take();
            let action = policy.after(result);
            if action.commits() {
                ctx.write(branch);
                ctx.events.emit_all(before);
                let child = ChildEvents::new(
                    events,
                    is_wasm,
                    |event| (&event.r#type, &mut event.attributes),
                    |attr| &attr.key,
                );
                events = if policy.on_success() {
                    child.reply().to_vec()
                } else {
                    Vec::new()
                };
                ctx.events.emit_all(child.into_committed());
            } else {
                // This also drops the events since the branch.
                ctx.discard(branch);
                ctx.events.emit_all(before);
            }

            let result = match action {
                Action::Abort(failure) => return Err(failure),
                Action::Continue => continue,
                Action::Reply(Err(failure)) if is_unwinding(ctx, &failure) => return Err(failure),
                Action::Reply(Err(failure)) => SubMsgResult::Err(failure.into_text()),
                Action::Reply(Ok(answer)) => SubMsgResult::Ok(response(events, answer)),
            };
            let reply = Reply {
                gas_used: 0,
                id: message.id,
                result,
                payload: message.payload.0.unwrap_or_default(),
            };
            let replied = self.reply(ctx, contract, &reply).map_err(|e| {
                if is_unwinding(ctx, &e) {
                    e
                } else {
                    e.wrap("reply")
                }
            })?;
            data = replied.or(data);
        }
        Ok(data)
    }

    /// The message handlers' `DispatchMsg`. If there are several messages, one
    /// is chosen in the order of Go's handlers.
    fn dispatch(
        self,
        ctx: &mut Context<'_>,
        contract: &[u8],
        port: &str,
        message: CosmosMsg,
    ) -> Result<Answer> {
        let votes = message
            .gov
            .as_ref()
            .is_some_and(|gov| gov.vote.is_some() || gov.vote_weighted.is_some());
        if votes
            || message
                .any
                .as_ref()
                .is_some_and(|any| gov::is_vote(&any.type_url))
        {
            gov::check_stake(ctx, contract)?;
        }
        if let Some(custom) = &message.custom.0
            && let Some(data) = tokenfactory::dispatch(ctx, contract, custom)?
        {
            return Ok(Answer {
                data,
                responses: vec![],
            });
        }
        let sender = x_auth::bech32(contract)?;
        let encoded = if let Some(message) = &message.bank {
            match &message.send {
                Some(message) if message.amount.is_empty() => return Ok(Answer::default()),
                Some(message) => Some(pack(&MsgSend {
                    from_address: sender,
                    to_address: message.to_address.clone(),
                    amount: coins(&message.amount)?.to_proto(),
                })),
                None => None,
            }
        } else if message.custom.0.is_some() {
            None
        } else if let Some(message) = message.distribution {
            distribution_message(sender, message)?
        } else if let Some(message) = &message.ibc {
            ibc_message(ctx, sender, message)?
        } else if let Some(message) = message.staking {
            staking_message(sender, message)?
        } else if let Some(message) = message.any {
            let value = message.value.into_vec();
            any_cost(ctx, &value)?;
            let message = Any {
                type_url: message.type_url,
                value,
            };
            let kind = &message.type_url;
            let log = format!("Cannot unpack proto message with type URL: {kind}");
            let message = read_message(message).map_err(|e| {
                if e.is_panic() {
                    return e;
                }
                wasm_error(10, &log)
            })?;
            let Some(message) = message else {
                let log = "expecting non nil value to create a new Any, failed packing protobuf \
                           message to Any";
                return Err(sdk::error::internal(log).into());
            };
            Some(as_held_by_go(&message))
        } else if let Some(message) = message.wasm {
            wasm_message(sender, message)?
        } else if let Some(message) = message.gov {
            vote(sender, message)?
        } else {
            None
        };
        if let Some(message) = encoded {
            return self.handle_sdk_message(ctx, contract, &message);
        }
        if let Some(message) = message.ibc
            && let Some(answer) = packets::dispatch(ctx, self.contracts, port, message)?
        {
            return Ok(answer);
        }
        if let Some(BankMsg {
            burn: Some(burn), ..
        }) = message.bank
        {
            tokenfactory::burn_coins(ctx, contract, &coins(&burn.amount)?)?;
            return Ok(Answer::default());
        }
        Err(wasm_error(20, "no handler found").into())
    }

    /// `handleSdkMessage`.
    fn handle_sdk_message(
        self,
        ctx: &mut Context<'_>,
        contract: &[u8],
        message: &Any,
    ) -> Result<Answer> {
        self.validate_basic(message)?;
        let signers = x_ante::txview::msg_signers(message)?;
        if signers.iter().any(|signer| signer != contract) {
            return Err(errors::unauthorized("contract doesn't have permission").into());
        }
        if !self.has_handler(&message.type_url) {
            return Err(errors::unknown_request("can't route message").into());
        }
        let response = match self.handle_wasm(ctx, message) {
            Some(response) => response?,
            None => self.handle(ctx, message)?,
        };
        Ok(Answer::new(response))
    }
}

fn pack<M: Message + Name>(message: &M) -> Any {
    Any::pack(message)
}

/// `EncodeDistributionMsg`. `None` if it is unknown, like for the others.
fn distribution_message(sender: String, message: DistributionMsg) -> Result<Option<Any>> {
    Ok(Some(if let Some(message) = message.set_withdraw_address {
        pack(&MsgSetWithdrawAddress {
            delegator_address: sender,
            withdraw_address: message.address,
        })
    } else if let Some(message) = message.withdraw_delegator_reward {
        pack(&MsgWithdrawDelegatorReward {
            delegator_address: sender,
            validator_address: message.validator,
        })
    } else if let Some(message) = message.fund_community_pool {
        pack(&MsgFundCommunityPool {
            depositor: sender,
            amount: coins(&message.amount)?.to_proto(),
        })
    } else {
        return Ok(None);
    }))
}

/// `EncodeStakingMsg`.
fn staking_message(sender: String, message: StakingMsg) -> Result<Option<Any>> {
    Ok(Some(if let Some(message) = message.delegate {
        pack(&MsgDelegate {
            delegator_address: sender,
            validator_address: message.validator,
            amount: Some(coin(&message.amount)?.to_proto()),
        })
    } else if let Some(message) = message.redelegate {
        pack(&MsgBeginRedelegate {
            delegator_address: sender,
            validator_src_address: message.src_validator,
            validator_dst_address: message.dst_validator,
            amount: Some(coin(&message.amount)?.to_proto()),
        })
    } else if let Some(message) = message.undelegate {
        pack(&MsgUndelegate {
            delegator_address: sender,
            validator_address: message.validator,
            amount: Some(coin(&message.amount)?.to_proto()),
        })
    } else {
        return Ok(None);
    }))
}

/// `EncodeIBCMsg`.
fn ibc_message(ctx: &mut Context<'_>, sender: String, message: &IbcMsg) -> Result<Option<Any>> {
    Ok(Some(if let Some(message) = &message.close_channel {
        pack(&MsgChannelCloseInit {
            port_id: format!("wasm.{sender}"),
            channel_id: message.channel_id.clone(),
            signer: sender,
        })
    } else if let Some(message) = &message.transfer {
        pack(&MsgTransfer {
            token: Some(
                coin(&message.amount)
                    .map_err(|e| e.wrap("amount"))?
                    .to_proto(),
            ),
            source_port: x_transfer::get_port(ctx)?,
            source_channel: message.channel_id.clone(),
            sender,
            receiver: message.to_address.clone(),
            timeout_height: Some(packets::height(&message.timeout)),
            timeout_timestamp: message.timeout.timestamp.0,
            memo: message.memo.clone(),
        })
    } else {
        return Ok(None);
    }))
}

/// `EncodeWasmMsg`.
fn wasm_message(sender: String, message: WasmMsg) -> Result<Option<Any>> {
    Ok(Some(if let Some(message) = message.execute {
        pack(&MsgExecuteContract {
            sender,
            contract: message.contract_addr,
            msg: message.msg.into_vec(),
            funds: coins(&message.funds)?.to_proto(),
        })
    } else if let Some(message) = message.instantiate {
        pack(&MsgInstantiateContract {
            sender,
            admin: message.admin,
            code_id: message.code_id,
            label: message.label,
            msg: message.msg.into_vec(),
            funds: coins(&message.funds)?.to_proto(),
        })
    } else if let Some(message) = message.instantiate2 {
        pack(&MsgInstantiateContract2 {
            sender,
            admin: message.admin,
            code_id: message.code_id,
            label: message.label,
            msg: message.msg.into_vec(),
            funds: coins(&message.funds)?.to_proto(),
            salt: message.salt.into_vec(),
            fix_msg: false,
        })
    } else if let Some(message) = message.migrate {
        pack(&MsgMigrateContract {
            sender,
            contract: message.contract_addr,
            code_id: message.new_code_id,
            msg: message.msg.into_vec(),
        })
    } else if let Some(message) = message.clear_admin {
        pack(&MsgClearAdmin {
            sender,
            contract: message.contract_addr,
        })
    } else if let Some(message) = message.update_admin {
        pack(&MsgUpdateAdmin {
            sender,
            new_admin: message.admin,
            contract: message.contract_addr,
        })
    } else {
        return Ok(None);
    }))
}

/// `EncodeGovMsg`.
fn vote(voter: String, message: GovMsg) -> Result<Option<Any>> {
    let option = |option| {
        Ok(i32::from(match option {
            response::VoteOption::Yes => VoteOption::Yes,
            response::VoteOption::No => VoteOption::No,
            response::VoteOption::Abstain => VoteOption::Abstain,
            response::VoteOption::NoWithVeto => VoteOption::NoWithVeto,
            response::VoteOption::Unset => return Err(wasm_error(14, "vote option")),
        }))
    };
    Ok(Some(if let Some(message) = message.vote {
        pack(&MsgVote {
            proposal_id: message.proposal_id,
            voter,
            option: option(message.option.unwrap_or(response::VoteOption::Unset))?,
            metadata: String::new(),
        })
    } else if let Some(message) = message.vote_weighted {
        let options = message.options.0.into_iter().map(|vote| {
            let weight = LegacyDec::from_str_go(&vote.weight)
                .map_err(|e| sdk::error::internal(e.to_string()))?;
            Ok(WeightedVoteOption {
                option: option(vote.option)?,
                weight: weight.to_string(),
            })
        });
        pack(&MsgVoteWeighted {
            proposal_id: message.proposal_id,
            voter,
            options: options.collect::<Result<_>>()?,
            metadata: String::new(),
        })
    } else {
        return Ok(None);
    }))
}

/// What `EncodeAnyMsg` checks and consumes.
fn any_cost(ctx: &mut Context<'_>, value: &[u8]) -> Result<()> {
    if value.len() > MAX_ANY_SIZE {
        return Err(wasm_error(13, "AnyMsg value size").into());
    }
    charge(ctx, 5 + value.len() as u64 / 1024, "unpacking AnyMsg")?;
    Ok(())
}

/// What a contract gets back for a message.
#[derive(Debug, Default)]
pub(super) struct Answer {
    data: Vec<u8>,
    responses: Vec<Any>,
}

impl Answer {
    pub(super) fn new(response: Any) -> Self {
        Self {
            data: response.value.clone(),
            responses: vec![response],
        }
    }
}

fn response(events: Vec<celestia_core_proto::abci::Event>, answer: Answer) -> SubMsgResponse {
    SubMsgResponse {
        events: events
            .into_iter()
            .map(|event| Event {
                kind: event.r#type,
                attributes: event
                    .attributes
                    .into_iter()
                    .map(|a| Attribute {
                        key: a.key,
                        value: a.value,
                    })
                    .collect(),
            })
            .collect(),
        data: answer.data.into(),
        msg_responses: answer
            .responses
            .into_iter()
            .map(|response| MsgResponse {
                type_url: response.type_url,
                value: response.value.into(),
            })
            .collect(),
    }
}

/// `dispatchMsgWithGasLimit`.
pub(super) fn with_gas_limit<T>(
    ctx: &mut Context<'_>,
    limit: LimitedGas,
    dispatch: impl FnOnce(&mut Context<'_>) -> Result<T>,
) -> Result<T> {
    let outer = std::mem::replace(&mut ctx.gas, GasMeter::new(limit.units()));
    let depth = ctx.multistore().depth();
    let (result, unwound) = unwind::scope(|| dispatch(ctx));
    if unwound.is_some() {
        while ctx.multistore().depth() > depth {
            ctx.multistore().discard_branch();
        }
    }
    let spent = std::mem::replace(&mut ctx.gas, outer).consumed();
    let exit = match &unwound {
        None => ChildExit::Returned,
        Some(Unwind::OutOfGas) => ChildExit::OutOfGas,
        Some(Unwind::Panic(_)) => ChildExit::Panicked,
    };
    // Settlement may itself unwind and charge the parent again.
    // Report the label of the operation that actually failed.
    let mut last_charge = "";
    limit
        .settle(spent, exit, |amount, descriptor| {
            last_charge = descriptor;
            ctx.gas.consume_deferred(amount, descriptor)
        })
        .map_err(|error| match error {
            ChargeError::OutOfGas { .. } => errors::out_of_gas(last_charge),
            ChargeError::Overflow => sdk::error::go_panic(format!("{{{last_charge}}}")),
        })?;
    match unwound {
        None => result,
        Some(Unwind::OutOfGas) => Err(errors::out_of_gas("SubMsg hit gas limit").into()),
        Some(Unwind::Panic(log)) => Err(sdk::error::go_panic(log).into()),
    }
}

/// `ConvertWasmCoinToSdkCoin`.
fn coin(coin: &response::Coin) -> Result<Coin> {
    let amount = Int::parse(&coin.amount)
        .map_err(|_| errors::invalid_coins(format!("{}{}", coin.amount, coin.denom)))?;
    let coin = Coin::with_amount(coin.denom.clone(), amount);
    if !coin.is_valid() {
        return Err(sdk::error::internal(format!("invalid coin: {coin}")).into());
    }
    Ok(coin)
}

/// `ConvertWasmCoinsToSdkCoins`.
fn coins(amounts: &[response::Coin]) -> Result<Coins> {
    let mut sum = sdk::coins::CoinTotals::default();
    for amount in amounts {
        let coin = coin(amount)?;
        sum.add(coin.denom, coin.amount)
            .map_err(sdk::coins::add_panic)?;
    }
    Ok(Coins::from(sum))
}
