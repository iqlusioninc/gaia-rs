//! The messages that contracts send, and the replies that they get.

use std::collections::HashSet;
use std::fmt;

use celestia_proto::Any;
use celestia_proto::cosmos::bank::v1beta1::MsgSend;
use celestia_proto::cosmos::distribution::v1beta1::{
    MsgFundCommunityPool, MsgSetWithdrawAddress, MsgWithdrawDelegatorReward,
};
use celestia_proto::cosmos::gov::v1::{MsgVote, MsgVoteWeighted, VoteOption, WeightedVoteOption};
use celestia_proto::cosmos::staking::v1beta1::{MsgBeginRedelegate, MsgDelegate, MsgUndelegate};
use celestia_proto::ibc::applications::transfer::v1::MsgTransfer;
use celestia_proto::ibc::core::channel::v1::MsgChannelCloseInit;
use cosmwasm_std::{
    Attribute, BankMsg, Binary, CosmosMsg, DistributionMsg, GovMsg, IbcMsg, ReplyOn, StakingMsg,
    SubMsg, WasmMsg,
};
use kvstore::GasMeter;
use kvstore::unwind::{self, Unwind};
use math::LegacyDec;
use prost::{Message, Name};
use sdk::Context;
use sdk::coins::{Coin, Coins};
use sdk::error::sdk as errors;
use sdk::router::MsgRouter;
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::{Serialize, Serializer};
use serde_json::Value;

use super::manage::{
    MsgClearAdmin, MsgInstantiateContract, MsgInstantiateContract2, MsgMigrateContract,
    MsgUpdateAdmin,
};
use super::{
    MsgExecuteContract, PINNED_INSTANCE_COST, Result, attribute_costs, charge, is_unwinding,
    packets, wasm_error,
};
use crate::router::Router;
use crate::{gov, tokenfactory, tx, unsupported};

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
        let mut gas = PINNED_INSTANCE_COST;
        if let SubMsgResult::Ok(response) = &self.result {
            let mut all = vec![];
            for event in &response.events {
                gas += event.kind.len() as u64;
                all.extend_from_slice(&event.attributes);
            }
            gas += attribute_costs(&all, &mut 100);
        }
        gas
    }
}

