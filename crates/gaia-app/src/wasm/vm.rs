//! Runs contracts in cosmwasm-vm, the VM inside wasmvm.
//!
//! A VM instance owns its storage and querier, so they cannot borrow the
//! block's context. The instance runs on a thread of its own instead, and
//! sends what it needs done to the caller's thread, which has the context and
//! waits for the result.
//!
//! wasmd's contracts and the light clients of 08-wasm both run here. They
//! differ in where their storage is and in what they can ask for.

use std::cell::RefCell;
use std::fmt;
use std::fs::File;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};
use std::thread;

use cosmos_sdk_store::wasmd::StorageRange;
use cosmos_sdk_wasmd::{AddressApi, ModuleCache, Verifier};
use cosmwasm_std::{Binary, Checksum, ContractResult, Order, Record, SystemResult};
use cosmwasm_vm::internals::{Logger, check_wasm, compile_module, instance_from_module};
use cosmwasm_vm::{
    Backend, BackendApi, BackendError, BackendResult, GasInfo, Instance, Querier, Size, Storage,
    VmError, VmResult, WasmLimits,
};
use kvstore::unwind::{self, Unwind};
use sdk::context::Iter;
use sdk::{Context, ExecMode, Result};
use wasmer::{Engine, Module, Store};

use super::{
    GAS_MULTIPLIER, STORE, consume_vm_gas, light_client, query, runtime, settle_out_of_gas,
};
use crate::go_json::{self, Fail};
use crate::router::Router;
use crate::unsupported;

/// wasmd's `contractMemoryLimit`.
const MEMORY_LIMIT: Size = Size::mebi(32);
/// Compiled contracts to keep, to bound the memory they take.
const MAX_MODULES: usize = 100;
/// wasmvm's `frameLenLimit`.
const MAX_ITERATORS: usize = 32_768;

/// wasmd's `BuiltInCapabilities`: what new code may require.
const CAPABILITIES: [&str; 10] = [
    "iterator",
    "staking",
    "stargate",
    "cosmwasm_1_1",
    "cosmwasm_1_2",
    "cosmwasm_1_3",
    "cosmwasm_1_4",
    "cosmwasm_2_0",
    "cosmwasm_2_1",
    "cosmwasm_2_2",
];
/// `REQUIRED_IBC_EXPORTS`.
const IBC_ENTRY_POINTS: [&str; 6] = [
    "ibc_channel_open",
    "ibc_channel_connect",
    "ibc_channel_close",
    "ibc_packet_receive",
    "ibc_packet_ack",
    "ibc_packet_timeout",
];

/// What wasmvm's `AnalyzeCode` reports, as far as needed.
pub(super) struct Analysis {
    pub(super) has_ibc_entry_points: bool,
    pub(super) migrate_version: Option<u64>,
}

/// The contracts' code, compiled when first used.
pub(crate) struct Contracts {
    dir: PathBuf,
    modules: RefCell<ModuleCache<Checksum, (Module, Engine), MAX_MODULES>>,
}

