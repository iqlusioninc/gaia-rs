//! The kinds of proposals that x/wasm had before messages could be proposed.
//! Gaia reads and validates them, but cannot run them.

use celestia_proto::Any;
use celestia_proto::cosmos::base::v1beta1::Coin;
use prost::{Message, Name as _};
use sdk::SdkError;
use sdk::error::sdk as errors;

use super::manage::{AccessConfig, validate_label};
use super::{check_json, name, verification, wasm_error};

/// `v1beta1.MaxTitleLength` of x/gov.
const MAX_TITLE: usize = 140;
/// `v1beta1.MaxDescriptionLength` of x/gov.
const MAX_DESCRIPTION: usize = 10_000;
/// `MaxProposalWasmSize`.
const MAX_CODE_SIZE: usize = 3 * 1024 * 1024;

type Result<T, E = SdkError> = std::result::Result<T, E>;

macro_rules! proposals {
    ($($name:ident { $($(#[$field:meta])* $member:ident: $type:ty,)* })*) => {
        $(#[derive(Clone, PartialEq, Message)]
        struct $name {
            #[prost(string, tag = "1")]
            title: String,
            #[prost(string, tag = "2")]
            description: String,
            $($(#[$field])* $member: $type,)*
        }
        name!($name);)*

        /// The title and the description of a valid proposal, if it is about
        /// contracts.
        pub(crate) fn read(content: &Any) -> Option<Result<(String, String)>> {
            $(if content.type_url == $name::type_url() {
                return Some(crate::router::decode::<$name>(content).and_then(|proposal| {
                    validate_texts(&proposal.title, &proposal.description)?;
                    proposal.validate()?;
                    Ok((proposal.title, proposal.description))
                }));
            })*
            None
        }
    };
}

proposals! {
    StoreCodeProposal {
        #[prost(string, tag = "3")]
        run_as: String,
        #[prost(bytes = "vec", tag = "4")]
        wasm_byte_code: Vec<u8>,
        #[prost(message, optional, tag = "7")]
        instantiate_permission: Option<AccessConfig>,
        #[prost(string, tag = "9")]
        source: String,
        #[prost(string, tag = "10")]
        builder: String,
        #[prost(bytes = "vec", optional, tag = "11")]
        code_hash: Option<Vec<u8>>,
    }
    InstantiateContractProposal {
        #[prost(string, tag = "3")]
        run_as: String,
        #[prost(string, tag = "4")]
        admin: String,
        #[prost(uint64, tag = "5")]
        code_id: u64,
        #[prost(string, tag = "6")]
        label: String,
        #[prost(bytes = "vec", tag = "7")]
        msg: Vec<u8>,
        #[prost(message, repeated, tag = "8")]
        funds: Vec<Coin>,
    }
    InstantiateContract2Proposal {
        #[prost(string, tag = "3")]
        run_as: String,
        #[prost(string, tag = "4")]
        admin: String,
        #[prost(uint64, tag = "5")]
        code_id: u64,
        #[prost(string, tag = "6")]
        label: String,
        #[prost(bytes = "vec", tag = "7")]
        msg: Vec<u8>,
        #[prost(message, repeated, tag = "8")]
        funds: Vec<Coin>,
        #[prost(bytes = "vec", tag = "9")]
        salt: Vec<u8>,
    }
    MigrateContractProposal {
        #[prost(string, tag = "4")]
        contract: String,
        #[prost(uint64, tag = "5")]
        code_id: u64,
        #[prost(bytes = "vec", tag = "6")]
        msg: Vec<u8>,
    }
    SudoContractProposal {
        #[prost(string, tag = "3")]
        contract: String,
        #[prost(bytes = "vec", tag = "4")]
        msg: Vec<u8>,
    }
    ExecuteContractProposal {
        #[prost(string, tag = "3")]
        run_as: String,
        #[prost(string, tag = "4")]
        contract: String,
        #[prost(bytes = "vec", tag = "5")]
        msg: Vec<u8>,
        #[prost(message, repeated, tag = "6")]
        funds: Vec<Coin>,
    }
    UpdateAdminProposal {
        #[prost(string, tag = "3")]
        new_admin: String,
        #[prost(string, tag = "4")]
        contract: String,
    }
    ClearAdminProposal {
        #[prost(string, tag = "3")]
        contract: String,
    }
    PinCodesProposal {
        #[prost(uint64, repeated, tag = "3")]
        code_ids: Vec<u64>,
    }
    UnpinCodesProposal {
        #[prost(uint64, repeated, tag = "3")]
        code_ids: Vec<u64>,
    }
    UpdateInstantiateConfigProposal {
        #[prost(message, repeated, tag = "3")]
        updates: Vec<AccessConfigUpdate>,
    }
    StoreAndInstantiateContractProposal {
        #[prost(string, tag = "3")]
        run_as: String,
        #[prost(bytes = "vec", tag = "4")]
        wasm_byte_code: Vec<u8>,
        #[prost(message, optional, tag = "5")]
        instantiate_permission: Option<AccessConfig>,
        #[prost(string, tag = "7")]
        admin: String,
        #[prost(string, tag = "8")]
        label: String,
        #[prost(bytes = "vec", tag = "9")]
        msg: Vec<u8>,
        #[prost(message, repeated, tag = "10")]
        funds: Vec<Coin>,
        #[prost(string, tag = "11")]
        source: String,
        #[prost(string, tag = "12")]
        builder: String,
        #[prost(bytes = "vec", optional, tag = "13")]
        code_hash: Option<Vec<u8>>,
    }
}

#[derive(Clone, PartialEq, Message)]
struct AccessConfigUpdate {
    #[prost(uint64, tag = "1")]
    code_id: u64,
    #[prost(message, optional, tag = "2")]
    instantiate_permission: Option<AccessConfig>,
}

/// `validateProposalCommons`.
fn validate_texts(title: &str, description: &str) -> Result<()> {
    for (name, text, max) in [
        ("title", title, MAX_TITLE),
        ("description", description, MAX_DESCRIPTION),
    ] {
        let problem = if text.trim() != text {
            "must not start/end with white spaces".to_owned()
        } else if text.is_empty() {
            "cannot be blank".to_owned()
        } else if gostr::go_len(text) > max {
            format!("is longer than max length of {max}")
        } else {
            continue;
        };
        let log = format!("proposal {name} {problem}");
        return Err(x_gov::errors::invalid_proposal_content().wrap(log));
    }
    Ok(())
}

fn address(text: &str) -> Result<()> {
    sdk::address::acc_from_bech32(text).map(|_| ())
}

fn validate_contract(text: &str) -> Result<()> {
    address(text).map_err(|e| e.wrap("contract"))
}

fn validate_run_as(text: &str) -> Result<()> {
    address(text).map_err(|e| e.wrap("run as"))
}

fn validate_admin(text: &str) -> Result<()> {
    if text.is_empty() {
        Ok(())
    } else {
        address(text)
    }
}

fn validate_msg(msg: &[u8]) -> Result<()> {
    check_json(msg).map_err(|e| e.wrap("payload msg"))
}

fn validate_funds(funds: &[Coin]) -> Result<()> {
    if sdk::coins::raw_coins_is_valid(funds)? {
        Ok(())
    } else {
        Err(errors::invalid_coins(""))
    }
}

fn validate_code(code: &[u8]) -> Result<()> {
    let problem = match code.len() {
        0 => "is required: empty".to_owned(),
        len if len > MAX_CODE_SIZE => {
            format!("cannot be longer than {MAX_CODE_SIZE} bytes: exceeds limit")
        }
        _ => return Ok(()),
    };
    Err(errors::invalid_request(format!("code bytes {problem}")))
}

fn validate_permission(permission: Option<&AccessConfig>) -> Result<()> {
    permission.map_or(Ok(()), |permission| {
        let result = permission.validate();
        result.map_err(|e| e.wrap("instantiate permission"))
    })
}

fn validate_code_id(id: u64, name: &str) -> Result<()> {
    if id == 0 {
        return Err(errors::invalid_request(format!("{name} is required")));
    }
    Ok(())
}

fn validate_code_ids(ids: &[u64]) -> Result<()> {
    if ids.is_empty() {
        return Err(wasm_error(12, "code ids"));
    }
    Ok(())
}

impl StoreCodeProposal {
    fn validate(&self) -> Result<()> {
        validate_run_as(&self.run_as)?;
        validate_code(&self.wasm_byte_code)?;
        validate_permission(self.instantiate_permission.as_ref())?;
        verification::validate(&self.source, &self.builder, self.code_hash.as_deref())
            .map_err(|e| e.wrap("code verification info"))
    }
}

impl InstantiateContractProposal {
    fn validate(&self) -> Result<()> {
        address(&self.run_as).map_err(|_| errors::invalid_request("run as"))?;
        validate_code_id(self.code_id, "code id")?;
        validate_label(&self.label)?;
        validate_funds(&self.funds)?;
        validate_admin(&self.admin)?;
        validate_msg(&self.msg)
    }
}

impl InstantiateContract2Proposal {
    fn validate(&self) -> Result<()> {
        address(&self.run_as).map_err(|_| errors::invalid_request("run as"))?;
        validate_admin(&self.admin)?;
        validate_code_id(self.code_id, "code id")?;
        validate_label(&self.label)?;
        validate_msg(&self.msg)?;
        validate_funds(&self.funds)?;
        if self.salt.is_empty() {
            return Err(errors::invalid_request("salt is required"));
        }
        Ok(())
    }
}

impl MigrateContractProposal {
    fn validate(&self) -> Result<()> {
        validate_code_id(self.code_id, "code_id")?;
        validate_contract(&self.contract)?;
        validate_msg(&self.msg)
    }
}

impl SudoContractProposal {
    fn validate(&self) -> Result<()> {
        validate_contract(&self.contract)?;
        validate_msg(&self.msg)
    }
}

impl ExecuteContractProposal {
    fn validate(&self) -> Result<()> {
        validate_contract(&self.contract)?;
        validate_run_as(&self.run_as)?;
        validate_funds(&self.funds)?;
        validate_msg(&self.msg)
    }
}

impl UpdateAdminProposal {
    fn validate(&self) -> Result<()> {
        validate_contract(&self.contract)?;
        address(&self.new_admin).map_err(|e| e.wrap("new admin"))
    }
}

impl ClearAdminProposal {
    fn validate(&self) -> Result<()> {
        validate_contract(&self.contract)
    }
}

impl PinCodesProposal {
    fn validate(&self) -> Result<()> {
        validate_code_ids(&self.code_ids)
    }
}

impl UnpinCodesProposal {
    fn validate(&self) -> Result<()> {
        validate_code_ids(&self.code_ids)
    }
}

impl UpdateInstantiateConfigProposal {
    fn validate(&self) -> Result<()> {
        if self.updates.is_empty() {
            return Err(wasm_error(12, "code updates"));
        }
        let mut ids = std::collections::BTreeSet::new();
        for update in &self.updates {
            if !ids.insert(update.code_id) {
                let log = format!("duplicate code: {}", update.code_id);
                return Err(wasm_error(15, &log));
            }
            // In Go, none is the same as an empty one.
            let permission = update.instantiate_permission.clone();
            validate_permission(Some(&permission.unwrap_or_default()))?;
        }
        Ok(())
    }
}

impl StoreAndInstantiateContractProposal {
    fn validate(&self) -> Result<()> {
        validate_run_as(&self.run_as)?;
        validate_code(&self.wasm_byte_code)?;
        verification::validate(&self.source, &self.builder, self.code_hash.as_deref())
            .map_err(|e| e.wrap("code info"))?;
        validate_permission(self.instantiate_permission.as_ref())?;
        validate_label(&self.label)?;
        validate_funds(&self.funds)?;
        validate_admin(&self.admin)?;
        validate_msg(&self.msg)
    }
}
