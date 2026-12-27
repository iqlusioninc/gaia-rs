//! x/wasm (wasmd v0.60): runs `CosmWasm` contracts.
//!
//! Contracts can be stored, instantiated, executed and migrated, and their
//! messages, replies and queries are handled. All of x/wasm's messages are
//! implemented, but not the messages and queries of contracts that
//! [`messages`] and [`query`] do not know.

mod administer;
mod authz;
mod bank;
mod channels;
mod distribution;
mod grpc;
mod gzip;
mod json;
pub(crate) mod light_client;
mod manage;
pub(crate) mod messages;
mod old_proposals;
pub(crate) mod packets;
mod ports;
pub(crate) mod queries;
pub(crate) mod query;
pub(crate) mod request;
mod response;
mod staking;
mod verification;
mod vm;

use celestia_core_proto::abci::Event;
use celestia_proto::Any;
use celestia_proto::cosmos::base::v1beta1::Coin;
use cosmwasm_std::Binary;
use kvstore::GasMeter;
use prost::Message;
use sdk::coins::Coins;
use sdk::error::sdk as errors;
use sdk::{Context, SdkError};
use serde::Serialize;

pub(crate) use self::authz::{exec, grant};
use self::json::check_json;
use self::manage::{AccessConfig, Position};
pub(crate) use self::manage::{is_wasm_message, validate};
pub(crate) use self::old_proposals::read as read_old_proposal;
use self::response::{Attribute, Response};
pub(crate) use self::vm::Contracts;
use self::vm::{ContractInstance, Host, Keys, Owner};
use crate::go_json;
use crate::router::Router;

const STORE: &str = "wasm";
/// The VM's gas for one unit of the SDK's (`DefaultGasMultiplier`).
const GAS_MULTIPLIER: u64 = 140_000;
/// `DefaultInstanceCost`.
const INSTANCE_COST: u64 = 60_000;
/// What storing a byte of code costs in the VM.
const COMPILE_COST: u64 = 3 * GAS_MULTIPLIER;
/// `DefaultInstanceCostDiscount`, for pinned codes and replies. Gaia does not
/// give it to a transaction's later calls of a contract.
const PINNED_INSTANCE_COST: u64 = 2_000;
const MAX_CALL_DEPTH: u32 = 100;
/// What a call from a contract may take of the stack, in bytes, and by how much
/// the stack grows if there is less.
const STACK_LEFT: usize = 1 << 20;
const STACK_ADDED: usize = 16 << 20;
/// `ReplyPayloadMaxBytes`.
const MAX_PAYLOAD: usize = 128 * 1024;
/// Where Go reports that a contract used all gas and no more.
pub(crate) const AT_THE_LIMIT: &str = "Wasm engine function execution";

/// Names x/wasm's types.
macro_rules! name {
    ($($message:ident),* $(,)?) => {
        $(impl prost::Name for $message {
            const PACKAGE: &'static str = "cosmwasm.wasm.v1";
            const NAME: &'static str = stringify!($message);
        })*
    };
}
use name;

/// Executes a contract.
#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgExecuteContract {
    #[prost(string, tag = "1")]
    pub(crate) sender: String,
    #[prost(string, tag = "2")]
    pub(crate) contract: String,
    #[prost(bytes = "vec", tag = "3")]
    pub(crate) msg: Vec<u8>,
    #[prost(message, repeated, tag = "5")]
    pub(crate) funds: Vec<Coin>,
}

impl MsgExecuteContract {
    /// `ValidateBasic`.
    pub(crate) fn validate(&self) -> sdk::Result<()> {
        parse_address(&self.sender, "sender")?;
        parse_address(&self.contract, "contract")?;
        sdk::coins::raw_coins_validate(&self.funds)?
            .map_err(|e| sdk::error::internal(format!("funds: {e}")))?;
        check_json(&self.msg).map_err(|e| e.wrap("payload msg"))
    }
}

