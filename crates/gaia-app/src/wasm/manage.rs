//! Stores contracts' code, and creates, migrates and hands over contracts.

use celestia_proto::Any;
use celestia_proto::cosmos::base::v1beta1::Coin;
use kvstore::GasMeter;
use prost::Message;
use sdk::coins::Coins;
use sdk::error::sdk as errors;
use sdk::{Context, SdkError};
use serde::Serialize;
use sha2::{Digest, Sha256};
use x_auth::Account;

use super::administer::{
    MsgAddCodeUploadParamsAddresses, MsgPinCodes, MsgRemoveCodeUploadParamsAddresses,
    MsgStoreAndInstantiateContract, MsgStoreAndMigrateContract, MsgSudoContract, MsgUnpinCodes,
    MsgUpdateContractLabel, MsgUpdateInstantiateConfig,
};
use super::json::check_json;
use super::{
    COMPILE_COST, CodeInfo, ContractInfo, Failure, MsgExecuteContract, Result, STORE, charge,
    code_key, consume_vm_gas, decode_stored, find_contract, get_code, go_json, gzip, is_unwinding,
    message_info, parse_address, setup_cost, transfer_coins, wasm_error,
};
use crate::router::{Router, decode};

/// `MaxWasmSize`, as Gaia sets it.
const MAX_CODE_SIZE: usize = 1_677_722;
const MAX_LABEL_SIZE: usize = 128;
const MAX_SALT_SIZE: usize = 64;
/// `MaxAddressCount`.
const MAX_ADDRESSES: usize = 50;

// The keys of what is stored, and what they start with.
const CONTRACT: u8 = 2;
pub(super) const HISTORY: u8 = 5;
pub(super) const BY_CODE: u8 = 6;
pub(super) const BY_CREATOR: u8 = 9;
const PARAMS: &[u8] = &[0x10];
const NEXT_CODE: &[u8] = b"\x04lastCodeId";
const NEXT_CONTRACT: &[u8] = b"\x04lastContractId";

/// Who may do something.
#[derive(Clone, PartialEq, Message)]
pub(super) struct AccessConfig {
    /// `AccessType`.
    #[prost(int32, tag = "1")]
    pub(super) permission: i32,
    #[prost(string, repeated, tag = "3")]
    pub(super) addresses: Vec<String>,
}

/// Go prints every other type like the unspecified one.
fn unknown_access() -> SdkError {
    wasm_error(14, "unknown type: \"Unspecified\"")
}

const UNSPECIFIED: i32 = 0;
pub(super) const NOBODY: i32 = 1;
pub(super) const EVERYBODY: i32 = 3;
pub(super) const ANY_OF_ADDRESSES: i32 = 4;

impl AccessConfig {
    /// `AccessType.With`.
    fn with(permission: i32, creator: &str) -> sdk::Result<Self> {
        let addresses = match permission {
            NOBODY | EVERYBODY => vec![],
            ANY_OF_ADDRESSES => vec![creator.to_owned()],
            _ => return Err(sdk::error::go_panic("unsupported access type")),
        };
        Ok(Self {
            permission,
            addresses,
        })
    }

    /// `ValidateBasic`.
    pub(super) fn validate(&self) -> sdk::Result<()> {
        match self.permission {
            UNSPECIFIED => Err(wasm_error(12, "type")),
            NOBODY | EVERYBODY => Ok(()),
            ANY_OF_ADDRESSES => {
                validate_addresses(&self.addresses).map_err(|e| e.wrap("addresses"))
            }
            _ => Err(unknown_access()),
        }
    }

    fn allows(&self, actor: &str) -> sdk::Result<bool> {
        match self.permission {
            NOBODY => Ok(false),
            EVERYBODY => Ok(true),
            ANY_OF_ADDRESSES => Ok(self.addresses.iter().any(|address| address == actor)),
            _ => Err(sdk::error::go_panic("unknown type")),
        }
    }

    pub(super) fn is_subset(&self, of: &Self) -> bool {
        match of.permission {
            EVERYBODY => self.permission != UNSPECIFIED,
            NOBODY => self.permission == NOBODY,
            ANY_OF_ADDRESSES => {
                self.permission == NOBODY
                    || (self.permission == ANY_OF_ADDRESSES
                        && self.addresses.iter().all(|a| of.addresses.contains(a)))
            }
            _ => false,
        }
    }
}