impl Router<'_> {
    /// `DispatchSubmessages`. Returns the data of the last reply that set it.
    pub(super) fn dispatch_submessages(
        self,
        ctx: &mut Context<'_>,
        contract: &[u8],
        port: &str,
        messages: Vec<SubMsg<Value>>,
    ) -> Result<Option<Binary>> {
        let mut data = None;
        for message in messages {
            let is_wasm = matches!(message.msg, CosmosMsg::Wasm(_));
            let left = ctx.gas.remaining();
            let gas_limit = message
                .gas_limit
                .filter(|limit| left.is_none_or(|left| *limit < left));

            let before = ctx.events.take();
            let branch = ctx.branch();
            let result = match gas_limit {
                Some(limit) => with_gas_limit(ctx, limit, |ctx| {
                    self.dispatch(ctx, contract, port, message.msg)
                }),
                None => self.dispatch(ctx, contract, port, message.msg),
            };
            let mut events = ctx.events.take();
            ctx.events.emit_all(before);
            if result.is_ok() {
                ctx.write(branch);
                events.retain(|event| event.r#type != "message");
                if is_wasm {
                    // Go sorts them for the reply, but in place.
                    for event in &mut events {
                        event.attributes.sort_by(|a, b| a.key.cmp(&b.key));
                    }
                }
                ctx.events.emit_all(events.clone());
            } else {
                ctx.discard(branch);
            }

            let result = match (result, message.reply_on) {
                (Err(failure), _) if is_unwinding(ctx, &failure) => return Err(failure),
                (Err(failure), ReplyOn::Success | ReplyOn::Never) => return Err(failure),
                (Ok(_), ReplyOn::Error | ReplyOn::Never) => continue,
                (Err(failure), ReplyOn::Always | ReplyOn::Error) => {
                    SubMsgResult::Err(failure.into_text())
                }
                (Ok(answer), ReplyOn::Always | ReplyOn::Success) => {
                    let events = if is_wasm { events } else { vec![] };
                    SubMsgResult::Ok(response(events, answer))
                }
            };
            let reply = Reply {
                gas_used: 0,
                id: message.id,
                result,
                payload: message.payload,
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

    /// The message handlers' `DispatchMsg`.
    fn dispatch(
        self,
        ctx: &mut Context<'_>,
        contract: &[u8],
        port: &str,
        message: CosmosMsg<Value>,
    ) -> Result<Answer> {
        let sender = x_auth::bech32(contract)?;
        let message = match message {
            CosmosMsg::Bank(BankMsg::Send { amount, .. }) if amount.is_empty() => {
                return Ok(Answer::default());
            }
            CosmosMsg::Bank(BankMsg::Burn { amount }) => {
                tokenfactory::burn_coins(ctx, contract, &coins(&amount)?)?;
                return Ok(Answer::default());
            }
            CosmosMsg::Bank(BankMsg::Send { to_address, amount }) => pack(&MsgSend {
                from_address: sender,
                to_address,
                amount: coins(&amount)?.to_proto(),
            }),
            CosmosMsg::Staking(StakingMsg::Delegate { validator, amount }) => pack(&MsgDelegate {
                delegator_address: sender,
                validator_address: validator,
                amount: Some(coin(&amount)?.to_proto()),
            }),
            CosmosMsg::Staking(StakingMsg::Undelegate { validator, amount }) => {
                pack(&MsgUndelegate {
                    delegator_address: sender,
                    validator_address: validator,
                    amount: Some(coin(&amount)?.to_proto()),
                })
            }
            CosmosMsg::Staking(StakingMsg::Redelegate {
                src_validator,
                dst_validator,
                amount,
            }) => pack(&MsgBeginRedelegate {
                delegator_address: sender,
                validator_src_address: src_validator,
                validator_dst_address: dst_validator,
                amount: Some(coin(&amount)?.to_proto()),
            }),
            CosmosMsg::Distribution(DistributionMsg::SetWithdrawAddress { address }) => {
                pack(&MsgSetWithdrawAddress {
                    delegator_address: sender,
                    withdraw_address: address,
                })
            }
            CosmosMsg::Distribution(DistributionMsg::WithdrawDelegatorReward { validator }) => {
                pack(&MsgWithdrawDelegatorReward {
                    delegator_address: sender,
                    validator_address: validator,
                })
            }
            CosmosMsg::Distribution(DistributionMsg::FundCommunityPool { amount }) => {
                pack(&MsgFundCommunityPool {
                    depositor: sender,
                    amount: coins(&amount)?.to_proto(),
                })
            }
            CosmosMsg::Wasm(message) => wasm_message(sender, message)?,
            CosmosMsg::Gov(message) => {
                gov::check_stake(ctx, contract)?;
                vote(sender, message)?
            }
            CosmosMsg::Any(message) => {
                gov::check_contract(ctx, contract, &message.type_url)?;
                any_cost(ctx, &message.value)?;
                Any {
                    type_url: message.type_url,
                    value: message.value.to_vec(),
                }
            }
            #[expect(deprecated, reason = "older contracts use it")]
            CosmosMsg::Stargate { type_url, value } => {
                gov::check_contract(ctx, contract, &type_url)?;
                any_cost(ctx, &value)?;
                Any {
                    type_url,
                    value: value.to_vec(),
                }
            }
            CosmosMsg::Custom(message) => {
                return Ok(Answer {
                    data: tokenfactory::dispatch(ctx, contract, message)?,
                    responses: vec![],
                });
            }
            CosmosMsg::Ibc(IbcMsg::Transfer {
                channel_id,
                to_address,
                amount,
                timeout,
                memo,
            }) => pack(&MsgTransfer {
                token: Some(coin(&amount).map_err(|e| e.wrap("amount"))?.to_proto()),
                source_port: x_transfer::get_port(ctx)?,
                source_channel: channel_id,
                sender,
                receiver: to_address,
                timeout_height: Some(packets::height(&timeout)),
                timeout_timestamp: timeout.timestamp().map_or(0, |time| time.nanos()),
                memo: memo.unwrap_or_default(),
            }),
            CosmosMsg::Ibc(IbcMsg::CloseChannel { channel_id }) => pack(&MsgChannelCloseInit {
                port_id: port.to_owned(),
                channel_id,
                signer: sender,
            }),
            CosmosMsg::Ibc(message) => return packets::dispatch(ctx, port, message),
            message => {
                let message = serde_json::to_value(message).unwrap_or_default();
                return Err(unsupported(&format!(
                    "a contract's message of the kind {}",
                    kind(&message)
                ))
                .into());
            }
        };
        self.handle_sdk_message(ctx, contract, &message)
    }

    /// `handleSdkMessage`.
    fn handle_sdk_message(
        self,
        ctx: &mut Context<'_>,
        contract: &[u8],
        message: &Any,
    ) -> Result<Answer> {
        if tx::names_disputed_account(&message.value)?.is_some() {
            return Err(unsupported("a contract that names a module account").into());
        }
        if !self.has_handler(&message.type_url) {
            return Err(errors::unknown_request("can't route message").into());
        }
        self.validate_basic(message)?;
        let signers = x_ante::txview::msg_signers(message)?;
        if signers.iter().any(|signer| signer != contract) {
            return Err(errors::unauthorized("contract doesn't have permission").into());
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

/// `EncodeWasmMsg`.
fn wasm_message(sender: String, message: WasmMsg) -> Result<Any> {
    Ok(match message {
        WasmMsg::Execute {
            contract_addr,
            msg,
            funds,
        } => pack(&MsgExecuteContract {
            sender,
            contract: contract_addr,
            msg: msg.into(),
            funds: coins(&funds)?.to_proto(),
        }),
        WasmMsg::Instantiate {
            admin,
            code_id,
            msg,
            funds,
            label,
        } => pack(&MsgInstantiateContract {
            sender,
            admin: admin.unwrap_or_default(),
            code_id,
            label,
            msg: msg.into(),
            funds: coins(&funds)?.to_proto(),
        }),
        WasmMsg::Instantiate2 {
            admin,
            code_id,
            label,
            msg,
            funds,
            salt,
        } => pack(&MsgInstantiateContract2 {
            sender,
            admin: admin.unwrap_or_default(),
            code_id,
            label,
            msg: msg.into(),
            funds: coins(&funds)?.to_proto(),
            salt: salt.into(),
            fix_msg: false,
        }),
        WasmMsg::Migrate {
            contract_addr,
            new_code_id,
            msg,
        } => pack(&MsgMigrateContract {
            sender,
            contract: contract_addr,
            code_id: new_code_id,
            msg: msg.into(),
        }),
        WasmMsg::UpdateAdmin {
            contract_addr,
            admin,
        } => pack(&MsgUpdateAdmin {
            sender,
            new_admin: admin,
            contract: contract_addr,
        }),
        WasmMsg::ClearAdmin { contract_addr } => pack(&MsgClearAdmin {
            sender,
            contract: contract_addr,
        }),
        message => {
            let message = serde_json::to_value(message).unwrap_or_default();
            let what = format!("a contract's message of the kind wasm.{}", kind(&message));
            return Err(unsupported(&what).into());
        }
    })
}

/// `EncodeGovMsg`.
fn vote(voter: String, message: GovMsg) -> Result<Any> {
    let option = |option| {
        i32::from(match option {
            cosmwasm_std::VoteOption::Yes => VoteOption::Yes,
            cosmwasm_std::VoteOption::No => VoteOption::No,
            cosmwasm_std::VoteOption::Abstain => VoteOption::Abstain,
            cosmwasm_std::VoteOption::NoWithVeto => VoteOption::NoWithVeto,
        })
    };
    Ok(match message {
        GovMsg::Vote {
            proposal_id,
            option: vote,
        } => pack(&MsgVote {
            proposal_id,
            voter,
            option: option(vote),
            metadata: String::new(),
        }),
        GovMsg::VoteWeighted {
            proposal_id,
            options,
        } => {
            let options = options.into_iter().map(|vote| {
                let weight = LegacyDec::from_str_go(&vote.weight.to_string())
                    .map_err(|e| sdk::error::internal(e.to_string()))?;
                Ok(WeightedVoteOption {
                    option: option(vote.option),
                    weight: weight.to_string(),
                })
            });
            pack(&MsgVoteWeighted {
                proposal_id,
                voter,
                options: options.collect::<Result<_>>()?,
                metadata: String::new(),
            })
        }
    })
}

/// What `EncodeAnyMsg` checks and consumes.
fn any_cost(ctx: &mut Context<'_>, value: &[u8]) -> Result<()> {
    if value.len() > MAX_ANY_SIZE {
        return Err(wasm_error(13, "AnyMsg value size").into());
    }
    charge(ctx, 5 + value.len() as u64 / 1024, "unpacking AnyMsg")?;
    Ok(())
}

/// Like `{"bank":{"burn":..}}` to `bank.burn`.
pub(crate) fn kind(message: &Value) -> String {
    let mut names = vec![];
    let mut value = message;
    while names.len() < 2
        && let Some((name, inner)) = value.as_object().and_then(|o| o.iter().next())
    {
        names.push(name.as_str());
        value = inner;
    }
    names.join(".")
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
                    .map(|a| Attribute::new(a.key, a.value))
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
fn with_gas_limit<T>(
    ctx: &mut Context<'_>,
    limit: u64,
    dispatch: impl FnOnce(&mut Context<'_>) -> Result<T>,
) -> Result<T> {
    let outer = std::mem::replace(&mut ctx.gas, GasMeter::new(limit));
    let depth = ctx.multistore().depth();
    let (result, unwound) = unwind::scope(|| dispatch(ctx));
    if unwound.is_some() {
        while ctx.multistore().depth() > depth {
            ctx.multistore().discard_branch();
        }
    }
    let spent = std::mem::replace(&mut ctx.gas, outer).consumed();
    match unwound {
        None => {
            charge(ctx, spent, "From limited Sub-Message")?;
            result
        }
        Some(Unwind::OutOfGas) => {
            charge(ctx, limit, "Sub-Message OutOfGas panic")?;
            Err(errors::out_of_gas("SubMsg hit gas limit").into())
        }
        Some(Unwind::Panic(log)) => {
            charge(ctx, spent, "From limited Sub-Message")?;
            Err(sdk::error::go_panic(log).into())
        }
    }
}

/// `ConvertWasmCoinToSdkCoin`.
fn coin(coin: &cosmwasm_std::Coin) -> Result<Coin> {
    if !sdk::coins::is_valid_denom(&coin.denom) {
        return Err(sdk::error::internal(format!("invalid denom: {}", coin.denom)).into());
    }
    let coin = celestia_proto::cosmos::base::v1beta1::Coin {
        denom: coin.denom.clone(),
        amount: coin.amount.to_string(),
    };
    Ok(Coin::from_proto(&coin)?)
}

/// `ConvertWasmCoinsToSdkCoins`.
fn coins(amounts: &[cosmwasm_std::Coin]) -> Result<Coins> {
    let mut sum = Coins::new();
    for amount in amounts {
        sum = sum.add(&Coins(vec![coin(amount)?]))?;
    }
    Ok(sum)
}

/// `RawContractMessage.ValidateBasic`: valid JSON, in which no object has a
/// key twice.
pub(super) fn check_json(json: &[u8]) -> sdk::Result<()> {
    const TWICE: &str = "duplicate object key";

    struct NoKeyTwice;

    impl<'de> Deserialize<'de> for NoKeyTwice {
        fn deserialize<D: Deserializer<'de>>(from: D) -> core::result::Result<Self, D::Error> {
            from.deserialize_any(Self)
        }
    }

    impl<'de> Visitor<'de> for NoKeyTwice {
        type Value = Self;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("JSON")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> core::result::Result<Self, A::Error> {
            let mut keys = HashSet::new();
            while let Some(key) = map.next_key::<String>()? {
                if !keys.insert(key) {
                    return Err(serde::de::Error::custom(TWICE));
                }
                map.next_value::<Self>()?;
            }
            Ok(self)
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> core::result::Result<Self, A::Error> {
            while seq.next_element::<Self>()?.is_some() {}
            Ok(self)
        }

        fn visit_unit<E>(self) -> core::result::Result<Self, E> {
            Ok(self)
        }

        fn visit_bool<E>(self, _: bool) -> core::result::Result<Self, E> {
            Ok(self)
        }

        fn visit_i64<E>(self, _: i64) -> core::result::Result<Self, E> {
            Ok(self)
        }

        fn visit_u64<E>(self, _: u64) -> core::result::Result<Self, E> {
            Ok(self)
        }

        fn visit_f64<E>(self, _: f64) -> core::result::Result<Self, E> {
            Ok(self)
        }

        fn visit_str<E>(self, _: &str) -> core::result::Result<Self, E> {
            Ok(self)
        }
    }

    let Err(error) = serde_json::from_slice::<NoKeyTwice>(json) else {
        return Ok(());
    };
    let log = error.to_string();
    if log.contains("recursion limit") || log.contains("number out of range") {
        // Go does not have these limits.
        return Err(unsupported(&format!("a contract message ({log})")));
    }
    Err(wasm_error(14, &log))
}