#[derive(Clone, PartialEq, Message)]
struct MsgExecuteContractResponse {
    #[prost(bytes = "vec", tag = "1")]
    data: Vec<u8>,
}

name!(MsgExecuteContract, MsgExecuteContractResponse);

#[derive(Clone, PartialEq, Message)]
struct ContractInfo {
    #[prost(uint64, tag = "1")]
    code_id: u64,
    #[prost(string, tag = "2")]
    creator: String,
    #[prost(string, tag = "3")]
    admin: String,
    #[prost(string, tag = "4")]
    label: String,
    #[prost(message, optional, tag = "5")]
    created: Option<Position>,
    #[prost(string, tag = "6")]
    ibc_port_id: String,
    #[prost(message, optional, tag = "7")]
    extension: Option<Any>,
}

#[derive(Clone, PartialEq, Message)]
struct CodeInfo {
    #[prost(bytes = "vec", tag = "1")]
    code_hash: Vec<u8>,
    #[prost(string, tag = "2")]
    creator: String,
    #[prost(message, optional, tag = "5")]
    instantiate_config: Option<AccessConfig>,
}

/// An error, with how much of it Go tells a calling contract.
#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) error: SdkError,
    kind: FailureKind,
}

#[derive(Debug)]
enum FailureKind {
    /// Only the code.
    Redacted,
    /// `DeterministicError`: its text.
    Deterministic,
    /// `WasmVMErrorable`: redacted, but not for a query.
    System(cosmwasm_std::SystemError),
}

pub(crate) type Result<T> = core::result::Result<T, Failure>;

impl From<SdkError> for Failure {
    fn from(error: SdkError) -> Self {
        Self {
            error,
            kind: FailureKind::Redacted,
        }
    }
}

impl Failure {
    fn deterministic(error: SdkError) -> Self {
        Self {
            error,
            kind: FailureKind::Deterministic,
        }
    }

    /// `errorsmod.Wrap`, after which Go no longer sees what was wrapped.
    fn wrap(self, context: &str) -> Self {
        self.error.wrap(context).into()
    }

    /// `redactError`.
    pub(crate) fn into_text(self) -> String {
        match self.kind {
            FailureKind::Deterministic => self.error.log,
            FailureKind::Redacted | FailureKind::System(_) => format!(
                "codespace: {}, code: {}",
                self.error.codespace, self.error.code
            ),
        }
    }
}

/// An error of x/wasm's own.
fn wasm_error(code: u32, log: &str) -> SdkError {
    let description = match code {
        2 => "create wasm contract failed",
        3 => "contract account already exists",
        4 => "instantiate wasm contract failed",
        5 => "execute wasm contract failed",
        9 => "query wasm contract failed",
        10 => "invalid CosmosMsg from the contract",
        11 => "migrate wasm contract failed",
        12 => "empty",
        13 => "exceeds limit",
        14 => "invalid",
        15 => "duplicate",
        17 => "unsupported for this contract",
        20 => "unknown message from the contract",
        21 => "invalid event",
        22 => "no such contract",
        27 => "max query stack size exceeded",
        28 => "no such code",
        29 => "wasmvm error",
        30 => "max call depth exceeded",
        _ => "x/wasm",
    };
    let log = if log.is_empty() {
        description.to_owned()
    } else {
        format!("{log}: {description}")
    };
    SdkError::new("wasm", code, log)
}

/// `ErrExecuteFailed`.
pub(crate) fn execute_failed(log: &str) -> SdkError {
    wasm_error(5, log)
}

/// Like Go's `json.Marshal`, which also escapes what is special in HTML.
pub(crate) fn go_json(value: &impl Serialize) -> Result<Vec<u8>> {
    let json = serde_json::to_string(value).map_err(|e| errors::json_marshal(e.to_string()))?;
    Ok(escape_html(&json).into_bytes())
}