impl fmt::Debug for Contracts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Contracts")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl Contracts {
    /// `dir` is that of the state. For each kind of contract it has a
    /// directory with a file for each code, named by its SHA-256.
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            modules: RefCell::default(),
        }
    }

    fn module(&self, kind: &str, code_hash: &[u8]) -> Result<Arc<(Module, Engine)>> {
        let failed = |e: String| unsupported(&format!("contract {}: {e}", hex::encode(code_hash)));
        let checksum = Checksum::try_from(code_hash).map_err(|e| failed(e.to_string()))?;
        self.modules
            .borrow_mut()
            .get_or_load(checksum, || {
                let code = self.code(kind, checksum).map_err(failed)?;
                compile_module(&code, Some(MEMORY_LIMIT)).map_err(|e| failed(e.to_string()))
            })?
            .ok_or_else(|| unsupported("all compiled modules are in use"))
    }

    fn has(&self, kind: &str, code_hash: &[u8]) -> bool {
        self.dir.join(kind).join(hex::encode(code_hash)).exists()
    }

    fn code(&self, kind: &str, checksum: Checksum) -> core::result::Result<Vec<u8>, String> {
        gaia_state::read_code(&self.dir, kind, checksum.as_ref()).map_err(|e| e.to_string())
    }

    /// The code of a contract of this kind.
    pub(super) fn byte_code(&self, kind: &str, code_hash: &[u8]) -> sdk::Result<Vec<u8>> {
        let checksum = Checksum::try_from(code_hash).map_err(|e| e.to_string());
        let code = checksum.and_then(|checksum| self.code(kind, checksum));
        code.map_err(|e| unsupported(&format!("the code {}: {e}", hex::encode(code_hash))))
    }

    /// wasmvm's `StoreCode`: checks and saves code of this kind. The inner error is
    /// about the code.
    ///
    /// A block that is not committed may leave a file. It does no harm, as its
    /// name says what is in it. A simulation does not keep the code.
    pub(super) fn store(
        &self,
        kind: &str,
        code: &[u8],
        mode: ExecMode,
    ) -> Result<core::result::Result<Checksum, String>> {
        let capabilities = CAPABILITIES.map(String::from).into();
        let module = check_wasm(code, &capabilities, &WasmLimits::default(), Logger::Off)
            .and_then(|()| compile_module(code, Some(MEMORY_LIMIT)));
        let module = match module {
            Ok(module) => module,
            Err(error) => return Ok(Err(describe(error))),
        };
        let checksum = Checksum::generate(code);
        if mode == ExecMode::Simulate {
            return Ok(Ok(checksum));
        }
        self.save(kind, checksum, code)
            .map_err(|e| unsupported(&format!("saving code failed ({e})")))?;
        // The file is authoritative. If nested executions hold every slot,
        // a later call can load the code from disk instead.
        let _ = self
            .modules
            .borrow_mut()
            .get_or_load(checksum, || Ok::<_, core::convert::Infallible>(module));
        Ok(Ok(checksum))
    }

    fn save(&self, kind: &str, checksum: Checksum, code: &[u8]) -> io::Result<()> {
        let dir = self.dir.join(kind);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(checksum.to_hex());
        let mut file = tempfile::NamedTempFile::new_in(&dir)?;
        file.write_all(code)?;
        // The state that needs the file must not outlive it.
        file.as_file().sync_all()?;
        file.persist(path).map_err(|error| error.error)?;
        File::open(dir)?.sync_all()
    }

    /// Analyzes one of wasmd's contracts.
    pub(super) fn analyze(&self, code_hash: &[u8]) -> Result<Analysis> {
        let compiled = self.module("wasm", code_hash)?;
        let (module, _) = compiled.as_ref();
        let functions: Vec<_> = module.exports().functions().collect();
        let has = |name: &&str| functions.iter().any(|f| f.name() == *name);
        let migrate_version = module
            .custom_sections("cw_migrate_version")
            .last()
            .map(|version| std::str::from_utf8(&version).ok()?.parse().ok())
            .map(|version| version.ok_or_else(|| unsupported("an invalid migrate version")))
            .transpose()?;
        Ok(Analysis {
            has_ibc_entry_points: IBC_ENTRY_POINTS.iter().all(has),
            migrate_version,
        })
    }
}

/// A failure of the VM as wasmvm reports it.
fn describe(error: VmError) -> String {
    match error {
        VmError::GasDepletion { .. } => "Out of gas".to_owned(),
        error => format!("Error calling the VM: {error}"),
    }
}

pub(super) type ContractInstance = Instance<Api, Bridge, Bridge>;

/// What a contract returned, and its own gas (in the VM's unit).
struct Outcome {
    /// Or wasmvm's error.
    result: core::result::Result<Vec<u8>, String>,
    gas_used: u64,
}

/// The module that a contract belongs to.
#[derive(Clone, Copy)]
pub(super) enum Owner<'a> {
    /// And the address of the contract.
    Wasmd(Router<'a>, &'a [u8]),
    LightClient(&'a Contracts),
}

/// The contract that is running, and all that it can reach.
pub(super) struct Host<'a, 'c> {
    ctx: &'a mut Context<'c>,
    owner: Owner<'a>,
    /// Where its storage is.
    store: &'static str,
    keys: Keys,
    iterators: Vec<Cursor>,
}

