//! Transactions: baseapp's `runTx`, and Gaia's ante handler.

use celestia_core_proto::abci::{Event, EventAttribute, ExecTxResult};
use celestia_proto::Any;
use celestia_proto::cosmos::base::abci::v1beta1::TxMsgData;
use kvstore::GasMeter;
use kvstore::unwind::{self, Unwind};
use prost::Message;
use sdk::error::sdk as errors;
use sdk::router::MsgRouter;
use sdk::tx::Tx;
use sdk::{Context, Result, SdkError};
use x_ante::{Fail, StoreDeps, basic, setup, sigverify, txview};

use crate::router::Router;
use crate::{feemarket, unsupported};

/// Module accounts that Gaia and the shared modules disagree about: only one
/// of them stops transfers to these.
const DISPUTED_ACCOUNTS: [&str; 9] = [
    "wasm",
    "feemarket",
    "feemarket-fee-collector",
    "tokenfactory",
    "consumer_rewards_pool",
    "hyperlane",
    "warp",
    "forwarding",
    "fibre",
];

pub(crate) fn is_disputed(address: &[u8]) -> bool {
    let mut names = DISPUTED_ACCOUNTS.iter();
    names.any(|name| x_auth::module_address(name) == address)
}

/// The gas that a block's transactions may use.
#[derive(Debug)]
pub(crate) struct BlockGas {
    limit: Option<u64>,
    consumed: u64,
}

impl BlockGas {
    /// `max_gas` is a consensus parameter; no positive number is no limit.
    pub(crate) fn new(max_gas: i64) -> Self {
        Self {
            limit: u64::try_from(max_gas).ok().filter(|limit| *limit > 0),
            consumed: 0,
        }
    }

    fn is_out_of_gas(&self) -> bool {
        self.limit.is_some_and(|limit| self.consumed >= limit)
    }

    /// Whether the gas was within the limit.
    fn consume(&mut self, gas: u64) -> bool {
        self.consumed = self.consumed.saturating_add(gas);
        self.limit.is_none_or(|limit| self.consumed <= limit)
    }
}

