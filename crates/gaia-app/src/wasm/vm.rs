//! Runs contracts in cosmwasm-vm, the VM inside wasmvm.
//!
//! A VM instance owns its storage and querier, so they cannot borrow the
//! block's context. The instance runs on a thread of its own instead, and
//! sends what it needs done to the caller's thread, which has the context and
//! waits for the result.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::mpsc::{Sender, channel};
use std::thread;

use cosmwasm_std::{Binary, Checksum, ContractResult, Order, Record, SystemResult};
use cosmwasm_vm::internals::{compile_module, instance_from_module};
use cosmwasm_vm::{
    Backend, BackendApi, BackendError, BackendResult, GasInfo, Instance, Querier, Size, Storage,
    VmResult,
};
use kvstore::unwind::{self, Unwind};
use sdk::context::Iter;
use sdk::{Context, Result};
use wasmer::{Engine, Module, Store};

use super::{GAS_MULTIPLIER, STORE, settle_out_of_gas};
use crate::router::Router;
use crate::unsupported;

/// wasmd's `contractMemoryLimit`.
const MEMORY_LIMIT: Size = Size::mebi(32);
/// Compiled contracts to keep, to bound the memory they take.
const MAX_MODULES: usize = 100;
/// wasmvm's `frameLenLimit`.
const MAX_ITERATORS: usize = 32_768;

const HUMANIZE_COST: u64 = 5 * GAS_MULTIPLIER;
const CANONICALIZE_COST: u64 = 4 * GAS_MULTIPLIER;
const VALIDATE_COST: u64 = HUMANIZE_COST + CANONICALIZE_COST;

/// The contracts' code, compiled when first used.
pub(crate) struct Contracts {
    dir: PathBuf,
    modules: RefCell<HashMap<Checksum, (Module, Engine)>>,
}

impl fmt::Debug for Contracts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Contracts")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl Contracts {
    /// `dir` has a file for each code, named by its SHA-256.
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            modules: RefCell::default(),
        }
    }

    fn module(&self, code_hash: &[u8]) -> Result<(Module, Engine)> {
        let failed = |e: String| unsupported(&format!("contract {}: {e}", hex::encode(code_hash)));
        let checksum = Checksum::try_from(code_hash).map_err(|e| failed(e.to_string()))?;
        if let Some(module) = self.modules.borrow().get(&checksum) {
            return Ok(module.clone());
        }
        let code =
            std::fs::read(self.dir.join(checksum.to_hex())).map_err(|e| failed(e.to_string()))?;
        if Checksum::generate(&code) != checksum {
            return Err(failed("its file has other code".into()));
        }
        let module =
            compile_module(&code, Some(MEMORY_LIMIT)).map_err(|e| failed(e.to_string()))?;
        let mut modules = self.modules.borrow_mut();
        if modules.len() >= MAX_MODULES {
            modules.clear();
        }
        modules.insert(checksum, module.clone());
        Ok(module)
    }
}

pub(super) type ContractInstance = Instance<Api, Bridge, Bridge>;

/// What a contract returned, and its own gas (in the VM's unit).
pub(super) struct Outcome {
    pub(super) result: VmResult<Vec<u8>>,
    pub(super) gas_used: u64,
}

/// The contract that is running, and all that it can reach.
pub(super) struct Host<'a, 'c> {
    ctx: &'a mut Context<'c>,
    router: Router<'a>,
    contract: Vec<u8>,
    iterators: Vec<Cursor>,
}

/// An iterator that has moved to its next entry already, as Go's have.
struct Cursor {
    entries: Iter,
    next: Option<Record>,
}

impl<'a, 'c> Host<'a, 'c> {
    pub(super) fn new(ctx: &'a mut Context<'c>, router: Router<'a>, contract: &[u8]) -> Self {
        Self {
            ctx,
            router,
            contract: contract.to_vec(),
            iterators: vec![],
        }
    }

