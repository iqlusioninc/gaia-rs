//! Transactions: baseapp's `runTx`, and Gaia's ante handler.

use celestia_core_proto::abci::{Event, EventAttribute, ExecTxResult, ResponseCheckTx};
use celestia_proto::Any;
use celestia_proto::cosmos::auth::v1beta1::Params;
use celestia_proto::cosmos::base::abci::v1beta1::TxMsgData;
use celestia_proto::cosmos::tx::v1beta1::{ModeInfo, mode_info};
pub(crate) use cosmos_sdk_gas::BlockGas;
use kvstore::GasMeter;
use kvstore::unwind::{self, Unwind};
use prost::Message;
use protobuf_wkt::Timestamp;
use sdk::error::sdk as errors;
use sdk::router::MsgRouter;
use sdk::tx::Tx;
use sdk::{Context, ExecMode, Result, SdkError, time};
use x_ante::pubkey::PubKey;
use x_ante::txview::SigData;
use x_ante::{Fail, StoreDeps, basic, setup, sigverify, txview};

use crate::router::Router;
use crate::wasm::{self, Contracts};
use crate::{feemarket, gov, ibc, unsupported};

/// Runs `f` until it returns, runs out of gas or panics (in Go). The `bool`
/// is whether it returned.
///
/// `simulated` is the gas limit of a transaction whose ante handler is
/// simulated: what recovers there does not see that a block limits the gas.
fn catch<T>(
    ctx: &mut Context<'_>,
    simulated: Option<u64>,
    f: impl FnOnce(&mut Context<'_>) -> Result<T>,
) -> (Result<T>, bool) {
    match unwind::scope(|| f(ctx)) {
        (_, Some(Unwind::OutOfGas)) => {
            let mut wanted = ctx.gas.limit().unwrap_or(0);
            let (location, mut used) = wasm::settle_out_of_gas(&mut ctx.gas);
            if let Some(limit) = simulated {
                (wanted, used) = (limit, 0);
                ctx.gas = GasMeter::infinite();
            }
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
pub(crate) fn run(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    tx: &[u8],
    block_gas: &mut BlockGas,
) -> ExecTxResult {
    // `FinalizeBlock` does this first, so that it uses no gas.
    let decoded = match txdecode::default_tx_decode(tx) {
        Ok(tx) => tx,
        Err(error) => {
            if error.is_panic() {
                // Nothing recovers from this in Go.
                unsupported("a transaction that cannot be decoded");
            }
            let error = SdkError::new("sdk", TX_DECODE, "tx parse error");
            return failure(&error, 0, 0, vec![]);
        }
    };
    if block_gas.is_out_of_gas() {
        return failure(
            &errors::out_of_gas("no block gas left to run tx"),
            0,
            0,
            vec![],
        );
    }
    run_decoded(ctx, contracts, tx, decoded, block_gas)
}

/// `runTx` outside of blocks. `ctx.mode` says for what.
fn run_alone(ctx: &mut Context<'_>, contracts: &Contracts, tx: &[u8]) -> ExecTxResult {
    match txdecode::default_tx_decode(tx) {
        Ok(decoded) => run_decoded(ctx, contracts, tx, decoded, &mut BlockGas::new(0)),
        Err(error) => {
            let error = if error.is_panic() {
                SdkError::new("undefined", x_ante::PANIC_CODE, error.log)
            } else {
                // The decoder's error already is of this kind.
                errors::tx_decode(&error.log)
            };
            // getContextForTx comes first here, unlike in a block.
            ctx.gas = GasMeter::infinite();
            let params = x_consensus::get_params(ctx);
            let used = core::mem::replace(&mut ctx.gas, GasMeter::infinite()).consumed();
            failure(&params.err().unwrap_or(error), 0, used, vec![])
        }
    }
}

/// `Simulate`: what a transaction would do, whoever signed it. Changes nothing.
pub(crate) fn simulate(ctx: &mut Context<'_>, contracts: &Contracts, tx: &[u8]) -> ExecTxResult {
    let mode = core::mem::replace(&mut ctx.mode, ExecMode::Simulate);
    let depth = ctx.multistore().depth();
    ctx.branch();
    let mut result = run_alone(ctx, contracts, tx);
    discard_to(ctx, depth);
    ctx.mode = mode;
    if result.code != 0 {
        result.events.clear();
    }
    for attribute in (result.events.iter_mut()).flat_map(|event| &mut event.attributes) {
        attribute.index = false;
    }
    result
}

/// `CheckTx`, on the state for it. `ctx.mode` says if it is the first time.
pub(crate) fn check(ctx: &mut Context<'_>, contracts: &Contracts, tx: &[u8]) -> ResponseCheckTx {
    let result = run_alone(ctx, contracts, tx);
    let mut events = result.events;
    if result.code != 0 {
        // Go only marks them in blocks.
        for attribute in events.iter_mut().flat_map(|event| &mut event.attributes) {
            attribute.index = false;
        }
    }
    ResponseCheckTx {
        code: result.code,
        data: result.data,
        log: result.log,
        gas_wanted: result.gas_wanted,
        gas_used: result.gas_used,
        events,
        codespace: result.codespace,
        ..ResponseCheckTx::default()
    }
}

fn run_decoded(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    tx: &[u8],
    decoded: Tx,
    block_gas: &mut BlockGas,
) -> ExecTxResult {
    ctx.gas = GasMeter::infinite();
    ctx.tx_bytes = tx.to_vec();
    ctx.events.take();
    let mut wanted = 0;
    let mut ante_events = vec![];
    let result = run_phases(
        ctx,
        contracts,
        decoded,
        block_gas,
        &mut wanted,
        &mut ante_events,
    );
    let used = ctx.gas.consumed();
    ctx.gas = GasMeter::infinite();
    ctx.tx_bytes.clear();
    ctx.events.take();
    match result {
        Ok((data, events)) => ExecTxResult {
            data,
            gas_wanted: wanted.cast_signed(),
            gas_used: used.cast_signed(),
            events: if runs_messages(ctx.mode) {
                [ante_events, events].concat()
            } else {
                events
            },
            ..ExecTxResult::default()
        },
        Err(error) => failure(&error, wanted, used, ante_events),
    }
}

/// The mempool only runs the ante handler.
fn runs_messages(mode: ExecMode) -> bool {
    matches!(mode, ExecMode::Finalize | ExecMode::Simulate)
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
    contracts: &Contracts,
    tx: Tx,
    block_gas: &mut BlockGas,
    wanted: &mut u64,
    ante_events: &mut Vec<Event>,
) -> Result<(Vec<u8>, Vec<Event>)> {
    let prepared = prepare(ctx, contracts, tx).and_then(|tx| {
        let (limit, index) = run_ante(ctx, contracts, &tx, ante_events)?;
        *wanted = limit;
        Ok((tx, index))
    });
    let (tx, index) = match prepared {
        Ok(tx) => tx,
        Err((error, limit)) => {
            *wanted = limit;
            block_gas.consume(ctx.gas.consumed_to_limit());
            return Err(error);
        }
    };

    let depth = ctx.multistore().depth();
    let branch = ctx.branch();
    let (messages, returned) = if runs_messages(ctx.mode) {
        let router = Router::new(contracts, index, block_gas.consumed());
        catch(ctx, None, |ctx| run_messages(ctx, router, tx.gogo_msgs()))
    } else {
        // Whether the messages succeed is not checked.
        (Ok((vec![], vec![])), true)
    };
    ctx.events.take();
    let result = if returned {
        // The post handler also runs after a message that failed.
        let (paid, _) = catch(ctx, None, |ctx| feemarket::pay_fee(ctx, &tx));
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
    if result.is_ok() && ctx.mode == ExecMode::Finalize {
        ctx.write(branch);
    } else {
        discard_to(ctx, depth);
    }
    result
}

/// Discards all branches above `depth`: also what a handler that did not
/// return left open.
fn discard_to(ctx: &mut Context<'_>, depth: usize) {
    while ctx.multistore().depth() > depth {
        ctx.multistore().discard_branch();
    }
}

/// `ErrOutOfGas` in the codespace `sdk`.
const OUT_OF_GAS: u32 = 11;

/// What Gaia has in a transaction's body and Celestia does not.
#[derive(Clone, PartialEq, Message)]
struct NewFields {
    #[prost(bool, tag = "4")]
    unordered: bool,
    #[prost(message, optional, tag = "5")]
    timeout_timestamp: Option<Timestamp>,
}

impl NewFields {
    fn of(tx: &Tx) -> Result<Self> {
        let body = txdecode::gogo_unmarshal("cosmos.tx.v1beta1.TxBody", &tx.body_bytes)
            .map_err(|e| errors::tx_decode(&e))?;
        Self::decode(&*body).map_err(|e| errors::tx_decode(e.to_string()))
    }

    /// The last part of `TxTimeoutHeightDecorator`.
    fn check_timeout(&self, ctx: &Context<'_>) -> Result<()> {
        let now = ctx.header.time;
        match &self.timeout_timestamp {
            Some(timeout)
                if cosmos_sdk_types::tx::Rules::for_sdk(crate::SDK_VERSION).timestamp_expired(
                    basic::timeout_phase(ctx),
                    (now.seconds, now.nanos),
                    (timeout.seconds, timeout.nanos),
                ) =>
            {
                let log = format!(
                    "block time: {}, timeout timestamp: {}: tx timeout",
                    time::go_time_string(&now),
                    time::go_time_string(timeout)
                );
                Err(SdkError::new("sdk", TX_TIMEOUT, log))
            }
            _ => Ok(()),
        }
    }

    /// The first part of `SigVerificationDecorator`. Gaia does not enable
    /// transactions without an order.
    fn check_order(&self) -> Result<()> {
        if self.unordered {
            let log = "unordered transactions are not enabled: feature not supported";
            return Err(SdkError::new("sdk", NOT_SUPPORTED, log.to_owned()));
        }
        Ok(())
    }
}

const TX_TIMEOUT: u32 = 42;
const TX_DECODE: u32 = 2;
const NOT_SUPPORTED: u32 = 37;

/// Checks a transaction's messages.
fn prepare(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    tx: Tx,
) -> core::result::Result<Tx, (SdkError, u64)> {
    let no_gas = |error| (error, 0);
    // getContextForTx, with the infinite meter that a failure below reports.
    x_consensus::get_params(ctx).map_err(no_gas)?;
    if tx.gogo_msgs().is_empty() {
        return Err(no_gas(errors::invalid_request(
            "must contain at least one message",
        )));
    }
    let router = Router::new(contracts, None, 0);
    for msg in tx.gogo_msgs() {
        router.validate_basic(msg).map_err(no_gas)?;
    }
    for msg in tx.gogo_msgs() {
        if !router.has_handler(&msg.type_url) {
            return Err(no_gas(errors::unknown_request("no message handler found")));
        }
    }
    Ok(tx)
}

/// Runs the ante handler on a branch, and returns the gas limit and the
/// transaction's index, which a simulation does not have. After an error,
/// `ctx.gas` is the meter that Go reports.
fn run_ante(
    ctx: &mut Context<'_>,
    contracts: &Contracts,
    tx: &Tx,
    events: &mut Vec<Event>,
) -> core::result::Result<(u64, Option<u32>), (SdkError, u64)> {
    let outer_gas = ctx.gas.clone();
    let depth = ctx.multistore().depth();
    let branch = ctx.branch();
    let mut failed = None;
    let limit = tx.auth_info.fee.as_ref().map_or(0, |fee| fee.gas_limit);
    let simulated = (ctx.mode == ExecMode::Simulate).then_some(limit);
    let (result, returned) = catch(ctx, simulated, |ctx| {
        ante(ctx, contracts, tx).map_err(|fail| match fail {
            Fail::Panic(log) => sdk::error::go_panic(log),
            Fail::Err(error) => error,
            Fail::ZeroCtx(error) => {
                failed = Some(());
                error
            }
        })
    });
    match result {
        Ok(index) => {
            ctx.write(branch);
            *events = ctx.events.take();
            Ok((ctx.gas.limit().unwrap_or(u64::MAX), index))
        }
        Err(error) => {
            discard_to(ctx, depth);
            ctx.events.take();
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

/// `NewAnteHandler`, in order. Returns the transaction's index.
fn ante(ctx: &mut Context<'_>, contracts: &Contracts, tx: &Tx) -> x_ante::R<Option<u32>> {
    let deps = &StoreDeps::new(None);
    let simulate = ctx.mode == ExecMode::Simulate;
    setup::set_up_context(ctx, tx, simulate)?;
    let index = if simulate {
        limit_simulation(ctx);
        None
    } else {
        Some(count_tx(ctx)?)
    };
    basic::extension_options(tx)?;
    basic::validate_basic(ctx, tx)?;
    basic::timeout_height(ctx, tx)?;
    let new_fields = NewFields::of(tx)?;
    new_fields.check_timeout(ctx)?;
    basic::validate_memo(ctx, tx)?;
    let params = x_auth::get_params(ctx)?;
    pay_for_size(ctx, &params, ctx.tx_bytes.len() as u64)?;
    if simulate {
        pay_for_missing_signatures(ctx, tx, &params)?;
    } else {
        gov::check_votes(ctx, tx.gogo_msgs())?;
    }
    set_pub_key(ctx, tx, simulate, deps)?;
    sigverify::validate_sig_count(ctx, tx)?;
    sigverify::sig_gas_consume(ctx, tx, simulate)?;
    new_fields.check_order()?;
    sigverify::sig_verification(ctx, tx, simulate, deps)?;
    sigverify::increment_sequence(ctx, tx)?;
    let router = Router::new(contracts, index, 0);
    ibc::check_redundant(ctx, &router, tx.gogo_msgs())?;
    feemarket::escrow_fee(ctx, tx)?;
    Ok(index)
}

/// `SetPubKeyDecorator`, with the checks that cosmos-sdk v0.53.9 has and the
/// shared one does not: there must be as many keys as signers and signatures.
fn set_pub_key(ctx: &mut Context<'_>, tx: &Tx, simulate: bool, deps: &StoreDeps) -> x_ante::R<()> {
    let keys = txview::pub_keys(tx)?.len();
    let signers = txview::signers(tx).map_err(Fail::ZeroCtx)?.len();
    if keys != signers {
        let log = format!("expected {signers} signer infos, got {keys}");
        return Err(errors::tx_decode(log).into());
    }
    let Err(wrong_count) = check_signature_count(tx) else {
        return sigverify::set_pub_key(ctx, tx, simulate, deps);
    };
    // Go only counts the signatures after it has looked at the accounts.
    let mut tx = tx.clone();
    tx.signatures = vec![vec![]; keys];
    for signer in &mut tx.auth_info.signer_infos {
        signer.mode_info = Some(ModeInfo {
            sum: Some(mode_info::Sum::Single(mode_info::Single { mode: 1 })),
        });
    }
    sigverify::set_pub_key(ctx, &tx, simulate, deps)?;
    Err(wrong_count.into())
}

/// The part of `GetSignaturesV2` that the shared one does not have.
fn check_signature_count(tx: &Tx) -> Result<()> {
    let (expected, given) = (tx.auth_info.signer_infos.len(), tx.signatures.len());
    if expected != given {
        let log = format!("expected {expected} signatures, got {given}");
        return Err(errors::tx_decode(log));
    }
    Ok(())
}

/// wasmd's `LimitSimulationGasDecorator`: at most the gas of a block.
fn limit_simulation(ctx: &mut Context<'_>) {
    let block = ctx.consensus_params.block.as_ref();
    let max_gas = block.map_or(0, |block| block.max_gas);
    if let Ok(limit @ 1..) = u64::try_from(max_gas) {
        ctx.gas = GasMeter::new(limit);
    }
}

fn pay_for_size(ctx: &mut Context<'_>, params: &Params, bytes: u64) -> Result<()> {
    let gas = params.tx_size_cost_per_byte.wrapping_mul(bytes);
    ctx.gas
        .consume(gas, "txSize")
        .map_err(|_| errors::out_of_gas("txSize"))
}

/// The part of `ConsumeTxSizeGasDecorator` for simulations: wallets leave out
/// signatures that they do not have yet.
fn pay_for_missing_signatures(ctx: &mut Context<'_>, tx: &Tx, params: &Params) -> x_ante::R<()> {
    check_signature_count(tx)?;
    let signatures = txview::signatures_v2(tx)?;
    for (i, signer) in txview::signers(tx)?.iter().enumerate() {
        let given = signatures.get(i);
        if given.is_some_and(|given| !is_incomplete(given.data.as_ref())) {
            continue;
        }
        let account = x_auth::get_account(ctx, signer)?;
        let key = match account.as_ref().and_then(|account| account.pub_key()) {
            Some(key) => PubKey::from_any(key)?,
            None => PubKey::sim(),
        };
        // `StdSignature` in amino: the key and 64 bytes, each with a tag and
        // its length.
        let encoded = key.amino_bytes()?.len();
        let key_size = 1 + prost::length_delimiter_len(encoded) + encoded;
        let mut size = (key_size + 2 + 64 + 6) as u64;
        if matches!(key, PubKey::Multisig { .. }) {
            size = size.wrapping_mul(params.tx_sig_limit);
        }
        pay_for_size(ctx, params, size)?;
    }
    Ok(())
}

/// `isIncompleteSignature`.
fn is_incomplete(signature: Option<&SigData>) -> bool {
    match signature {
        None => true,
        Some(SigData::Single { signature, .. }) => signature.is_empty(),
        Some(SigData::Multi { signatures, .. }) => {
            signatures.is_empty() || signatures.iter().any(|one| is_incomplete(one.as_ref()))
        }
    }
}

/// wasmd's `CountTXDecorator`: numbers the transactions of a block.
fn count_tx(ctx: &mut Context<'_>) -> Result<u32> {
    use cosmos_sdk_store::wasmd::{self, STORE, TX_COUNTER};
    let height = ctx.height();
    let count = ctx
        .get(STORE, TX_COUNTER)?
        .and_then(|value| wasmd::count_at(height, &value))
        .unwrap_or(0);
    ctx.set(
        STORE,
        TX_COUNTER.to_vec(),
        wasmd::encode_count(height, count.wrapping_add(1)),
    )?;
    Ok(count)
}

/// `runMsgs`: the response data and the events.
fn run_messages(
    ctx: &mut Context<'_>,
    router: Router<'_>,
    messages: &[Any],
) -> Result<(Vec<u8>, Vec<Event>)> {
    let mut events = vec![];
    let mut responses = vec![];
    for (i, msg) in messages.iter().enumerate() {
        ctx.events.take();
        let response = router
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

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use celestia_proto::cosmos::auth::v1beta1::BaseAccount;
    use celestia_proto::cosmos::authz::v1beta1::MsgExec;
    use celestia_proto::cosmos::tx::v1beta1::{AuthInfo, TxBody, TxRaw};
    use sdk::store::{Kind, MultiStore};
    use sdk::{ExecMode, Header};

    use super::*;
    use crate::wasm::MsgExecuteContract;

    /// A mainnet transaction (height 34394737) with a contract message and an
    /// amino JSON signature.
    const AMINO_TX: &str = "0a83020a80020a242f636f736d7761736d2e7761736d2e76312e4d736745786563757465436f6e747261637412d7010a2d636f736d6f73316a357336337a753478726a30386564786564377577343963676a76336839637472746b7966651241636f736d6f7331746c307074646d6c7a3432327a35706a32307a756a7a797433633936717032673976703833756a3970796a3871393934747a68736c37376164721a637b2272656d6f76655f636f6c6c656374696f6e5f626964223a7b226964223a2235316532636165616432626465653634353464653636373964663066383762396464383335316534393132393732646631383739643836663836623362363366227d7d12680a510a460a1f2f636f736d6f732e63727970746f2e736563703235366b312e5075624b657912230a2102a6f9490c3a564fa2aaddb6ec4e163c39d1c0dcd133d25f79779590b7d9d7673912040a02087f18e00c12130a0d0a057561746f6d120431333434109bd50d1a402a31d2ac27fff38335bebe2dbb223cd1a160c8459440b83feff82a28ba9db30b326de2455369f5cc65f3327c36c8020ae018ced294d36d53cb5bbb22d3226819";
    const SEQUENCE: u64 = 1632;
    const ACCOUNT: u64 = 3_694_653;

    fn configure() {
        crate::configure_shared_crates().unwrap();
        sdk::version::set_app_version(12);
    }

    fn verify(tx: &[u8], sequence: u64) -> x_ante::R<()> {
        configure();
        let tx = &txdecode::default_tx_decode(tx).unwrap();
        let mut stores = MultiStore::new();
        stores.mount(x_auth::STORE_KEY, Kind::Iavl).unwrap();
        let header = Header {
            height: 34_394_737,
            chain_id: "cosmoshub-4".into(),
            ..Header::default()
        };
        let ctx = &mut Context::new(&mut stores, header, ExecMode::Finalize);
        let raw = TxRaw::decode(tx.tx_bytes.as_slice()).unwrap();
        let auth_info = AuthInfo::decode(raw.auth_info_bytes.as_slice()).unwrap();
        let signer = txview::signers(tx).unwrap().remove(0);
        let account = x_auth::Account::Base(BaseAccount {
            address: x_auth::bech32(&signer).unwrap(),
            pub_key: Some(auth_info.signer_infos[0].public_key.clone().unwrap()),
            account_number: ACCOUNT,
            sequence,
        });
        x_auth::set_account(ctx, &account).unwrap();
        sigverify::sig_verification(ctx, tx, false, &StoreDeps::new(None))
    }

    #[test]
    fn wasm_transaction_index_uses_the_prior_count_only_for_this_height() {
        configure();
        let mut stores = MultiStore::new();
        stores.mount("wasm", Kind::Iavl).unwrap();
        let header = Header {
            height: 42,
            ..Header::default()
        };
        let ctx = &mut Context::new(&mut stores, header, ExecMode::Finalize);
        assert_eq!(count_tx(ctx).unwrap(), 0);
        assert_eq!(count_tx(ctx).unwrap(), 1);
        let raw = ctx.get("wasm", &[8]).unwrap().unwrap();
        assert_eq!(raw, [0, 0, 0, 0, 0, 0, 0, 42, 0, 0, 0, 2]);

        for prior in [
            vec![0, 0, 0, 0, 0, 0, 0, 41, 0, 0, 0, 9],
            vec![0, 0, 0, 0, 0, 0, 0, 42, 9],
            vec![0, 0, 0, 0, 0, 0, 0, 42, 0, 0, 0, 9, 1],
        ] {
            ctx.set("wasm", vec![8], prior).unwrap();
            assert_eq!(count_tx(ctx).unwrap(), 0);
        }
        ctx.set(
            "wasm",
            vec![8],
            vec![0, 0, 0, 0, 0, 0, 0, 42, 255, 255, 255, 255],
        )
        .unwrap();
        assert_eq!(count_tx(ctx).unwrap(), u32::MAX);
        assert_eq!(count_tx(ctx).unwrap(), 0);
    }

    #[test]
    fn checks_amino_signatures_of_contract_messages() {
        let tx = hex::decode(AMINO_TX).unwrap();
        verify(&tx, SEQUENCE).unwrap();
        assert!(verify(&tx, SEQUENCE + 1).is_err());

        // The signature covers the message to the contract.
        let id = tx.windows(4).position(|part| part == b"51e2").unwrap();
        let mut changed = tx;
        changed[id] = b'6';
        assert!(verify(&changed, SEQUENCE).is_err());
    }

    fn contract_message(json: &str) -> Any {
        Any::pack(&MsgExecuteContract {
            sender: "cosmos1j5s63zu4xrj08edxed7uw49cgjv3h9ctrtkyfe".into(),
            contract: "cosmos1tl0ptdmlz422z5pj20zujzyt3c96qp2g9vp83uj9pyj8q994tzhsl77adr".into(),
            msg: json.into(),
            funds: vec![],
        })
    }

    fn with_messages(messages: Vec<Any>) -> Vec<u8> {
        let tx = hex::decode(AMINO_TX).unwrap();
        let mut raw = TxRaw::decode(tx.as_slice()).unwrap();
        let body = TxBody {
            messages,
            ..TxBody::default()
        };
        raw.body_bytes = body.encode_to_vec();
        raw.encode_to_vec()
    }

    #[test]
    fn decodes_contract_messages_inside_others() {
        configure();
        let exec = Any::pack(&MsgExec {
            grantee: "cosmos1j5s63zu4xrj08edxed7uw49cgjv3h9ctrtkyfe".into(),
            msgs: vec![contract_message("{}")],
        });
        let messages = vec![contract_message("{}"), exec];
        let tx = txdecode::default_tx_decode(&with_messages(messages.clone())).unwrap();
        assert_eq!(tx.gogo_msgs(), messages);
        assert_eq!(txview::signers(&tx).unwrap().len(), 1);
    }

    #[test]
    fn refuses_what_it_does_not_know() {
        configure();
        let mut unknown_field = contract_message("{}");
        unknown_field.value.extend_from_slice(&[0x38, 1]);
        let mut unknown_message = contract_message("{}");
        unknown_message.type_url = "/cosmwasm.wasm.v1.MsgOther".into();
        for message in [unknown_field, unknown_message] {
            let result = txdecode::default_tx_decode(&with_messages(vec![message]));
            assert_eq!(result.unwrap_err().code, 2);
        }
    }

    #[test]
    fn timeout_equality_follows_the_committed_check_state() {
        configure();
        let mut stores = MultiStore::new();
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        ctx.header.height = 10;
        ctx.header.time.seconds = 100;
        let bytes = with_messages(vec![contract_message("{}")]);
        let mut tx = txdecode::default_tx_decode(&bytes).unwrap();
        tx.body.timeout_height = 10;
        let mut fields = NewFields::of(&tx).unwrap();
        fields.timeout_timestamp = Some(ctx.header.time);
        basic::timeout_height(ctx, &tx).unwrap();
        fields.check_timeout(ctx).unwrap();
        for mode in [ExecMode::Check, ExecMode::ReCheck, ExecMode::Simulate] {
            ctx.mode = mode;
            assert!(basic::timeout_height(ctx, &tx).is_err(), "{mode:?}");
            assert_eq!(fields.check_timeout(ctx).unwrap_err().code, TX_TIMEOUT);
        }
    }

    #[test]
    fn checks_the_fields_that_celestia_does_not_have() {
        configure();
        let mut stores = MultiStore::new();
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        ctx.header.time.seconds = 100;
        // The amino transaction with more fields in its body.
        let read = |fields: &[u8]| {
            let tx = with_messages(vec![contract_message("{}")]);
            let mut raw = TxRaw::decode(tx.as_slice()).unwrap();
            raw.body_bytes.extend_from_slice(fields);
            let tx = txdecode::default_tx_decode(&raw.encode_to_vec()).unwrap();
            NewFields::of(&tx).unwrap()
        };
        for (timeout, is_late) in [
            (&b""[..], false),
            // The start of 1970 is no timeout for Go, nor is the first second.
            (b"\x2a\x00", false),
            (b"\x2a\x02\x10\x01", false),
            (b"\x2a\x02\x08\x01", true),
            (b"\x2a\x02\x08\x63", true),
            (b"\x2a\x02\x08\x64", false),
            // The last one counts, and is not merged with those before.
            (b"\x2a\x02\x08\x01\x2a\x02\x08\x65", false),
            (b"\x2a\x02\x08\x01\x2a\x02\x10\x01", false),
        ] {
            let code = read(timeout).check_timeout(ctx).err().map(|e| e.code);
            assert_eq!(code, is_late.then_some(TX_TIMEOUT), "{timeout:?}");
        }
        let unordered = read(b"\x20\x01").check_order().unwrap_err();
        assert_eq!(unordered.code, NOT_SUPPORTED);
        read(b"\x2a\x02\x08\x65").check_order().unwrap();
    }

    /// Go does this before the ante handler, so that it costs nothing.
    #[test]
    fn validates_contract_messages_first() {
        configure();
        let mut stores = MultiStore::new();
        stores.mount(x_consensus::STORE_KEY, Kind::Iavl).unwrap();
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        let contracts = Contracts::new(std::path::PathBuf::new());
        let good = with_messages(vec![contract_message("{}")]);
        let decode = |tx: &[u8]| txdecode::default_tx_decode(tx).unwrap();
        prepare(ctx, &contracts, decode(&good)).unwrap();
        let bad = with_messages(vec![contract_message("{")]);
        let (error, gas) = prepare(ctx, &contracts, decode(&bad)).unwrap_err();
        assert!(error.log.starts_with("payload msg: "), "{}", error.log);
        assert_eq!(gas, 0);
    }
}