/// Runs `f` until it returns, runs out of gas or panics (in Go). The `bool`
/// is whether it returned.
fn catch<T>(
    ctx: &mut Context<'_>,
    f: impl FnOnce(&mut Context<'_>) -> Result<T>,
) -> (Result<T>, bool) {
    match unwind::scope(|| f(ctx)) {
        (_, Some(Unwind::OutOfGas)) => {
            let (location, used) = ctx.gas.first_out_of_gas().unwrap_or_default();
            let wanted = ctx.gas.limit().unwrap_or(0);
            ctx.gas.rewind_to_first_out_of_gas();
            let error = errors::out_of_gas(format!(
                "out of gas in location: {location}; gasWanted: {wanted}, gasUsed: {used}"
            ));
            (Err(error), false)
        }
        (_, Some(Unwind::Panic(log))) => (
            Err(SdkError::new("undefined", x_ante::PANIC_CODE, log)),
            false,
        ),
        (result, None) => (result, true),
    }
}

/// `runTx` when executing a block.
pub(crate) fn run(ctx: &mut Context<'_>, tx: &[u8], block_gas: &mut BlockGas) -> ExecTxResult {
    if block_gas.is_out_of_gas() {
        return failure(
            &errors::out_of_gas("no block gas left to run tx"),
            0,
            0,
            vec![],
        );
    }
    ctx.gas = GasMeter::infinite();
    ctx.tx_bytes = tx.to_vec();
    ctx.events.take();
    let mut wanted = 0;
    let mut ante_events = vec![];
    let result = run_phases(ctx, tx, block_gas, &mut wanted, &mut ante_events);
    let used = ctx.gas.consumed();
    ctx.gas = GasMeter::infinite();
    ctx.tx_bytes.clear();
    ctx.events.take();
    match result {
        Ok((data, events)) => ExecTxResult {
            data,
            gas_wanted: wanted.cast_signed(),
            gas_used: used.cast_signed(),
            events: [ante_events, events].concat(),
            ..ExecTxResult::default()
        },
        Err(error) => failure(&error, wanted, used, ante_events),
    }
}

fn failure(error: &SdkError, wanted: u64, used: u64, events: Vec<Event>) -> ExecTxResult {
    ExecTxResult {
        code: error.code,
        codespace: error.codespace.to_owned(),
        log: error.log.clone(),
        gas_wanted: wanted.cast_signed(),
        gas_used: used.cast_signed(),
        events,
        ..ExecTxResult::default()
    }
}

/// Everything that consumes the transaction's gas. Block gas is consumed once,
/// also by a transaction that fails.
fn run_phases(
    ctx: &mut Context<'_>,
    tx: &[u8],
    block_gas: &mut BlockGas,
    wanted: &mut u64,
    ante_events: &mut Vec<Event>,
) -> Result<(Vec<u8>, Vec<Event>)> {
    let prepared = prepare(ctx, tx).and_then(|tx| {
        *wanted = run_ante(ctx, &tx, ante_events)?;
        Ok(tx)
    });
    let tx = match prepared {
        Ok(tx) => tx,
        Err((error, limit)) => {
            *wanted = limit;
            block_gas.consume(ctx.gas.consumed_to_limit());
            return Err(error);
        }
    };

    let depth = ctx.multistore().depth();
    let branch = ctx.branch();
    let (messages, returned) = catch(ctx, |ctx| run_messages(ctx, &tx));
    ctx.events.take();
    let result = if returned {
        // The post handler also runs after a message that failed.
        let (paid, _) = catch(ctx, |ctx| feemarket::pay_fee(ctx, &tx));
        match (messages, paid) {
            (Ok((data, mut events)), Ok(())) => {
                events.append(&mut ctx.events.take());
                Ok((data, events))
            }
            (Err(message), Err(post)) if !post.is_panic() && post.code != OUT_OF_GAS => {
                Err(message.wrap(format!("postHandler: {}", post.log)))
            }
            (_, Err(error)) | (Err(error), Ok(())) => Err(error),
        }
    } else {
        messages
    };
    let within_block = block_gas.consume(ctx.gas.consumed_to_limit());
    let result = if within_block || result.is_err() {
        result
    } else {
        Err(errors::out_of_gas(
            "out of gas in location: block gas meter",
        ))
    };
    if result.is_ok() {
        ctx.write(branch);
    } else {
        // Also what a handler that did not return left open.
        while ctx.multistore().depth() > depth {
            ctx.multistore().discard_branch();
        }
    }
    result
}

/// `ErrOutOfGas` in the codespace `sdk`.
const OUT_OF_GAS: u32 = 11;

/// Decodes a transaction and checks its messages.
fn prepare(ctx: &mut Context<'_>, tx: &[u8]) -> core::result::Result<Tx, (SdkError, u64)> {
    let no_gas = |error| (error, 0);
    // getContextForTx, with the infinite meter that a failure below reports.
    x_consensus::get_params(ctx).map_err(no_gas)?;
    for name in DISPUTED_ACCOUNTS {
        let address = x_auth::bech32(&x_auth::module_address(name)).map_err(no_gas)?;
        if tx
            .windows(address.len())
            .any(|part| part.eq_ignore_ascii_case(address.as_bytes()))
        {
            return Err(no_gas(unsupported(&format!(
                "a transaction that names {name}"
            ))));
        }
    }
    // The decoder knows Celestia's messages, not Gaia's, so an error may not
    // be the transaction's.
    let tx = txdecode::default_tx_decode(tx)
        .map_err(|e| no_gas(unsupported(&format!("a transaction ({})", e.log))))?;
    if tx.msgs().is_empty() {
        return Err(no_gas(errors::invalid_request(
            "must contain at least one message",
        )));
    }
    for msg in tx.msgs() {
        Router.validate_basic(msg).map_err(no_gas)?;
    }
    for msg in tx.msgs() {
        if !Router.has_handler(&msg.type_url) {
            return Err(no_gas(errors::unknown_request("no message handler found")));
        }
    }
    Ok(tx)
}

/// Runs the ante handler on a branch, and returns the gas limit. After an
/// error, `ctx.gas` is the meter that Go reports.
fn run_ante(
    ctx: &mut Context<'_>,
    tx: &Tx,
    events: &mut Vec<Event>,
) -> core::result::Result<u64, (SdkError, u64)> {
    let outer_gas = ctx.gas.clone();
    let branch = ctx.branch();
    let mut failed = None;
    let (result, returned) = catch(ctx, |ctx| {
        ante(ctx, tx).map_err(|fail| match fail {
            Fail::Panic(log) => sdk::error::go_panic(log),
            Fail::Err(error) => error,
            Fail::ZeroCtx(error) => {
                failed = Some(());
                error
            }
        })
    });
    match result {
        Ok(()) => {
            ctx.write(branch);
            *events = ctx.events.take();
            Ok(ctx.gas.limit().unwrap_or(u64::MAX))
        }
        Err(error) => {
            ctx.discard(branch);
            // A decorator that returns no context loses the meter. A panic
            // does as well, but SetUpContext recovers from running out of gas.
            let lost = failed.is_some() || (!returned && error.code != OUT_OF_GAS);
            if lost {
                ctx.gas = outer_gas;
            }
            let wanted = if returned || !lost {
                ctx.gas.limit().unwrap_or(u64::MAX)
            } else {
                0
            };
            Err((error, wanted))
        }
    }
}

/// `NewAnteHandler`, in order. Decorators that only act on simulations or in
/// the mempool are not here.
fn ante(ctx: &mut Context<'_>, tx: &Tx) -> x_ante::R<()> {
    let deps = &StoreDeps::new(None);
    setup::set_up_context(ctx, tx, false)?;
    count_tx(ctx)?;
    basic::extension_options(tx)?;
    basic::validate_basic(ctx, tx)?;
    basic::timeout_height(ctx, tx)?;
    basic::validate_memo(ctx, tx)?;
    let params = x_auth::get_params(ctx)?;
    let size_gas = params
        .tx_size_cost_per_byte
        .wrapping_mul(ctx.tx_bytes.len() as u64);
    ctx.gas
        .consume(size_gas, "txSize")
        .map_err(|_| errors::out_of_gas("txSize"))?;
    // GovVoteDecorator would come here; votes are not routed.
    sigverify::set_pub_key(ctx, tx, false, deps)?;
    sigverify::validate_sig_count(ctx, tx)?;
    if txview::pub_keys(tx)?
        .iter()
        .flatten()
        .any(|key| matches!(key, x_ante::pubkey::PubKey::Ed25519(_)))
    {
        return Err(unsupported("an ed25519 signature").into());
    }
    sigverify::sig_gas_consume(ctx, tx, false)?;
    sigverify::sig_verification(ctx, tx, false, deps)?;
    sigverify::increment_sequence(ctx, tx)?;
    Ok(feemarket::escrow_fee(ctx, tx)?)
}

/// wasmd's `CountTXDecorator`: numbers the transactions of a block.
fn count_tx(ctx: &mut Context<'_>) -> Result<()> {
    const STORE: &str = "wasm";
    const KEY: &[u8] = &[8];
    let height = ctx.height().to_be_bytes();
    let count = ctx
        .get(STORE, KEY)?
        .and_then(|value| {
            let count = value.strip_prefix(&height)?;
            Some(u32::from_be_bytes(count.try_into().ok()?))
        })
        .unwrap_or(0);
    let next = count.wrapping_add(1).to_be_bytes();
    ctx.set(STORE, KEY.to_vec(), [&height[..], &next].concat())
}

/// `runMsgs`: the response data and the events.
fn run_messages(ctx: &mut Context<'_>, tx: &Tx) -> Result<(Vec<u8>, Vec<Event>)> {
    let mut events = vec![];
    let mut responses = vec![];
    for (i, msg) in tx.gogo_msgs().iter().enumerate() {
        ctx.events.take();
        let response = Router
            .handle(ctx, msg)
            .map_err(|e| e.wrap(format!("failed to execute message; message index: {i}")))?;
        let from_handler = ctx.events.take();
        let index = attribute("msg_index", &i.to_string());
        for mut event in [message_event(msg, &from_handler)?]
            .into_iter()
            .chain(from_handler)
        {
            event.attributes.push(index.clone());
            events.push(event);
        }
        responses.push(response);
    }
    let data = TxMsgData {
        msg_responses: responses,
        ..TxMsgData::default()
    };
    Ok((data.encode_to_vec(), events))
}

/// `createEvents`.
fn message_event(msg: &Any, from_handler: &[Event]) -> Result<Event> {
    let mut attributes = vec![attribute("action", &msg.type_url)];
    if let Some(sender) = txview::msg_signers(msg)?.first() {
        attributes.push(attribute("sender", &x_auth::bech32(sender)?));
    }
    let names_module = from_handler
        .iter()
        .flat_map(|event| &event.attributes)
        .any(|attribute| attribute.key == "module");
    if !names_module && let Some(module) = msg.type_url.split('.').nth(1) {
        attributes.push(attribute("module", module));
    }
    Ok(Event {
        r#type: "message".into(),
        attributes,
    })
}

fn attribute(key: &str, value: &str) -> EventAttribute {
    EventAttribute {
        key: key.into(),
        value: value.into(),
        index: true,
    }
}
