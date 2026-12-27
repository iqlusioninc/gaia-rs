//! The responses of contracts, as wasmvm reads them.

use serde_json::Value;

use super::MAX_PAYLOAD;
use crate::go_json::{self, Bytes, Fail, Go, List, QuotedU64, Raw, Struct, Type, read_as, structs};

/// wasmvm's `ContractResult` and similar ones.
pub(super) type ContractResult<R> = Result<Option<R>, String>;

/// `DeserializeResponse`, without its gas.
pub(super) fn read<R: Go + Messages>(json: &[u8]) -> go_json::Result<ContractResult<R>> {
    let result: Outcome<R> = read_as(json)?;
    let messages = result.ok.as_ref().and_then(Messages::messages);
    let length = |message: &SubMsg| message.payload.0.as_ref().map_or(0, |p| p.len());
    let lengths = messages.into_iter().flat_map(|list| &list.0).map(length);
    if let Some((i, length)) = lengths
        .enumerate()
        .find(|(_, length)| *length > MAX_PAYLOAD)
    {
        let log = format!(
            "reply contains submessage at index {i} with payload larger than {MAX_PAYLOAD} bytes: \
             {length} bytes"
        );
        return Err(Fail::Error(log.into()));
    }
    Ok(if result.error.is_empty() {
        Ok(result.ok)
    } else {
        Err(result.error)
    })
}

#[derive(serde::Deserialize)]
#[serde(bound = "R: Go + Messages")]
struct Outcome<R: Go + Messages> {
    ok: Option<R>,
    error: String,
}

impl<R: Go + Messages> Go for Outcome<R> {
    const TYPE: Type = Type::Struct(&Struct {
        name: R::RESULT,
        fields: &[("ok", Option::<R>::TYPE), ("error", Type::String)],
    });
}

pub(super) trait Messages {
    /// Go's type of a result with this response.
    const RESULT: &'static str;

    fn messages(&self) -> Option<&List<SubMsg>>;
}

impl Messages for ChannelOpenResponse {
    const RESULT: &'static str = "types.IBCChannelOpenResult";

    fn messages(&self) -> Option<&List<SubMsg>> {
        None
    }
}

impl Messages for Response {
    const RESULT: &'static str = "types.ContractResult";

    fn messages(&self) -> Option<&List<SubMsg>> {
        Some(&self.messages)
    }
}

impl Messages for ReceiveResponse {
    const RESULT: &'static str = "types.IBCReceiveResult";

    fn messages(&self) -> Option<&List<SubMsg>> {
        Some(&self.messages)
    }
}

impl Messages for BasicResponse {
    const RESULT: &'static str = "types.IBCBasicResult";

    fn messages(&self) -> Option<&List<SubMsg>> {
        Some(&self.messages)
    }
}

impl From<BasicResponse> for Response {
    fn from(response: BasicResponse) -> Self {
        Self {
            messages: response.messages,
            data: Bytes(None),
            attributes: response.attributes,
            events: response.events,
        }
    }
}

impl From<ReceiveResponse> for Response {
    fn from(response: ReceiveResponse) -> Self {
        Self {
            messages: response.messages,
            data: response.acknowledgement,
            attributes: response.attributes,
            events: response.events,
        }
    }
}