/// Where the keys of a contract are in the store of its module.
pub(super) enum Keys {
    /// They all have this prefix.
    Prefixed(Vec<u8>),
    /// `ClientRecoveryStore`: the prefix of a light client, which the contract
    /// has as `subject/`, and that of the one it can read, as `substitute/`.
    /// The contract has no other keys.
    Recovery {
        subject: Vec<u8>,
        substitute: Vec<u8>,
    },
}

/// The first key of a scan, and the one after the last.
type Bounds<'k> = (&'k [u8], Option<&'k [u8]>);

impl Keys {
    fn prefix_of(id: &str) -> Vec<u8> {
        x_ibc::host::client_store_prefix(id).as_bytes().to_vec()
    }

    pub(super) fn of_client(id: &str) -> Self {
        Self::Prefixed(Self::prefix_of(id))
    }

    pub(super) fn for_recovery(subject: &str, substitute: &str) -> Self {
        Self::Recovery {
            subject: Self::prefix_of(subject),
            substitute: Self::prefix_of(substitute),
        }
    }

    /// The prefix in the module's store for a key, and the rest of the key.
    /// `None` if the contract cannot have the key.
    fn split<'k>(&self, key: &'k [u8]) -> Option<(&[u8], &'k [u8])> {
        match self {
            Self::Prefixed(prefix) => Some((prefix, key)),
            Self::Recovery {
                subject,
                substitute,
            } => [(SUBJECT, subject), (SUBSTITUTE, substitute)]
                .into_iter()
                .find_map(|(name, prefix)| Some((prefix.as_slice(), key.strip_prefix(name)?))),
        }
    }

    /// The key in the module's store, if the contract can have it.
    fn to_read(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.split(key).map(|(prefix, key)| [prefix, key].concat())
    }

    /// Whether nothing is left of a key to write without the prefix.
    fn is_whole_prefix(&self, key: &[u8]) -> bool {
        match self {
            Self::Prefixed(_) => key.is_empty(),
            Self::Recovery { .. } => key == SUBJECT,
        }
    }

    /// The same for a key to change.
    fn to_write(&self, key: &[u8]) -> Option<Vec<u8>> {
        let is_allowed = matches!(self, Self::Prefixed(_)) || key.starts_with(SUBJECT);
        is_allowed.then(|| self.to_read(key)).flatten()
    }

    /// The prefix and the bounds, without it, of a scan. `None` if Go gives an
    /// iterator that is closed.
    fn bounds<'k>(
        &self,
        start: Option<&'k [u8]>,
        end: Option<&'k [u8]>,
    ) -> Option<(&[u8], Bounds<'k>)> {
        if let Self::Prefixed(prefix) = self {
            return Some((prefix, (start.unwrap_or_default(), end)));
        }
        let (prefix, start) = self.split(start?)?;
        let (other, end) = self.split(end?)?;
        (prefix == other).then_some((prefix, (start, Some(end))))
    }
}

const SUBJECT: &[u8] = b"subject/";
const SUBSTITUTE: &[u8] = b"substitute/";

/// An iterator that has moved to its next entry already, as Go's have.
struct Cursor {
    entries: Iter,
    /// The length of the prefix that its keys have in the store.
    prefix: usize,
    next: Option<Record>,
}

impl<'a, 'c> Host<'a, 'c> {
    /// `keys` says where its storage is.
    pub(super) fn new(ctx: &'a mut Context<'c>, owner: Owner<'a>, keys: Keys) -> Self {
        let store = match owner {
            Owner::Wasmd(..) => STORE,
            Owner::LightClient(_) => x_ibc::STORE_KEY,
        };
        Self {
            ctx,
            owner,
            store,
            keys,
            iterators: vec![],
        }
    }