fn escape_html(json: &str) -> String {
    let mut escaped = String::with_capacity(json.len());
    for c in json.chars() {
        match c {
            // Only strings can contain these.
            '<' | '>' | '&' | '\u{2028}' | '\u{2029}' => {
                escaped.push_str(&format!("\\u{:04x}", u32::from(c)));
            }
            _ => escaped.push(c),
        }
    }
    escaped
}

/// The time of the block. It is far below 0 in a state that was just restored,
/// which has none.
fn nanoseconds(ctx: &Context<'_>) -> i128 {
    let time = &ctx.header.time;
    i128::from(time.seconds) * 1_000_000_000 + i128::from(time.nanos)
}

/// `Env`, in Go's order.
#[derive(Serialize)]
struct Env {
    block: Block,
    transaction: Option<Transaction>,
    contract: Contract,
}

impl Env {
    fn new(ctx: &Context<'_>, tx_index: Option<u32>, address: String) -> Self {
        Self {
            block: Block {
                height: ctx.height(),
                time: nanoseconds(ctx).to_string(),
                chain_id: ctx.header.chain_id.clone(),
            },
            transaction: tx_index.map(|index| Transaction { index }),
            contract: Contract { address },
        }
    }
}

#[derive(Serialize)]
struct Block {
    height: i64,
    time: String,
    chain_id: String,
}

#[derive(Serialize)]
struct Transaction {
    index: u32,
}

#[derive(Serialize)]
struct Contract {
    address: String,
}

#[derive(Serialize)]
struct MessageInfo<'a> {
    sender: &'a str,
    funds: Vec<JsonCoin>,
}

#[derive(Serialize)]
struct JsonCoin {
    denom: String,
    amount: String,
}

impl From<&sdk::coins::Coin> for JsonCoin {
    fn from(coin: &sdk::coins::Coin) -> Self {
        Self {
            denom: coin.denom.clone(),
            amount: coin.amount.to_string(),
        }
    }
}

/// `NewInfo`, as JSON.
fn message_info(sender: &str, funds: &Coins) -> Result<Vec<u8>> {
    go_json(&MessageInfo {
        sender,
        funds: funds.iter().map(JsonCoin::from).collect(),
    })
}

fn charge(ctx: &mut Context<'_>, gas: u64, reason: &'static str) -> sdk::Result<()> {
    ctx.gas
        .consume(gas, reason)
        .map_err(|_| errors::out_of_gas(reason))
}

/// Whether Go panicked, so that nothing else would run.
fn is_unwinding(ctx: &Context<'_>, failure: &Failure) -> bool {
    failure.error.is_panic() || ctx.gas.first_out_of_gas().is_some()
}

/// After running out of gas, makes `meter` what it is in Go when the panic is
/// recovered. Returns where the gas ran out and the gas consumed there.
pub(crate) fn settle_out_of_gas(meter: &mut GasMeter) -> (&'static str, u64) {
    let (location, used) = meter.first_out_of_gas().unwrap_or_default();
    meter.rewind_to_first_out_of_gas();
    if location != AT_THE_LIMIT {
        return (location, used);
    }
    // Go panics without consuming the unit that was over the limit.
    let used = used - 1;
    let mut settled = GasMeter::new(used);
    // It is within the limit, so this cannot fail.
    let _ = settled.consume(used, location);
    *meter = settled;
    (location, used)
}

/// `runtimeGasForContract`.
fn vm_gas_left(ctx: &Context<'_>) -> u64 {
    // The gas limit of a transaction is far below what overflows here.
    ctx.gas
        .remaining()
        .map_or(u64::MAX, |gas| gas.saturating_mul(GAS_MULTIPLIER))
}