    /// Calls `entry` on a new instance of the contract.
    pub(super) fn run(
        mut self,
        code_hash: &[u8],
        gas_limit: u64,
        entry: impl FnOnce(&mut ContractInstance) -> VmResult<Vec<u8>> + Send,
    ) -> Result<Outcome> {
        let (module, engine) = self.router.contracts.module(code_hash)?;
        thread::scope(|scope| {
            let (sender, requests) = channel();
            let vm = scope.spawn(move || {
                // Dropped last, also when the VM panics.
                let _finished = Finished(sender.clone());
                let backend = Backend {
                    api: Api,
                    storage: Bridge(sender.clone()),
                    querier: Bridge(sender),
                };
                let store = Store::new(engine);
                let mut instance =
                    match instance_from_module(store, &module, backend, gas_limit, None) {
                        Ok(instance) => instance,
                        Err(error) => {
                            return Outcome {
                                result: Err(error),
                                gas_used: 0,
                            };
                        }
                    };
                let result = entry(&mut instance);
                Outcome {
                    result,
                    gas_used: instance.create_gas_report().used_internally,
                }
            });
            while let Ok(Request::Do(job)) = requests.recv() {
                job(&mut self);
            }
            vm.join()
                .map_err(|_| unsupported("a contract that crashes the VM"))
        })
    }

    /// The key in the store of a contract's `key`.
    fn key(&self, key: &[u8]) -> Vec<u8> {
        [&super::storage_prefix(&self.contract), key].concat()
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
        if self.iterators.len() >= MAX_ITERATORS {
            return Err(user_error(unsupported("a contract with many iterators")));
        }
        let start = self.key(start.unwrap_or_default());
        let end = end.map_or_else(
            || sdk::context::prefix_end(&self.key(&[])),
            |end| Some(self.key(end)),
        );
        // The shared store panics if they are the wrong way around.
        let end = end.map(|end| end.max(start.clone()));
        let (start, end) = (Some(start.as_slice()), end.as_deref());
        let mut entries = match order {
            Order::Ascending => self.ctx.iterator(STORE, start, end),
            Order::Descending => self.ctx.reverse_iterator(STORE, start, end),
        }
        .map_err(user_error)?;
        let next = entries.next(self.ctx).map_err(user_error)?;
        self.iterators.push(Cursor { entries, next });
        u32::try_from(self.iterators.len() - 1).map_err(|e| BackendError::user_err(e.to_string()))
    }

    fn next(&mut self, id: u32) -> BackendResult<Option<Record>> {
        let prefix = self.key(&[]).len();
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
            Ok(Some((key[prefix..].to_vec(), value)))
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
                let key = host.key(&key);
                host.ctx.get(STORE, &key).map_err(user_error)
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
                let key = host.key(&key);
                host.ctx.set(STORE, key, value).map_err(user_error)
            })
        })
    }

    fn remove(&mut self, key: &[u8]) -> BackendResult<()> {
        let key = key.to_vec();
        self.ask(move |host| {
            host.metered(|host| {
                let key = host.key(&key);
                host.ctx.delete(STORE, &key).map_err(user_error)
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
        self.ask(move |host| host.metered(|host| host.router.query(host.ctx, &request, gas_limit)))
    }
}

/// wasmd's `cosmwasmAPI`.
#[derive(Clone, Copy)]
pub(super) struct Api;

impl BackendApi for Api {
    fn addr_validate(&self, input: &str) -> BackendResult<()> {
        let address = match sdk::address::acc_from_bech32_go(input) {
            Ok(address) => address,
            Err(error) => {
                return (
                    Err(BackendError::user_err(error)),
                    GasInfo::with_cost(CANONICALIZE_COST),
                );
            }
        };
        let result = if to_bech32(&address) == input {
            Ok(())
        } else {
            Err(BackendError::user_err("address not normalized"))
        };
        (result, GasInfo::with_cost(VALIDATE_COST))
    }

    fn addr_canonicalize(&self, human: &str) -> BackendResult<Vec<u8>> {
        (
            sdk::address::acc_from_bech32_go(human).map_err(BackendError::user_err),
            GasInfo::with_cost(CANONICALIZE_COST),
        )
    }

    fn addr_humanize(&self, canonical: &[u8]) -> BackendResult<String> {
        let result = sdk::address::verify_address_format(canonical)
            .map(|()| to_bech32(canonical))
            .map_err(user_error);
        (result, GasInfo::with_cost(HUMANIZE_COST))
    }
}

fn to_bech32(address: &[u8]) -> String {
    sdk::address::to_bech32(sdk::address::prefixes().acc, address)
}