    /// Runs a contract with at most `gas_limit`, and charges its gas and that
    /// of reading its result. The inner error is wasmvm's.
    pub(super) fn run<R>(
        self,
        code_hash: &[u8],
        gas_limit: u64,
        entry: impl FnOnce(&mut ContractInstance) -> VmResult<Vec<u8>> + Send,
        read: impl FnOnce(&[u8]) -> go_json::Result<R>,
    ) -> Result<core::result::Result<R, String>> {
        let (ctx, outcome) = self.call(code_hash, gas_limit, entry);
        let Outcome {
            result,
            mut gas_used,
        } = outcome?;
        let result = result.and_then(|data| {
            let Some(gas) = runtime::response_gas(gas_limit, gas_used, data.len() as u64) else {
                return Err(format!(
                    "Insufficient gas left to deserialize contract execution result ({} bytes)",
                    data.len()
                ));
            };
            gas_used = gas;
            Ok(data)
        });
        let result = match result.map(|data| read(&data)) {
            Err(e) => Err(e),
            Ok(Err(Fail::Error(e))) => Err(e.to_string()),
            // Go panics before it has charged the gas.
            Ok(Err(Fail::Panic(log))) => return Err(sdk::error::go_panic(log)),
            Ok(Ok(result)) => Ok(result),
        };
        consume_vm_gas(ctx, gas_used)?;
        Ok(result)
    }

    /// Calls `entry` on a new instance of the contract.
    fn call(
        mut self,
        code_hash: &[u8],
        gas_limit: u64,
        entry: impl FnOnce(&mut ContractInstance) -> VmResult<Vec<u8>> + Send,
    ) -> (&'a mut Context<'c>, Result<Outcome>) {
        let (contracts, kind, api) = match self.owner {
            Owner::Wasmd(router, _) => (router.contracts, "wasm", Api::Wasmd),
            Owner::LightClient(contracts) => (contracts, light_client::STORE, Api::LightClient),
        };
        // As in Gaia, code that a simulation stores cannot run in it.
        if self.ctx.mode == ExecMode::Simulate && !contracts.has(kind, code_hash) {
            let error = "Error calling the VM: Cache error: Error opening Wasm file for reading";
            let outcome = Outcome {
                result: Err(error.to_owned()),
                gas_used: 0,
            };
            return (self.ctx, Ok(outcome));
        }
        let compiled = match contracts.module(kind, code_hash) {
            Ok(module) => module,
            Err(error) => return (self.ctx, Err(error)),
        };
        let outcome = thread::scope(|scope| {
            let (sender, requests) = channel();
            let vm = scope.spawn(move || {
                // Dropped last, also when the VM panics.
                let _finished = Finished(sender.clone());
                let backend = Backend {
                    api,
                    storage: Bridge(sender.clone()),
                    querier: Bridge(sender),
                };
                // Keep the module pinned until the VM and its nested calls exit.
                let (module, engine) = compiled.as_ref();
                let store = Store::new(engine.clone());
                let mut instance =
                    match instance_from_module(store, module, backend, gas_limit, None) {
                        Ok(instance) => instance,
                        Err(error) => {
                            return Outcome {
                                result: Err(describe(error)),
                                gas_used: 0,
                            };
                        }
                    };
                let result = entry(&mut instance).map_err(describe);
                Outcome {
                    result,
                    gas_used: instance.create_gas_report().used_internally,
                }
            });
            while let Ok(Request::Do(job)) = requests.recv() {
                job(&mut self);
            }
            // wasmvm also survives bugs of the VM, and then reports no gas.
            vm.join().unwrap_or_else(|_| Outcome {
                result: Err("Caught panic".into()),
                gas_used: 0,
            })
        });
        (self.ctx, Ok(outcome))
    }