/// `validateBech32Addresses`.
pub(super) fn validate_addresses(addresses: &[String]) -> sdk::Result<()> {
    if addresses.is_empty() {
        return Err(wasm_error(12, "addresses"));
    }
    if addresses.len() > MAX_ADDRESSES {
        return Err(errors::invalid_request(format!(
            "total number of addresses is greater than {MAX_ADDRESSES}"
        )));
    }
    for (i, address) in addresses.iter().enumerate() {
        parse_address(address, &format!("address: {address}"))?;
        if (addresses[..i].iter()).any(|other| other.eq_ignore_ascii_case(address)) {
            return Err(wasm_error(15, "duplicate addresses"));
        }
    }
    Ok(())
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct Params {
    #[prost(message, optional, tag = "1")]
    pub(super) code_upload_access: Option<AccessConfig>,
    #[prost(int32, tag = "2")]
    pub(super) instantiate_default_permission: i32,
}

impl Params {
    /// `GetParams`.
    pub(super) fn load(ctx: &mut Context<'_>) -> Result<Self> {
        let params = ctx.get(STORE, PARAMS)?;
        decode_stored(&params.ok_or_else(|| sdk::error::go_panic("no x/wasm params"))?)
    }

    /// `SetParams`.
    pub(super) fn save(&self, ctx: &mut Context<'_>) -> Result<()> {
        Ok(ctx.set(STORE, PARAMS.to_vec(), self.encode_to_vec())?)
    }

    /// `ValidateBasic`.
    fn validate(&self) -> sdk::Result<()> {
        match self.instantiate_default_permission {
            NOBODY | EVERYBODY | ANY_OF_ADDRESSES => Ok(()),
            UNSPECIFIED => Err(wasm_error(12, "type")),
            _ => Err(unknown_access()),
        }
        .map_err(|e| e.wrap("instantiate default permission"))?;
        let upload = self.code_upload_access.clone().unwrap_or_default();
        upload.validate().map_err(|e| e.wrap("upload access"))
    }
}

/// `AbsoluteTxPosition`.
#[derive(Clone, PartialEq, Message)]
pub(super) struct Position {
    #[prost(uint64, tag = "1")]
    block_height: u64,
    /// The gas that the block's earlier transactions consumed.
    #[prost(uint64, tag = "2")]
    tx_index: u64,
}

impl Position {
    fn to_bytes(&self) -> Vec<u8> {
        [self.block_height.to_be_bytes(), self.tx_index.to_be_bytes()].concat()
    }
}

/// `ContractCodeHistoryEntry`.
#[derive(Clone, PartialEq, Message)]
pub(super) struct HistoryEntry {
    #[prost(int32, tag = "1")]
    operation: i32,
    #[prost(uint64, tag = "2")]
    code_id: u64,
    #[prost(message, optional, tag = "3")]
    updated: Option<Position>,
    #[prost(bytes = "vec", tag = "4")]
    msg: Vec<u8>,
}

const INSTANTIATED: i32 = 1;
const MIGRATED: i32 = 2;

#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgStoreCode {
    #[prost(string, tag = "1")]
    pub(super) sender: String,
    #[prost(bytes = "vec", tag = "2")]
    pub(super) wasm_byte_code: Vec<u8>,
    #[prost(message, optional, tag = "5")]
    pub(super) instantiate_permission: Option<AccessConfig>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgStoreCodeResponse {
    #[prost(uint64, tag = "1")]
    pub(super) code_id: u64,
    #[prost(bytes = "vec", tag = "2")]
    pub(super) checksum: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgInstantiateContract {
    #[prost(string, tag = "1")]
    pub(super) sender: String,
    #[prost(string, tag = "2")]
    pub(super) admin: String,
    #[prost(uint64, tag = "3")]
    pub(super) code_id: u64,
    #[prost(string, tag = "4")]
    pub(super) label: String,
    #[prost(bytes = "vec", tag = "5")]
    pub(super) msg: Vec<u8>,
    #[prost(message, repeated, tag = "6")]
    pub(super) funds: Vec<Coin>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgInstantiateContractResponse {
    #[prost(string, tag = "1")]
    pub(super) address: String,
    #[prost(bytes = "vec", tag = "2")]
    pub(super) data: Vec<u8>,
}

/// [`MsgInstantiateContract`], for an address that can be known before.
#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgInstantiateContract2 {
    #[prost(string, tag = "1")]
    pub(super) sender: String,
    #[prost(string, tag = "2")]
    pub(super) admin: String,
    #[prost(uint64, tag = "3")]
    pub(super) code_id: u64,
    #[prost(string, tag = "4")]
    pub(super) label: String,
    #[prost(bytes = "vec", tag = "5")]
    pub(super) msg: Vec<u8>,
    #[prost(message, repeated, tag = "6")]
    pub(super) funds: Vec<Coin>,
    #[prost(bytes = "vec", tag = "7")]
    pub(super) salt: Vec<u8>,
    /// Whether the address also depends on `msg`.
    #[prost(bool, tag = "8")]
    pub(super) fix_msg: bool,
}

#[derive(Clone, PartialEq, Message)]
struct MsgInstantiateContract2Response {
    #[prost(string, tag = "1")]
    address: String,
    #[prost(bytes = "vec", tag = "2")]
    data: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgMigrateContract {
    #[prost(string, tag = "1")]
    pub(super) sender: String,
    #[prost(string, tag = "2")]
    pub(super) contract: String,
    #[prost(uint64, tag = "3")]
    pub(super) code_id: u64,
    #[prost(bytes = "vec", tag = "4")]
    pub(super) msg: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
struct MsgMigrateContractResponse {
    #[prost(bytes = "vec", tag = "1")]
    data: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgUpdateAdmin {
    #[prost(string, tag = "1")]
    pub(super) sender: String,
    #[prost(string, tag = "2")]
    pub(super) new_admin: String,
    #[prost(string, tag = "3")]
    pub(super) contract: String,
}

#[derive(Clone, PartialEq, Message)]
struct MsgUpdateAdminResponse {}

#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgClearAdmin {
    #[prost(string, tag = "1")]
    pub(super) sender: String,
    #[prost(string, tag = "3")]
    pub(super) contract: String,
}

#[derive(Clone, PartialEq, Message)]
struct MsgClearAdminResponse {}

#[derive(Clone, PartialEq, Message)]
pub(super) struct MsgUpdateParams {
    #[prost(string, tag = "1")]
    pub(super) authority: String,
    #[prost(message, optional, tag = "2")]
    pub(super) params: Option<Params>,
}

#[derive(Clone, PartialEq, Message)]
struct MsgUpdateParamsResponse {}

impl MsgUpdateParams {
    fn validate(&self) -> sdk::Result<()> {
        parse_address(&self.authority, "authority")?;
        self.params.clone().unwrap_or_default().validate()
    }
}

super::name!(
    MsgStoreCode,
    MsgStoreCodeResponse,
    MsgInstantiateContract,
    MsgInstantiateContractResponse,
    MsgInstantiateContract2,
    MsgInstantiateContract2Response,
    MsgMigrateContract,
    MsgMigrateContractResponse,
    MsgUpdateAdmin,
    MsgUpdateAdminResponse,
    MsgClearAdmin,
    MsgClearAdminResponse,
    MsgUpdateParams,
    MsgUpdateParamsResponse,
);

impl MsgStoreCode {
    fn validate(&self) -> sdk::Result<()> {
        // Unlike for other messages, the error does not say whose address it is.
        sdk::address::acc_from_bech32(&self.sender)?;
        validate_code(&self.wasm_byte_code, self.instantiate_permission.as_ref())
    }
}

/// Checks new code's size, and who may instantiate it.
pub(super) fn validate_code(code: &[u8], permission: Option<&AccessConfig>) -> sdk::Result<()> {
    let problem = match code.len() {
        0 => Some(wasm_error(12, "is required")),
        len if len > MAX_CODE_SIZE => Some(wasm_error(
            13,
            &format!("cannot be longer than {MAX_CODE_SIZE} bytes"),
        )),
        _ => None,
    };
    if let Some(problem) = problem {
        return Err(errors::invalid_request(format!(
            "code bytes {}",
            problem.log
        )));
    }
    permission.map_or(Ok(()), |access| {
        access
            .validate()
            .map_err(|e| e.wrap("instantiate permission"))
    })
}

impl MsgInstantiateContract {
    fn validate(&self) -> sdk::Result<()> {
        parse_address(&self.sender, "sender")?;
        if self.code_id == 0 {
            return Err(errors::invalid_request("code id is required"));
        }
        validate_label(&self.label).map_err(|e| e.wrap("label"))?;
        sdk::coins::raw_coins_validate(&self.funds)?
            .map_err(|e| sdk::error::internal(format!("funds: {e}")))?;
        if !self.admin.is_empty() {
            parse_address(&self.admin, "admin")?;
        }
        check_json(&self.msg).map_err(|e| e.wrap("payload msg"))
    }
}

impl MsgInstantiateContract2 {
    /// Without what is only here.
    fn common(&self) -> MsgInstantiateContract {
        MsgInstantiateContract {
            sender: self.sender.clone(),
            admin: self.admin.clone(),
            code_id: self.code_id,
            label: self.label.clone(),
            msg: self.msg.clone(),
            funds: self.funds.clone(),
        }
    }

    fn validate(&self) -> sdk::Result<()> {
        self.common().validate()?;
        validate_salt(&self.salt).map_err(|e| e.wrap("salt"))
    }
}

/// `ValidateSalt`.
pub(super) fn validate_salt(salt: &[u8]) -> sdk::Result<()> {
    match salt.len() {
        0 => Err(wasm_error(12, "is required")),
        len if len > MAX_SALT_SIZE => Err(wasm_error(
            13,
            &format!("cannot be longer than {MAX_SALT_SIZE} characters"),
        )),
        _ => Ok(()),
    }
}

impl MsgMigrateContract {
    fn validate(&self) -> sdk::Result<()> {
        if self.code_id == 0 {
            return Err(errors::invalid_request("code id is required"));
        }
        parse_address(&self.sender, "sender")?;
        parse_address(&self.contract, "contract")?;
        check_json(&self.msg).map_err(|e| e.wrap("payload msg"))
    }
}

impl MsgUpdateAdmin {
    fn validate(&self) -> sdk::Result<()> {
        parse_address(&self.sender, "sender")?;
        parse_address(&self.contract, "contract")?;
        parse_address(&self.new_admin, "new admin")?;
        if self.sender.eq_ignore_ascii_case(&self.new_admin) {
            return Err(wasm_error(14, "new admin is the same as the old"));
        }
        Ok(())
    }
}

impl MsgClearAdmin {
    fn validate(&self) -> sdk::Result<()> {
        parse_address(&self.sender, "sender")?;
        parse_address(&self.contract, "contract")?;
        Ok(())
    }
}

pub(super) fn validate_label(label: &str) -> sdk::Result<()> {
    if label.is_empty() {
        return Err(wasm_error(12, "is required"));
    }
    if gostr::go_len(label) > MAX_LABEL_SIZE {
        return Err(wasm_error(
            13,
            &format!("cannot be longer than {MAX_LABEL_SIZE} characters"),
        ));
    }
    if label != label.trim() {
        let log = "label must not start/end with whitespaces";
        return Err(wasm_error(14, log));
    }
    // Bytes that are not UTF-8 are not printable either.
    let is_utf8 = std::str::from_utf8(&gostr::to_go_bytes(label)).is_ok();
    if !is_utf8 || !label.chars().all(gostr::is_print) {
        let log = "label must have printable characters only";
        return Err(wasm_error(14, log));
    }
    Ok(())
}

macro_rules! routes {
    ($($message:ty => $handler:ident,)*) => {
        /// Whether it is a message for a contract, or about one.
        pub(crate) fn is_wasm_message(type_url: &str) -> bool {
            [$(<$message as prost::Name>::type_url()),*].iter().any(|url| url == type_url)
        }

        /// `ValidateBasic`, if it is such a message.
        pub(crate) fn validate(msg: &Any) -> Option<sdk::Result<()>> {
            $(if msg.type_url == <$message as prost::Name>::type_url() {
                return Some(decode::<$message>(msg).and_then(|msg| msg.validate()));
            })*
            None
        }

        impl Router<'_> {
            /// Handles the message if it is such a message.
            pub(crate) fn handle_wasm(
                self,
                ctx: &mut Context<'_>,
                msg: &Any,
            ) -> Option<Result<Any>> {
                $(if msg.type_url == <$message as prost::Name>::type_url() {
                    return Some(match decode::<$message>(msg) {
                        Ok(msg) => self.$handler(ctx, &msg),
                        Err(error) => Err(error.into()),
                    });
                })*
                None
            }
        }
    };
}

routes! {
    MsgExecuteContract => execute_contract,
    MsgStoreCode => store_code,
    MsgInstantiateContract => instantiate_contract,
    MsgInstantiateContract2 => instantiate_contract_2,
    MsgMigrateContract => migrate_contract,
    MsgUpdateAdmin => update_admin,
    MsgClearAdmin => clear_admin,
    MsgUpdateParams => update_params,
    MsgUpdateInstantiateConfig => update_instantiate_config,
    MsgUpdateContractLabel => update_contract_label,
    MsgPinCodes => pin_codes,
    MsgUnpinCodes => unpin_codes,
    MsgSudoContract => sudo_contract,
    MsgStoreAndInstantiateContract => store_and_instantiate,
    MsgStoreAndMigrateContract => store_and_migrate,
    MsgAddCodeUploadParamsAddresses => add_upload_addresses,
    MsgRemoveCodeUploadParamsAddresses => remove_upload_addresses,
}

/// `MigrateInfo`, in Go's order.
#[derive(Serialize)]
struct MigrateInfo<'a> {
    sender: &'a str,
    old_migrate_version: Option<u64>,
}

/// What a new contract's address is made from.
enum AddressFrom<'a> {
    Sequence,
    Salt { salt: &'a [u8], msg: &'a [u8] },
}

/// `BuildContractAddressClassic`.
fn classic_address(code_id: u64, instance: u64) -> Vec<u8> {
    module_address(&[code_id.to_be_bytes(), instance.to_be_bytes()].concat())
}

/// `BuildContractAddressPredictable`.
pub(super) fn predictable_address(
    code_hash: &[u8],
    creator: &[u8],
    salt: &[u8],
    msg: &[u8],
) -> Vec<u8> {
    let mut key = vec![];
    for part in [code_hash, creator, salt, msg] {
        key.extend((part.len() as u64).to_be_bytes());
        key.extend(part);
    }
    module_address(&key)
}

/// `address.Module`, for x/wasm.
fn module_address(key: &[u8]) -> Vec<u8> {
    Sha256::new()
        .chain_update(Sha256::digest(b"module"))
        .chain_update(b"wasm\0")
        .chain_update(key)
        .finalize()
        .to_vec()
}

/// `mustAutoIncrementID`.
fn next_id(ctx: &mut Context<'_>, key: &[u8]) -> Result<u64> {
    let id = match ctx.get(STORE, key)? {
        None => 1,
        Some(id) => u64::from_be_bytes(
            (id.as_slice().try_into()).map_err(|_| sdk::error::go_panic("not a sequence"))?,
        ),
    };
    ctx.set(STORE, key, (id + 1).to_be_bytes())?;
    Ok(id)
}

pub(super) fn set_contract(
    ctx: &mut Context<'_>,
    contract: &[u8],
    info: &ContractInfo,
) -> sdk::Result<()> {
    ctx.set(
        STORE,
        [&[CONTRACT], contract].concat(),
        info.encode_to_vec(),
    )
}

/// `GetContractByCreatedSecondaryIndexKey`.
fn by_code_key(contract: &[u8], entry: &HistoryEntry) -> Vec<u8> {
    let position = entry.updated.clone().unwrap_or_default().to_bytes();
    [&code_key(BY_CODE, entry.code_id), &position[..], contract].concat()
}

/// `GetContractByCreatorSecondaryIndexKey`.
fn by_creator_key(contract: &[u8], creator: &[u8], created: &Position) -> Vec<u8> {
    // An address has at most 255 bytes.
    let len = creator.len() as u8;
    [&[BY_CREATOR, len], creator, &created.to_bytes(), contract].concat()
}

/// The last entry of a contract's history, and its position.
fn last_history_entry(
    ctx: &mut Context<'_>,
    contract: &[u8],
) -> Result<Option<(u64, HistoryEntry)>> {
    let prefix = [&[HISTORY], contract].concat();
    let end = sdk::context::prefix_end(&prefix);
    let mut entries = ctx.reverse_iterator(STORE, Some(&prefix), end.as_deref())?;
    while let Some((key, entry)) = entries.next(ctx)? {
        // The prefix may also be that of a contract with a longer address.
        if let Ok(position) = <[u8; 8]>::try_from(&key[prefix.len()..]) {
            return Ok(Some((u64::from_be_bytes(position), decode_stored(&entry)?)));
        }
    }
    Ok(None)
}

/// `appendToContractHistory`.
fn append_history(ctx: &mut Context<'_>, contract: &[u8], entry: &HistoryEntry) -> Result<()> {
    let last = last_history_entry(ctx, contract)?.map_or(0, |(position, _)| position);
    let key = [&[HISTORY], contract, &(last + 1).to_be_bytes()].concat();
    Ok(ctx.set(STORE, key, entry.encode_to_vec())?)
}

/// `ioutils.Uncompress`.
fn uncompress(code: &[u8]) -> Result<Vec<u8>> {
    gzip::unpack(code, MAX_CODE_SIZE).map_err(|failure| {
        let reason = match failure {
            gzip::Failure::TooLarge => format!("max {MAX_CODE_SIZE} bytes: exceeds limit"),
            gzip::Failure::Reader(reason) => reason,
        };
        wasm_error(2, &format!("uncompress wasm archive: {reason}")).into()
    })
}

/// Whether the sender is governance, which may do anything.
pub(super) fn is_governance(sender: &str) -> sdk::Result<bool> {
    Ok(sender == x_auth::bech32(&x_auth::module_address("gov"))?)
}

/// Refuses a message that only governance may send.
pub(super) fn check_authority(authority: &str) -> sdk::Result<()> {
    if is_governance(authority)? {
        return Ok(());
    }
    let expected = x_staking::msgs::gov_authority()?;
    let log = format!("invalid authority; expected {expected}, got {authority}");
    Err(wasm_error(14, &log))
}

pub(super) fn dispatch_error(ctx: &Context<'_>, failure: Failure) -> Failure {
    if is_unwinding(ctx, &failure) {
        failure
    } else {
        failure.wrap("dispatch")
    }
}

/// The account of a new contract. An unused one may exist already, for
/// instance because it was sent something.
fn prepare_account(ctx: &mut Context<'_>, contract: &[u8]) -> Result<()> {
    let claimed = || wasm_error(3, "address is claimed by external account");
    let existing = x_auth::get_account(ctx, contract)?;
    if let Some(account) = &existing {
        if account.sequence() != 0 || account.pub_key().is_some() {
            return Err(claimed().into());
        }
        if matches!(account, Account::Base(_)) {
            return Ok(());
        }
    }
    let account = x_auth::new_account_with_address(ctx, contract)?;
    x_auth::set_account(ctx, &account)?;
    match existing {
        None => Ok(()),
        Some(Account::Module(_) | Account::Interchain(_)) => Err(claimed().into()),
        Some(vesting) => Ok(burn_vesting_coins(ctx, contract, &vesting)?),
    }
}

/// `VestingCoinBurner`: what was to vest in the account that a contract
/// replaces does not become the contract's. This costs no gas.
fn burn_vesting_coins(
    ctx: &mut Context<'_>,
    contract: &[u8],
    replaced: &Account,
) -> sdk::Result<()> {
    const MODULE: &str = "wasm";
    let vesting = match replaced {
        Account::ContinuousVesting(account) => &account.base_vesting_account,
        Account::DelayedVesting(account) => &account.base_vesting_account,
        Account::PeriodicVesting(account) => &account.base_vesting_account,
        Account::PermanentLocked(account) => &account.base_vesting_account,
        Account::Base(_) | Account::Module(_) | Account::Interchain(_) => &None,
    };
    let original = vesting.as_ref().map(|account| &*account.original_vesting);
    let original = Coins::from_proto(original.unwrap_or_default())?;
    let meter = std::mem::replace(&mut ctx.gas, GasMeter::infinite());
    let result = (|| {
        let mut burnt = Coins::new();
        for coin in original.iter() {
            let balance = x_bank::get_balance(ctx, contract, &coin.denom)?;
            let coin = if balance.amount < coin.amount {
                balance
            } else {
                coin.clone()
            };
            if coin.amount.is_positive() {
                burnt = burnt.add(&Coins(vec![coin]))?;
            }
        }
        x_bank::send_from_account_to_module(ctx, contract, MODULE, &burnt)
            .map_err(|e| e.wrap("prune account balance"))?;
        x_bank::burn_coins(ctx, MODULE, &burnt).map_err(|e| e.wrap("burn account balance"))
    })();
    ctx.gas = meter;
    result.map_err(|e| e.wrap("prune balance"))
}

impl Router<'_> {
    /// `NewAbsoluteTxPosition`.
    fn position(self, ctx: &Context<'_>) -> Position {
        Position {
            block_height: ctx.height().unsigned_abs(),
            tx_index: self.block_gas,
        }
    }

    /// Whether the sender may create a contract from the code.
    fn may_instantiate(self, sender: &str, code: &CodeInfo) -> sdk::Result<bool> {
        if self.for_governance || is_governance(sender)? {
            return Ok(true);
        }
        let access = code.instantiate_config.clone().unwrap_or_default();
        access.allows(sender)
    }

    fn store_code(self, ctx: &mut Context<'_>, msg: &MsgStoreCode) -> Result<Any> {
        msg.validate()?;
        let permission = msg.instantiate_permission.as_ref();
        let (code_id, checksum) = self.create(ctx, &msg.sender, &msg.wasm_byte_code, permission)?;
        Ok(Any::pack(&MsgStoreCodeResponse { code_id, checksum }))
    }

    /// `create`. Returns the code's number and hash.
    pub(super) fn create(
        self,
        ctx: &mut Context<'_>,
        creator: &str,
        code: &[u8],
        permission: Option<&AccessConfig>,
    ) -> Result<(u64, Vec<u8>)> {
        let sender = x_auth::bech32(&parse_address(creator, "sender")?)?;
        let default = Params::load(ctx)?.instantiate_default_permission;
        let default = AccessConfig::with(default, &sender)?;
        let access = permission.unwrap_or(&default).clone();
        let upload = Params::load(ctx)?.code_upload_access.unwrap_or_default();
        let allowed =
            is_governance(creator)? || (upload.allows(&sender)? && access.is_subset(&default));
        if !allowed {
            return Err(errors::unauthorized("can not create code").into());
        }

        let uncompressed;
        let mut code = code;
        if gzip::is_packed(code) {
            charge(ctx, gzip::cost(code), gzip::REASON)?;
            uncompressed = uncompress(code)?;
            code = &uncompressed;
        }
        consume_vm_gas(ctx, COMPILE_COST * code.len() as u64)?;
        let code_hash =
            (self.contracts.store(STORE, code, ctx.mode)?).map_err(|e| wasm_error(2, &e))?;

        let code_id = next_id(ctx, NEXT_CODE)?;
        let info = CodeInfo {
            code_hash: code_hash.as_slice().to_vec(),
            creator: sender,
            instantiate_config: Some(access),
        };
        ctx.set(STORE, code_key(1, code_id), info.encode_to_vec())?;
        // Go means to add the required capabilities, but does not.
        ctx.events.emit(sdk::event::event(
            "store_code",
            [
                ("code_checksum", hex::encode(&info.code_hash).as_str()),
                ("code_id", &code_id.to_string()),
            ],
        ));
        Ok((code_id, info.code_hash))
    }

    fn instantiate_contract(
        self,
        ctx: &mut Context<'_>,
        msg: &MsgInstantiateContract,
    ) -> Result<Any> {
        msg.validate()?;
        let (address, data) = self.instantiate_next(ctx, msg)?;
        Ok(Any::pack(&MsgInstantiateContractResponse { address, data }))
    }

    fn instantiate_contract_2(
        self,
        ctx: &mut Context<'_>,
        msg: &MsgInstantiateContract2,
    ) -> Result<Any> {
        msg.validate()?;
        let from = AddressFrom::Salt {
            salt: &msg.salt,
            msg: if msg.fix_msg { &msg.msg } else { &[] },
        };
        let (address, data) = self.instantiate(ctx, &msg.common(), &from)?;
        Ok(Any::pack(&MsgInstantiateContract2Response {
            address,
            data,
        }))
    }

    /// `instantiate`, for a new code's first contract too.
    pub(super) fn instantiate_next(
        self,
        ctx: &mut Context<'_>,
        msg: &MsgInstantiateContract,
    ) -> Result<(String, Vec<u8>)> {
        self.instantiate(ctx, msg, &AddressFrom::Sequence)
    }

    /// Returns the contract's address and the response's data.
    fn instantiate(
        self,
        ctx: &mut Context<'_>,
        msg: &MsgInstantiateContract,
        from: &AddressFrom<'_>,
    ) -> Result<(String, Vec<u8>)> {
        let creator = parse_address(&msg.sender, "sender")?;
        let sender = x_auth::bech32(&creator)?;
        let admin = if msg.admin.is_empty() {
            String::new()
        } else {
            x_auth::bech32(&parse_address(&msg.admin, "admin")?)?
        };
        let funds = Coins::from_proto(&msg.funds)?;

        let code = get_code(ctx, msg.code_id)?;
        let cost = setup_cost(ctx, msg.code_id)?;
        charge(ctx, cost, "Loading CosmWasm module: instantiate")?;
        if !self.may_instantiate(&sender, &code)? {
            return Err(errors::unauthorized("can not instantiate").into());
        }
        let contract = match from {
            AddressFrom::Sequence => classic_address(msg.code_id, next_id(ctx, NEXT_CONTRACT)?),
            AddressFrom::Salt { salt, msg } => {
                predictable_address(&code.code_hash, &creator, salt, msg)
            }
        };
        if ctx.has(STORE, &[&[CONTRACT], &contract[..]].concat())? {
            let log = "contract address already exists, try a different combination of creator, \
                       checksum and salt";
            return Err(wasm_error(15, log).into());
        }
        prepare_account(ctx, &contract)?;
        if !funds.is_empty() {
            transfer_coins(ctx, &creator, &contract, &funds)?;
        }

        let env = self.env(ctx, &contract)?;
        let info = message_info(&sender, &funds)?;
        let response = self.call(ctx, &contract, &code, 4, |vm| {
            cosmwasm_vm::call_instantiate_raw(vm, &env, &info, &msg.msg)
        })?;

        let address = x_auth::bech32(&contract)?;
        let created = self.position(ctx);
        let ibc = self
            .contracts
            .analyze(&code.code_hash)?
            .has_ibc_entry_points;
        let info = ContractInfo {
            code_id: msg.code_id,
            creator: sender.clone(),
            admin,
            label: msg.label.clone(),
            created: Some(created.clone()),
            ibc_port_id: if ibc {
                format!("wasm.{address}")
            } else {
                String::new()
            },
            extension: None,
        };
        let entry = HistoryEntry {
            operation: INSTANTIATED,
            code_id: msg.code_id,
            updated: Some(created.clone()),
            msg: msg.msg.clone(),
        };
        ctx.set(STORE, by_code_key(&contract, &entry), vec![])?;
        let by_creator = by_creator_key(&contract, &creator, &created);
        ctx.set(STORE, by_creator, vec![])?;
        append_history(ctx, &contract, &entry)?;
        set_contract(ctx, &contract, &info)?;
        ctx.events.emit(sdk::event::event(
            "instantiate",
            [
                ("_contract_address", address.as_str()),
                ("code_id", &msg.code_id.to_string()),
            ],
        ));

        let router = Router {
            for_governance: self.for_governance || is_governance(&msg.sender)?,
            ..self
        };
        let data = router
            .handle_response(ctx, &contract, &info.ibc_port_id, response)
            .map_err(|e| dispatch_error(ctx, e))?;
        Ok((address, data.unwrap_or_default().to_vec()))
    }

    /// `UpdateParams`.
    fn update_params(self, ctx: &mut Context<'_>, msg: &MsgUpdateParams) -> Result<Any> {
        msg.validate()?;
        check_authority(&msg.authority)?;
        let params = msg.params.clone().unwrap_or_default();
        params.save(ctx)?;
        Ok(Any::pack(&MsgUpdateParamsResponse {}))
    }

    fn migrate_contract(self, ctx: &mut Context<'_>, msg: &MsgMigrateContract) -> Result<Any> {
        msg.validate()?;
        let data = self.migrate(ctx, msg)?;
        Ok(Any::pack(&MsgMigrateContractResponse { data }))
    }

    /// `migrate`. Returns the response's data.
    pub(super) fn migrate(
        self,
        ctx: &mut Context<'_>,
        msg: &MsgMigrateContract,
    ) -> Result<Vec<u8>> {
        let sender = parse_address(&msg.sender, "sender")?;
        let contract = parse_address(&msg.contract, "contract")?;
        let governance = is_governance(&msg.sender)?;

        let mut info = modifiable_contract(ctx, &contract, &sender, governance, "can not migrate")?;
        let sender = x_auth::bech32(&sender)?;
        let new_code = match ctx.get(STORE, &code_key(1, msg.code_id))? {
            Some(code) => decode_stored::<CodeInfo>(&code)?,
            None => return Err(errors::invalid_request("unknown code").into()),
        };
        if !self.may_instantiate(&sender, &new_code)? {
            return Err(errors::unauthorized("to use new code").into());
        }
        let analysis = self.contracts.analyze(&new_code.code_hash)?;
        if !analysis.has_ibc_entry_points && !info.ibc_port_id.is_empty() {
            return Err(wasm_error(11, "requires ibc callbacks").into());
        }
        let address = x_auth::bech32(&contract)?;
        if analysis.has_ibc_entry_points && info.ibc_port_id.is_empty() {
            info.ibc_port_id = format!("wasm.{address}");
        }

        let old_code = get_code(ctx, info.code_id)?;
        let old_version = self.contracts.analyze(&old_code.code_hash)?.migrate_version;
        let same_version = old_version.is_some() && old_version == analysis.migrate_version;
        let response = if same_version {
            None
        } else {
            let cost = setup_cost(ctx, msg.code_id)?;
            charge(ctx, cost, "Loading CosmWasm module: migrate")?;
            let env = self.env(ctx, &contract)?;
            let migrate_info = go_json(&MigrateInfo {
                sender: &sender,
                old_migrate_version: old_version,
            })?;
            self.call_leniently(ctx, &contract, &new_code, 11, |vm| {
                cosmwasm_vm::call_migrate_with_info_raw(vm, &env, &msg.msg, &migrate_info)
            })?
        };

        let Some((_, last)) = last_history_entry(ctx, &contract)? else {
            let log = format!("no history for {address}");
            return Err(sdk::error::go_panic(log).into());
        };
        ctx.delete(STORE, &by_code_key(&contract, &last))?;
        let entry = HistoryEntry {
            operation: MIGRATED,
            code_id: msg.code_id,
            updated: Some(self.position(ctx)),
            msg: msg.msg.clone(),
        };
        info.code_id = msg.code_id;
        append_history(ctx, &contract, &entry)?;
        ctx.set(STORE, by_code_key(&contract, &entry), vec![])?;
        set_contract(ctx, &contract, &info)?;
        ctx.events.emit(sdk::event::event(
            "migrate",
            [
                ("code_id", msg.code_id.to_string().as_str()),
                ("_contract_address", &address),
            ],
        ));

        let mut data = None;
        if let Some(response) = response {
            let router = Router {
                // Governance only shares its right to instantiate contracts
                // when it instantiates one.
                for_governance: self.for_governance && !governance,
                ..self
            };
            data = router
                .handle_response(ctx, &contract, &info.ibc_port_id, response)
                .map_err(|e| dispatch_error(ctx, e))?;
        }
        Ok(data.unwrap_or_default().to_vec())
    }

    fn update_admin(self, ctx: &mut Context<'_>, msg: &MsgUpdateAdmin) -> Result<Any> {
        msg.validate()?;
        let admin = x_auth::bech32(&parse_address(&msg.new_admin, "new admin")?)?;
        set_admin(ctx, &msg.contract, &msg.sender, admin)?;
        Ok(Any::pack(&MsgUpdateAdminResponse {}))
    }

    fn clear_admin(self, ctx: &mut Context<'_>, msg: &MsgClearAdmin) -> Result<Any> {
        msg.validate()?;
        set_admin(ctx, &msg.contract, &msg.sender, String::new())?;
        Ok(Any::pack(&MsgClearAdminResponse {}))
    }
}