/// `consumeRuntimeGas`.
fn consume_vm_gas(ctx: &mut Context<'_>, used: u64) -> sdk::Result<()> {
    const REASON: &str = "wasm contract";
    let mut gas = used / GAS_MULTIPLIER;
    if ctx.gas.first_out_of_gas().is_some()
        && let Some(limit) = ctx.gas.limit()
    {
        // The contract ran out of gas in a callback. Go recovered from that,
        // and only this stops the transaction.
        gas = gas.saturating_add(ctx.gas.consumed());
        ctx.gas = GasMeter::new(limit);
    }
    charge(ctx, gas, REASON)?;
    if ctx.gas.is_out_of_gas() {
        charge(ctx, 1, AT_THE_LIMIT)?;
    }
    Ok(())
}

fn code_key(prefix: u8, code_id: u64) -> Vec<u8> {
    [&[prefix][..], &code_id.to_be_bytes()].concat()
}

/// `GetContractStorePrefix`.
fn storage_prefix(contract: &[u8]) -> Vec<u8> {
    [&[3], contract].concat()
}

fn find_contract(ctx: &mut Context<'_>, contract: &[u8]) -> Result<Option<ContractInfo>> {
    let info = ctx.get(STORE, &[&[2], contract].concat())?;
    info.as_deref().map(decode_stored).transpose()
}

fn get_contract(ctx: &mut Context<'_>, contract: &[u8]) -> Result<ContractInfo> {
    let Some(info) = find_contract(ctx, contract)? else {
        return Err(no_contract(x_auth::bech32(contract)?));
    };
    Ok(info)
}

fn no_contract(addr: String) -> Failure {
    Failure {
        error: wasm_error(22, &format!("address {addr}")),
        kind: FailureKind::System(cosmwasm_std::SystemError::NoSuchContract { addr }),
    }
}

fn get_code(ctx: &mut Context<'_>, code_id: u64) -> Result<CodeInfo> {
    let Some(info) = ctx.get(STORE, &code_key(1, code_id))? else {
        return Err(Failure {
            error: wasm_error(28, &format!("code id {code_id}")),
            kind: FailureKind::System(cosmwasm_std::SystemError::NoSuchCode { code_id }),
        });
    };
    decode_stored(&info)
}

fn decode_stored<M: Message + Default>(stored: &[u8]) -> Result<M> {
    M::decode(stored).map_err(|e| sdk::error::go_panic(e.to_string()).into())
}

fn is_pinned(ctx: &mut Context<'_>, code_id: u64) -> sdk::Result<bool> {
    ctx.has(STORE, &code_key(7, code_id))
}

/// `SetupContractCost`, for a call that is not a reply.
fn setup_cost(ctx: &mut Context<'_>, code_id: u64) -> sdk::Result<u64> {
    Ok(if is_pinned(ctx, code_id)? {
        PINNED_INSTANCE_COST
    } else {
        INSTANCE_COST
    })
}

/// `eventAttributeCosts`. `free` is what is left of the bytes that cost
/// nothing.
fn attribute_costs(attributes: &[Attribute], free: &mut u64) -> u64 {
    let bytes: usize = attributes.iter().map(|a| a.key.len() + a.value.len()).sum();
    let bytes = bytes as u64;
    let paid = bytes.saturating_sub(*free);
    *free = free.saturating_sub(bytes);
    paid + 10 * attributes.len() as u64
}

/// `EventCosts`.
fn event_costs(attributes: &[Attribute], events: &[response::Event]) -> u64 {
    let mut free = 100;
    let mut gas = attribute_costs(attributes, &mut free);
    for event in events {
        gas += 20 + event.kind.len() as u64 + attribute_costs(&event.attributes, &mut free);
    }
    gas
}

/// `contractSDKEventAttributes`.
fn contract_event(kind: &str, contract: &str, attributes: &[Attribute]) -> Result<Event> {
    let mut all = vec![("_contract_address", contract)];
    for Attribute { key, value } in attributes {
        let key = key.trim();
        if key.is_empty() {
            let log = format!("Empty attribute key. Value: {value}");
            return Err(wasm_error(21, &log).into());
        }
        if key.starts_with('_') {
            let log = format!("Attribute key starts with reserved prefix _: '{key}'");
            return Err(wasm_error(21, &log).into());
        }
        all.push((key, value.trim()));
    }
    Ok(sdk::event::event(kind, all))
}