    /// Runs `f` and reports the gas that it consumed. The panics that Go
    /// recovers from in its callbacks end here.
    fn metered<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> core::result::Result<T, BackendError>,
    ) -> BackendResult<T> {
        let before = self.ctx.gas.consumed();
        let (result, unwound) = unwind::scope(|| f(self));
        match unwound {
            Some(Unwind::OutOfGas) => {
                settle_out_of_gas(&mut self.ctx.gas);
                (Err(BackendError::out_of_gas()), GasInfo::free())
            }
            Some(Unwind::Panic(_)) => (Err(BackendError::foreign_panic()), GasInfo::free()),
            // The same, from a query's scope.
            None if matches!(
                result,
                Err(BackendError::OutOfGas {} | BackendError::ForeignPanic {})
            ) =>
            {
                (result, GasInfo::free())
            }
            None => {
                let used = self.ctx.gas.consumed() - before;
                (result, GasInfo::with_externally_used(used * GAS_MULTIPLIER))
            }
        }
    }

    fn scan(
        &mut self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        order: Order,
    ) -> core::result::Result<u32, BackendError> {
        let Some((prefix, (start, end))) = self.keys.bounds(start, end) else {
            return self.closed_scan();
        };
        let range = StorageRange::new(prefix, Some(start), end);
        let prefix = prefix.len();
        let (start, end) = (Some(range.start()), range.end());
        let mut entries = match order {
            Order::Ascending => self.ctx.iterator(self.store, start, end),
            Order::Descending => self.ctx.reverse_iterator(self.store, start, end),
        }
        .map_err(user_error)?;
        let next = entries.next(self.ctx).map_err(user_error)?;
        self.keep(Cursor {
            entries,
            prefix,
            next,
        })
    }

    fn keep(&mut self, cursor: Cursor) -> core::result::Result<u32, BackendError> {
        if self.iterators.len() >= MAX_ITERATORS {
            let error = format!("Reached iterator limit ({MAX_ITERATORS})");
            return Err(BackendError::user_err(error));
        }
        self.iterators.push(cursor);
        u32::try_from(self.iterators.len() - 1).map_err(|e| BackendError::user_err(e.to_string()))
    }

    /// `closedIterator`: Go opens one over a few of the subject's keys, which
    /// costs gas, and closes it at once.
    fn closed_scan(&mut self) -> core::result::Result<u32, BackendError> {
        let [start, end] = [[0], [1]].map(|key| self.keys.to_read(&[SUBJECT, &key].concat()));
        let entries = self
            .ctx
            .iterator(self.store, start.as_deref(), end.as_deref())
            .map_err(user_error)?;
        self.keep(Cursor {
            entries,
            prefix: 0,
            next: None,
        })
    }

    fn next(&mut self, id: u32) -> BackendResult<Option<Record>> {
        if self.iterators.len() <= id as usize {
            return (
                Err(BackendError::iterator_does_not_exist(id)),
                GasInfo::free(),
            );
        }
        self.metered(|host| {
            let cursor = &mut host.iterators[id as usize];
            let Some((key, value)) = cursor.next.take() else {
                return Ok(None);
            };
            // Leaving an entry costs its size, so that is due now.
            cursor.next = cursor.entries.next(host.ctx).map_err(user_error)?;
            Ok(Some((key[cursor.prefix..].to_vec(), value)))
        })
    }
}

fn user_error(error: sdk::SdkError) -> BackendError {
    BackendError::user_err(error.log)
}

type Job = Box<dyn FnOnce(&mut Host<'_, '_>) + Send>;

enum Request {
    Do(Job),
    Finished,
}

struct Finished(Sender<Request>);

impl Drop for Finished {
    fn drop(&mut self) {
        // The caller is waiting, unless it panicked.
        let _ = self.0.send(Request::Finished);
    }
}

/// The contract's way to the caller's thread.
pub(super) struct Bridge(Sender<Request>);

impl Bridge {
    /// Runs `f` on the caller's thread.
    fn ask<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Host<'_, '_>) -> BackendResult<T> + Send + 'static,
    ) -> BackendResult<T> {
        let (sender, answer) = channel();
        let job: Job = Box::new(move |host| {
            let _ = sender.send(f(host));
        });
        self.0
            .send(Request::Do(job))
            .ok()
            .and_then(|()| answer.recv().ok())
            .unwrap_or_else(|| (Err(BackendError::foreign_panic()), GasInfo::free()))
    }
}

impl Storage for Bridge {
    fn get(&self, key: &[u8]) -> BackendResult<Option<Vec<u8>>> {
        let key = key.to_vec();
        self.ask(move |host| {
            host.metered(|host| {
                let Some(key) = host.keys.to_read(&key) else {
                    return Ok(None);
                };
                host.ctx.get(host.store, &key).map_err(user_error)
            })
        })
    }

    fn scan(
        &mut self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        order: Order,
    ) -> BackendResult<u32> {
        let (start, end) = (start.map(<[u8]>::to_vec), end.map(<[u8]>::to_vec));
        self.ask(move |host| {
            host.metered(|host| host.scan(start.as_deref(), end.as_deref(), order))
        })
    }