/// A contract that `sender` administers, or anyone's for governance.
pub(super) fn modifiable_contract(
    ctx: &mut Context<'_>,
    contract: &[u8],
    sender: &[u8],
    governance: bool,
    refusal: &str,
) -> Result<ContractInfo> {
    let info =
        find_contract(ctx, contract)?.ok_or_else(|| errors::invalid_request("unknown contract"))?;
    let is_admin = || -> sdk::Result<bool> {
        Ok(!info.admin.is_empty()
            && sdk::address::acc_from_bech32(&info.admin)
                .map_err(|e: SdkError| sdk::error::go_panic(e.log))?
                == sender)
    };
    if !governance && !is_admin()? {
        return Err(errors::unauthorized(refusal).into());
    }
    Ok(info)
}

/// `setContractAdmin`.
fn set_admin(ctx: &mut Context<'_>, contract: &str, sender: &str, admin: String) -> Result<()> {
    let governance = is_governance(sender)?;
    let sender = parse_address(sender, "sender")?;
    let contract = parse_address(contract, "contract")?;
    let refusal = "can not modify contract";
    let mut info = modifiable_contract(ctx, &contract, &sender, governance, refusal)?;
    info.admin = admin;
    set_contract(ctx, &contract, &info)?;
    ctx.events.emit(sdk::event::event(
        "update_contract_admin",
        [
            ("_contract_address", x_auth::bech32(&contract)?.as_str()),
            ("new_admin_address", &info.admin),
        ],
    ));
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use super::*;

    fn access(permission: i32, addresses: &[&str]) -> AccessConfig {
        AccessConfig {
            permission,
            addresses: addresses.iter().map(|&a| a.into()).collect(),
        }
    }

    #[test]
    fn makes_mainnet_s_address() {
        crate::configure_shared_crates().unwrap();
        let mainnet = "cosmos1rr4jjj4zzl3yewy4tumga2llu9k8xv4wnrvdtm8v5ng0twf6hglsy80z53";
        let found =
            (1..20_000).any(|i| x_auth::bech32(&classic_address(917, i)).unwrap() == mainnet);
        assert!(found);
    }

    #[test]
    fn compares_access() {
        let some = access(ANY_OF_ADDRESSES, &["a", "b"]);
        let fewer = access(ANY_OF_ADDRESSES, &["b"]);
        let [nobody, everybody] = [NOBODY, EVERYBODY].map(|p| access(p, &[]));
        assert!(fewer.is_subset(&some) && !some.is_subset(&fewer));
        assert!(some.is_subset(&everybody) && !everybody.is_subset(&some));
        assert!(nobody.is_subset(&fewer) && !fewer.is_subset(&nobody));
        assert!(!access(UNSPECIFIED, &[]).is_subset(&everybody));
        assert!(fewer.allows("b").unwrap() && !fewer.allows("a").unwrap());
        assert!(everybody.allows("a").unwrap() && !nobody.allows("a").unwrap());
    }

    #[test]
    fn checks_parameters() {
        let check = |upload: AccessConfig, instantiate_default_permission| {
            let params = Params {
                code_upload_access: Some(upload),
                instantiate_default_permission,
            };
            params.validate().map_err(|e| e.log)
        };
        crate::configure_shared_crates().unwrap();
        let [one, other] = [[1; 20], [2; 20]].map(|a| x_auth::bech32(&a).unwrap());
        check(access(ANY_OF_ADDRESSES, &[&one, &other]), EVERYBODY).unwrap();
        for (upload, default, log) in [
            (
                access(NOBODY, &[]),
                UNSPECIFIED,
                "instantiate default permission: type: empty",
            ),
            (
                access(NOBODY, &[]),
                2,
                "instantiate default permission: unknown type: \"Unspecified\": invalid",
            ),
            (
                access(UNSPECIFIED, &[]),
                NOBODY,
                "upload access: type: empty",
            ),
            (
                access(ANY_OF_ADDRESSES, &[&one, &one]),
                NOBODY,
                "upload access: addresses: duplicate addresses: duplicate",
            ),
        ] {
            assert_eq!(check(upload, default).unwrap_err(), log);
        }
    }

    #[test]
    fn creates_contracts_as_gaia_does() {
        let fixtures = include_str!("../../testdata/contract_creation.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }

    #[test]
    fn checks_labels() {
        for good in ["a", "a b", "\u{e9}t\u{e9}", &"x".repeat(128)] {
            validate_label(good).unwrap();
        }
        for (bad, code) in [("", 12), (" a", 14), ("a\tb", 14), (&"x".repeat(129), 13)] {
            assert_eq!(validate_label(bad).unwrap_err().code, code, "{bad}");
        }
    }
}