/// `BankCoinTransferrer.TransferCoins`.
fn transfer_coins(ctx: &mut Context<'_>, from: &[u8], to: &[u8], amount: &Coins) -> Result<()> {
    x_bank::msgs::is_send_enabled_coins(ctx, amount)?;
    if x_bank::is_blocked(to) {
        let to = x_auth::bech32(to)?;
        return Err(errors::unauthorized(format!("{to} is not allowed to receive funds")).into());
    }
    let before = ctx.events.take();
    x_bank::send_coins(ctx, from, to, amount)?;
    let mut events = ctx.events.take();
    events.retain(|event| event.r#type != "message");
    ctx.events.emit_all(before);
    ctx.events.emit_all(events);
    Ok(())
}

fn parse_address(text: &str, field: &str) -> sdk::Result<Vec<u8>> {
    sdk::address::acc_from_bech32(text).map_err(|e| e.wrap(field))
}

impl Router<'_> {
    /// The message server's `ExecuteContract`.
    pub(crate) fn execute_contract(
        self,
        ctx: &mut Context<'_>,
        msg: &MsgExecuteContract,
    ) -> Result<Any> {
        msg.validate()?;
        let sender = parse_address(&msg.sender, "sender")?;
        let contract = parse_address(&msg.contract, "contract")?;
        let funds = Coins::from_proto(&msg.funds)?;

        let (info, code) = instance(ctx, &contract)?;
        let cost = setup_cost(ctx, info.code_id)?;
        charge(ctx, cost, "Loading CosmWasm module: execute")?;
        if !funds.is_empty() {
            transfer_coins(ctx, &sender, &contract, &funds)?;
        }
        let env = self.env(ctx, &contract)?;
        let message_info = message_info(&x_auth::bech32(&sender)?, &funds)?;
        let response = self.call(ctx, &contract, &code, 5, |vm| {
            cosmwasm_vm::call_execute_raw(vm, &env, &message_info, &msg.msg)
        })?;
        let address = x_auth::bech32(&contract)?;
        ctx.events.emit(contract_event("execute", &address, &[])?);
        let data = self.handle_response(ctx, &contract, &info.ibc_port_id, response)?;
        Ok(Any::pack(&MsgExecuteContractResponse {
            data: data.unwrap_or_default().to_vec(),
        }))
    }

    /// `Keeper.reply`.
    fn reply(
        self,
        ctx: &mut Context<'_>,
        contract: &[u8],
        reply: &messages::Reply,
    ) -> Result<Option<Binary>> {
        let (info, code) = instance(ctx, contract)?;
        charge(ctx, reply.cost(), "Loading CosmWasm module: reply")?;
        let env = self.env(ctx, contract)?;
        let reply = go_json(reply)?;
        let response = self.call(ctx, contract, &code, 5, |vm| {
            cosmwasm_vm::call_reply_raw(vm, &env, &reply)
        })?;
        let address = x_auth::bech32(contract)?;
        ctx.events.emit(contract_event("reply", &address, &[])?);
        self.handle_response(ctx, contract, &info.ibc_port_id, response)
            .map_err(|e| {
                if is_unwinding(ctx, &e) {
                    e
                } else {
                    e.wrap("dispatch")
                }
            })
    }

    /// `NewEnv`.
    fn env(self, ctx: &Context<'_>, contract: &[u8]) -> Result<Vec<u8>> {
        if nanoseconds(ctx) < 1 {
            let log = "Block (unix) time must never be empty or negative ";
            return Err(sdk::error::go_panic(log).into());
        }
        go_json(&Env::new(ctx, self.tx_index, x_auth::bech32(contract)?))
    }

    /// Runs a contract, and charges its gas and that of reading its result.
    /// The inner error is wasmvm's.
    fn run<R>(
        self,
        ctx: &mut Context<'_>,
        contract: &[u8],
        code: &CodeInfo,
        entry: impl FnOnce(&mut ContractInstance) -> cosmwasm_vm::VmResult<Vec<u8>> + Send,
        read: impl FnOnce(&[u8]) -> go_json::Result<R>,
    ) -> Result<core::result::Result<R, String>> {
        let gas_limit = vm_gas_left(ctx);
        let host = Host::new(
            ctx,
            Owner::Wasmd(self, contract),
            Keys::Prefixed(storage_prefix(contract)),
        );
        Ok(host.run(&code.code_hash, gas_limit, entry, read)?)
    }

    /// [`Self::run`], for an entry point that returns a response. `failed` is
    /// the code of the contract's own errors.
    fn call(
        self,
        ctx: &mut Context<'_>,
        contract: &[u8],
        code: &CodeInfo,
        failed: u32,
        entry: impl FnOnce(&mut ContractInstance) -> cosmwasm_vm::VmResult<Vec<u8>> + Send,
    ) -> Result<Response> {
        let response = self.call_leniently(ctx, contract, code, failed, entry)?;
        Ok(response.ok_or_else(no_response)?)
    }

    /// The same if there may be neither a response nor an error.
    fn call_leniently(
        self,
        ctx: &mut Context<'_>,
        contract: &[u8],
        code: &CodeInfo,
        failed: u32,
        entry: impl FnOnce(&mut ContractInstance) -> cosmwasm_vm::VmResult<Vec<u8>> + Send,
    ) -> Result<Option<Response>> {
        self.run(ctx, contract, code, entry, response::read)?
            .map_err(|e| wasm_error(29, &e))?
            .map_err(|error| Failure::deterministic(wasm_error(failed, &error)))
    }

    /// `handleContractResponse`. `port` is the contract's, if it has one.
    fn handle_response(
        self,
        ctx: &mut Context<'_>,
        contract: &[u8],
        port: &str,
        response: Response,
    ) -> Result<Option<Binary>> {
        let address = x_auth::bech32(contract)?;
        let cost = event_costs(&response.attributes.0, &response.events.0);
        charge(ctx, cost, "Custom contract event attributes")?;
        if !response.attributes.0.is_empty() {
            ctx.events
                .emit(contract_event("wasm", &address, &response.attributes.0)?);
        }
        let mut events = vec![];
        for event in &response.events.0 {
            let kind = event.kind.trim();
            if kind.len() <= 2 {
                let log = format!("Event type too short: '{kind}'");
                return Err(wasm_error(21, &log).into());
            }
            let kind = format!("wasm-{kind}");
            events.push(contract_event(&kind, &address, &event.attributes)?);
        }
        ctx.events.emit_all(events);

        if self.call_depth >= MAX_CALL_DEPTH {
            return Err(wasm_error(30, "").into());
        }
        let router = Router {
            call_depth: self.call_depth + 1,
            ..self
        };
        // As many calls as may wait for each other need more than a thread's
        // usual stack. In Go it grows by itself.
        let data = stacker::maybe_grow(STACK_LEFT, STACK_ADDED, || {
            router.dispatch_submessages(ctx, contract, port, response.messages.0)
        })?;
        Ok(data.or(response.data.0))
    }
}

fn no_response() -> SdkError {
    wasm_error(29, "internal wasmvm error: nil ok response")
}

/// `contractInstance`.
fn instance(ctx: &mut Context<'_>, contract: &[u8]) -> Result<(ContractInfo, CodeInfo)> {
    let info = get_contract(ctx, contract)?;
    let code = get_code(ctx, info.code_id)?;
    Ok((info, code))
}

#[cfg(test)]
pub(crate) mod tests;