    fn next(&mut self, iterator_id: u32) -> BackendResult<Option<Record>> {
        self.ask(move |host| host.next(iterator_id))
    }

    fn set(&mut self, key: &[u8], value: &[u8]) -> BackendResult<()> {
        let (key, value) = (key.to_vec(), value.to_vec());
        self.ask(move |host| {
            host.metered(|host| {
                if host.keys.is_whole_prefix(&key) {
                    // `AssertValidKey` in Go's store with a prefix
                    return Err(BackendError::foreign_panic());
                }
                let Some(key) = host.keys.to_write(&key) else {
                    return Ok(());
                };
                host.ctx.set(host.store, key, value).map_err(user_error)
            })
        })
    }

    fn remove(&mut self, key: &[u8]) -> BackendResult<()> {
        let key = key.to_vec();
        self.ask(move |host| {
            host.metered(|host| {
                let Some(key) = host.keys.to_write(&key) else {
                    return Ok(());
                };
                host.ctx.delete(host.store, &key).map_err(user_error)
            })
        })
    }
}

impl Querier for Bridge {
    fn query_raw(
        &self,
        request: &[u8],
        gas_limit: u64,
    ) -> BackendResult<SystemResult<ContractResult<Binary>>> {
        let request = request.to_vec();
        self.ask(move |host| {
            host.metered(|host| match host.owner {
                Owner::Wasmd(router, contract) => {
                    query::sub_query(host.ctx, &request, gas_limit, |ctx, q| {
                        router.answer(ctx, contract, q)
                    })
                }
                Owner::LightClient(contracts) => {
                    query::sub_query(host.ctx, &request, gas_limit, |ctx, q| {
                        light_client::answer(ctx, contracts, q)
                    })
                }
            })
        })
    }
}

/// The functions for addresses that a contract can call.
#[derive(Clone, Copy)]
pub(super) enum Api {
    /// wasmd's `cosmwasmAPI`.
    Wasmd,
    /// 08-wasm's, which only fails.
    LightClient,
}

fn not_implemented<T>(function: &str) -> BackendResult<T> {
    let error = format!("{function} not implemented");
    (Err(BackendError::user_err(error)), GasInfo::free())
}

pub(super) fn host_addresses() -> AddressApi<'static> {
    AddressApi {
        prefix: sdk::address::prefixes().acc,
        version: super::WASMD,
        verifier: Verifier::Sdk,
    }
}

fn host_result<T>((result, gas): cosmos_sdk_wasmd::Call<T>) -> BackendResult<T> {
    (
        result.map_err(BackendError::user_err),
        GasInfo::with_cost(gas),
    )
}

impl BackendApi for Api {
    fn addr_validate(&self, input: &str) -> BackendResult<()> {
        if matches!(self, Self::LightClient) {
            return not_implemented("validateAddress");
        }
        host_result(host_addresses().validate(input.as_bytes()))
    }

    fn addr_canonicalize(&self, human: &str) -> BackendResult<Vec<u8>> {
        if matches!(self, Self::LightClient) {
            return not_implemented("canonicalizeAddress");
        }
        host_result(host_addresses().canonicalize(human.as_bytes()))
    }

    fn addr_humanize(&self, canonical: &[u8]) -> BackendResult<String> {
        if matches!(self, Self::LightClient) {
            return not_implemented("humanizeAddress");
        }
        host_result(host_addresses().humanize(canonical))
    }
}