macro_rules! one_of {
    ($(#[$meta:meta] $name:ident = $go:literal { $($text:literal: $variant:ident,)* })*) => {
        $(
            #[$meta]
            #[derive(Clone, Copy, PartialEq, serde::Deserialize)]
            pub(crate) enum $name {
                #[serde(rename = "")]
                Unset,
                $(#[serde(rename = $text)] $variant,)*
            }

            impl Go for $name {
                const TYPE: Type = Type::OneOf($go, &[$($text),*]);
            }
        )*
    };
}

one_of! {
    /// When a contract gets a reply.
    ReplyOn = "reply_on value" {
        "always": Always,
        "success": Success,
        "error": Error,
        "never": Never,
    }
    /// A vote.
    VoteOption = "vote option" {
        "yes": Yes,
        "no": No,
        "abstain": Abstain,
        "no_with_veto": NoWithVeto,
    }
}

structs! {
    Response = "types.Response" {
        messages: List<SubMsg>,
        data: Bytes,
        attributes: List<Attribute>,
        events: List<Event>,
    }
    ReceiveResponse = "types.IBCReceiveResponse" {
        acknowledgement: Bytes,
        messages: List<SubMsg>,
        attributes: List<Attribute>,
        events: List<Event>,
    }
    BasicResponse = "types.IBCBasicResponse" {
        messages: List<SubMsg>,
        attributes: List<Attribute>,
        events: List<Event>,
    }
    ChannelOpenResponse = "types.IBC3ChannelOpenResponse" {
        version: String,
    }
    Event = "types.Event" {
        kind = "type": String,
        attributes: Vec<Attribute>,
    }
    #[derive(Clone)]
    Attribute = "types.EventAttribute" {
        key: String,
        value: String,
    }
    SubMsg = "types.SubMsg" {
        id: u64,
        msg: CosmosMsg,
        payload: Bytes,
        gas_limit: Option<u64>,
        reply_on: ReplyOn,
    }
    CosmosMsg = "types.InternalCosmosMsg" checked by check_message {
        bank: Option<BankMsg>,
        custom: Raw,
        distribution: Option<DistributionMsg>,
        gov: Option<GovMsg>,
        ibc: Option<IbcMsg>,
        staking: Option<StakingMsg>,
        any: Option<AnyMsg>,
        wasm: Option<WasmMsg>,
        #[expect(dead_code, reason = "this is an older name of `any`")]
        stargate: Option<AnyMsg>,
    }
    Coin = "types.Coin" {
        denom: String,
        amount: String,
    }
    BankMsg = "types.BankMsg" {
        send: Option<SendMsg>,
        burn: Option<BurnMsg>,
    }
    SendMsg = "types.SendMsg" {
        to_address: String,
        amount: Vec<Coin>,
    }
    BurnMsg = "types.BurnMsg" {
        amount: Vec<Coin>,
    }
    IbcMsg = "types.IBCMsg" {
        transfer: Option<TransferMsg>,
        send_packet: Option<SendPacketMsg>,
        write_acknowledgement: Option<WriteAcknowledgementMsg>,
        close_channel: Option<CloseChannelMsg>,
        #[expect(dead_code, reason = "wasmd reads it, but does not support it")]
        pay_packet_fee: Option<PayPacketFeeMsg>,
        #[expect(dead_code, reason = "the same")]
        pay_packet_fee_async: Option<PayPacketFeeAsyncMsg>,
    }
    TransferMsg = "types.TransferMsg" {
        channel_id: String,
        to_address: String,
        amount: Coin,
        timeout: Timeout,
        memo: String,
    }
    SendPacketMsg = "types.SendPacketMsg" {
        channel_id: String,
        data: Bytes,
        timeout: Timeout,
    }
    Timeout = "types.IBCTimeout" {
        block: Option<TimeoutBlock>,
        timestamp: QuotedU64,
    }
    TimeoutBlock = "types.IBCTimeoutBlock" {
        revision: u64,
        height: u64,
    }
    WriteAcknowledgementMsg = "types.WriteAcknowledgementMsg" {
        ack: Acknowledged,
        channel_id: String,
        packet_sequence: u64,
    }
    Acknowledged = "types.IBCAcknowledgement" {
        data: Bytes,
    }
    CloseChannelMsg = "types.CloseChannelMsg" {
        channel_id: String,
    }
    #[expect(dead_code, reason = "wasmd reads it, but does not support it")]
    PayPacketFeeMsg = "types.PayPacketFeeMsg" {
        channel_id: String,
        fee: Fee,
        port_id: String,
        relayers: Vec<String>,
    }
    #[expect(dead_code, reason = "wasmd reads it, but does not support it")]
    PayPacketFeeAsyncMsg = "types.PayPacketFeeAsyncMsg" {
        channel_id: String,
        fee: Fee,
        port_id: String,
        relayers: Vec<String>,
        sequence: u64,
    }
    #[expect(dead_code, reason = "wasmd reads it, but does not support it")]
    Fee = "types.IBCFee" {
        ack_fee: Vec<Coin>,
        receive_fee: Vec<Coin>,
        timeout_fee: Vec<Coin>,
    }
    GovMsg = "types.GovMsg" {
        vote: Option<VoteMsg>,
        vote_weighted: Option<VoteWeightedMsg>,
    }
    VoteMsg = "types.InternalVoteMsg" checked by check_vote {
        proposal_id: u64,
        option: Option<VoteOption>,
        #[expect(dead_code, reason = "this is an older name of `option`")]
        vote: Option<VoteOption>,
    }
    VoteWeightedMsg = "types.VoteWeightedMsg" {
        proposal_id: u64,
        options: List<WeightedVoteOption>,
    }
    WeightedVoteOption = "types.WeightedVoteOption" {
        option: VoteOption,
        weight: String,
    }
    StakingMsg = "types.StakingMsg" {
        delegate: Option<DelegateMsg>,
        undelegate: Option<UndelegateMsg>,
        redelegate: Option<RedelegateMsg>,
    }
    DelegateMsg = "types.DelegateMsg" {
        validator: String,
        amount: Coin,
    }
    UndelegateMsg = "types.UndelegateMsg" {
        validator: String,
        amount: Coin,
    }
    RedelegateMsg = "types.RedelegateMsg" {
        src_validator: String,
        dst_validator: String,
        amount: Coin,
    }
    DistributionMsg = "types.DistributionMsg" {
        set_withdraw_address: Option<SetWithdrawAddressMsg>,
        withdraw_delegator_reward: Option<WithdrawDelegatorRewardMsg>,
        fund_community_pool: Option<FundCommunityPoolMsg>,
    }
    FundCommunityPoolMsg = "types.FundCommunityPoolMsg" {
        amount: Vec<Coin>,
    }
    SetWithdrawAddressMsg = "types.SetWithdrawAddressMsg" {
        address: String,
    }
    WithdrawDelegatorRewardMsg = "types.WithdrawDelegatorRewardMsg" {
        validator: String,
    }
    AnyMsg = "types.AnyMsg" {
        type_url: String,
        value: Bytes,
    }
    WasmMsg = "types.WasmMsg" {
        execute: Option<ExecuteMsg>,
        instantiate: Option<InstantiateMsg>,
        instantiate2: Option<Instantiate2Msg>,
        migrate: Option<MigrateMsg>,
        update_admin: Option<UpdateAdminMsg>,
        clear_admin: Option<ClearAdminMsg>,
    }
    ExecuteMsg = "types.ExecuteMsg" {
        contract_addr: String,
        msg: Bytes,
        funds: Vec<Coin>,
    }
    InstantiateMsg = "types.InstantiateMsg" {
        code_id: u64,
        msg: Bytes,
        funds: Vec<Coin>,
        label: String,
        admin: String,
    }
    Instantiate2Msg = "types.Instantiate2Msg" {
        code_id: u64,
        msg: Bytes,
        funds: Vec<Coin>,
        label: String,
        admin: String,
        salt: Bytes,
    }
    MigrateMsg = "types.MigrateMsg" {
        contract_addr: String,
        new_code_id: u64,
        msg: Bytes,
    }
    UpdateAdminMsg = "types.UpdateAdminMsg" {
        contract_addr: String,
        admin: String,
    }
    ClearAdminMsg = "types.ClearAdminMsg" {
        contract_addr: String,
    }
}

/// Takes the older name if the newer one is not there. Fails if both are.
fn rename(value: &mut Value, name: &str, old: &str, new: &str) -> go_json::Result<()> {
    if value[old].is_null() {
        return Ok(());
    }
    if !value[new].is_null() {
        let log = format!("invalid {name}: both '{new}' and '{old}' fields are set");
        return Err(Fail::Error(log.into()));
    }
    value[new] = value[old].take();
    Ok(())
}

/// `CosmosMsg.UnmarshalJSON`
fn check_message(message: &mut Value) -> go_json::Result<()> {
    rename(message, "CosmosMsg", "stargate", "any")
}

/// `VoteMsg.UnmarshalJSON`
fn check_vote(vote: &mut Value) -> go_json::Result<()> {
    rename(vote, "VoteMsg", "vote", "option")?;
    if vote["option"].is_null() {
        let log = "runtime error: invalid memory address or nil pointer dereference";
        return Err(Fail::Panic(log));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn contracts_do_what_they_do_in_gaia() {
        let fixtures = include_str!("../../testdata/contract_responses.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }

    #[test]
    fn contracts_handle_packets_as_in_gaia() {
        let fixtures = include_str!("../../testdata/contract_packets.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }
}