#[test]
fn host_address_costs_and_light_client_are_independent() -> Result<()> {
    crate::configure_shared_crates()?;
    let host = Api::Wasmd;
    let raw = [0x4b; 20];
    let text = "cosmos1fd95kj6tfd95kj6tfd95kj6tfd95kj6tvfljda";
    let upper = text.to_ascii_uppercase();
    assert_eq!(
        host.addr_humanize(&raw),
        (Ok(text.into()), GasInfo::with_cost(700_000))
    );
    assert_eq!(
        host.addr_canonicalize(&upper),
        (Ok(raw.to_vec()), GasInfo::with_cost(560_000))
    );
    assert_eq!(
        host.addr_validate(text),
        (Ok(()), GasInfo::with_cost(1_260_000))
    );
    assert_eq!(
        host.addr_validate(&upper),
        (
            Err(BackendError::user_err("address not normalized")),
            GasInfo::with_cost(1_260_000)
        )
    );
    assert_eq!(
        host.addr_validate(""),
        (
            Err(BackendError::user_err(
                "empty address string is not allowed"
            )),
            GasInfo::with_cost(560_000)
        )
    );
    assert!(host.addr_humanize(&raw[..7]).0.is_ok());
    assert_eq!(
        Api::LightClient.addr_validate(text),
        not_implemented("validateAddress")
    );
    assert_eq!(
        Api::LightClient.addr_canonicalize(text),
        not_implemented("canonicalizeAddress")
    );
    assert_eq!(
        Api::LightClient.addr_humanize(&raw),
        not_implemented("humanizeAddress")
    );
    Ok(())
}

#[test]
fn publishing_code_twice_leaves_one_authenticated_file() -> io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let contracts = Contracts::new(tmp.path().to_owned());
    let bytes = b"code";
    let checksum = Checksum::generate(bytes);
    for kind in ["wasm", "08-wasm"] {
        contracts.save(kind, checksum, bytes)?;
        contracts.save(kind, checksum, bytes)?;
        assert_eq!(
            contracts.code(kind, checksum).as_deref(),
            Ok(bytes.as_slice())
        );
        assert_eq!(std::fs::read_dir(tmp.path().join(kind))?.count(), 1);
    }
    Ok(())
}

/// Metered rows from the Go wasmd adapter over a cached prefix store.
#[test]
#[allow(
    clippy::unwrap_used,
    reason = "a failed store or VM call fails the test"
)]
fn contract_scan_keeps_cached_rows_and_charges_full_keys() {
    use sdk::store::{Kind, MultiStore};

    crate::configure_shared_crates().unwrap();
    let mut stores = MultiStore::new();
    stores.mount(STORE, Kind::Iavl).unwrap();
    let ctx = &mut Context::new(&mut stores, sdk::Header::default(), ExecMode::Finalize);
    let address = [0xff; 20];
    let prefix = cosmos_sdk_store::wasmd::storage_prefix(&address);
    let full = |k: &[u8]| [prefix.as_slice(), k].concat();
    for (key, value) in [
        (b"a".as_slice(), b"one".as_slice()),
        (b"a\0", b"two"),
        (b"b", b"changed"),
        (b"d", b""),
    ] {
        ctx.set(STORE, full(key), value.to_vec()).unwrap();
    }
    let contracts = Contracts::new(PathBuf::new());
    let owner = Owner::Wasmd(Router::new(&contracts, Some(0), 0), &address);
    let mut host = Host::new(ctx, owner, Keys::Prefixed(prefix.clone()));
    let vm_gas = |sdk| GasInfo::with_externally_used(sdk * GAS_MULTIPLIER);
    let (scan, gas) = host.metered(|h| h.scan(None, None, Order::Ascending));
    assert_eq!(gas, vm_gas(105));
    let id = scan.unwrap();
    host.ctx.set(STORE, full(b"b"), b"later".to_vec()).unwrap();
    host.ctx.delete(STORE, &full(b"a")).unwrap();
    host.ctx
        .set(STORE, full(b"aa"), b"insert".to_vec())
        .unwrap();
    for (key, value, cost) in [
        (b"a".as_slice(), b"one".as_slice(), 105),
        (b"a\0", b"two", 108),
        (b"b", b"changed", 117),
        (b"d", b"", 96),
    ] {
        let (record, gas) = host.next(id);
        assert_eq!(record.unwrap(), Some((key.to_vec(), value.to_vec())));
        assert_eq!(gas, vm_gas(cost));
    }
    assert_eq!(host.next(id), (Ok(None), GasInfo::free()));
    let (empty, gas) = host.metered(|h| h.scan(None, Some(b""), Order::Descending));
    assert_eq!(gas, vm_gas(30));
    assert_eq!(host.next(empty.unwrap()), (Ok(None), GasInfo::free()));
}
