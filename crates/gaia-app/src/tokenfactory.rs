//! `x/tokenfactory`: tokens that anyone can create, and their admins mint and
//! burn.

pub(crate) mod queries;

use celestia_proto::cosmos::bank::v1beta1::{DenomUnit, Metadata};
use celestia_proto::cosmos::base::v1beta1::Coin as ProtoCoin;
use cosmos_sdk_store::{bank, tokenfactory as layout};
use cosmos_sdk_types::tokenfactory::authority;
use cosmos_sdk_types::tokenfactory::register::{self, FeeAction};
use cosmos_sdk_types::tokenfactory::supply::{self, Action, BurnCheck};
use cosmos_sdk_types::tokenfactory::{self, CREATOR_BYTES_MAX, SUBDENOM_BYTES_MAX};
use cosmos_sdk_types::{DenomRules, metadata};
use math::Int;
use prost::{Message, Name};
use sdk::coins::{Coin, Coins};
use sdk::error::sdk as errors;
use sdk::event::event;
use sdk::{Context, Result, SdkError};
use serde::{Deserialize, Serialize};
use x_transfer::relay::acc_address;

use crate::go_json::{self, Amount, List, Struct, Type, object, structs};

use layout::STORE;
const PARAMS_KEY: u8 = 0;

structs! {
    /// The `TokenFactoryMsg` of the module's bindings.
    ContractMessage = "types.TokenFactoryMsg" {
        create_denom: Option<CreateDenom>,
        change_admin: Option<ChangeAdmin>,
        mint_tokens: Option<MintTokens>,
        burn_tokens: Option<BurnTokens>,
        set_metadata: Option<SetMetadata>,
        force_transfer: Option<ForceTransfer>,
    }
    CreateDenom = "types.CreateDenom" {
        subdenom: String,
        metadata: Option<JsonMetadata>,
    }
    ChangeAdmin = "types.ChangeAdmin" {
        denom: String,
        new_admin_address: String,
    }
    MintTokens = "types.MintTokens" {
        denom: String,
        amount: Amount,
        mint_to_address: String,
    }
    BurnTokens = "types.BurnTokens" {
        denom: String,
        amount: Amount,
        burn_from_address: String,
    }
    SetMetadata = "types.SetMetadata" {
        denom: String,
        metadata: JsonMetadata,
    }
    ForceTransfer = "types.ForceTransfer" {
        denom: String,
        amount: Amount,
        from_address: String,
        to_address: String,
    }
    JsonMetadata = "types.Metadata" {
        description: String,
        denom_units: List<JsonUnit>,
        base: String,
        display: String,
        name: String,
        symbol: String,
    }
    JsonUnit = "types.DenomUnit" {
        denom: String,
        exponent: u32,
        aliases: List<String>,
    }
}

impl From<JsonMetadata> for Metadata {
    fn from(metadata: JsonMetadata) -> Self {
        let units = metadata.denom_units.0.into_iter().map(|unit| DenomUnit {
            denom: unit.denom,
            exponent: unit.exponent,
            aliases: unit.aliases.0,
        });
        Self {
            description: metadata.description,
            denom_units: units.collect(),
            base: metadata.base,
            display: metadata.display,
            name: metadata.name,
            symbol: metadata.symbol,
            ..Self::default()
        }
    }
}

#[derive(Clone, PartialEq, Message)]
struct DenomAuthorityMetadata {
    #[prost(string, tag = "1")]
    admin: String,
}

/// Mints tokens to somebody, or to the sender.
#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgMint {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(message, optional, tag = "2")]
    amount: Option<ProtoCoin>,
    #[prost(string, tag = "3")]
    mint_to_address: String,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgMintResponse {}

/// Burns the sender's tokens.
#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgBurn {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(message, optional, tag = "2")]
    amount: Option<ProtoCoin>,
    #[prost(string, tag = "3")]
    burn_from_address: String,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgBurnResponse {}

/// Creates the denom `factory/{sender}/{subdenom}`.
#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgCreateDenom {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(string, tag = "2")]
    subdenom: String,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgCreateDenomResponse {
    #[prost(string, tag = "1")]
    new_token_denom: String,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgChangeAdmin {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(string, tag = "2")]
    denom: String,
    #[prost(string, tag = "3")]
    new_admin: String,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgChangeAdminResponse {}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgSetDenomMetadata {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(message, optional, tag = "2")]
    metadata: Option<Metadata>,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgSetDenomMetadataResponse {}

/// Moves the tokens of others, which Gaia does not enable.
#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgForceTransfer {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(message, optional, tag = "2")]
    amount: Option<ProtoCoin>,
    #[prost(string, tag = "3")]
    transfer_from_address: String,
    #[prost(string, tag = "4")]
    transfer_to_address: String,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgForceTransferResponse {}

#[derive(Clone, PartialEq, Message)]
struct Params {
    #[prost(message, repeated, tag = "1")]
    denom_creation_fee: Vec<ProtoCoin>,
    #[prost(uint64, tag = "2")]
    denom_creation_gas_consume: u64,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgUpdateParams {
    #[prost(string, tag = "1")]
    authority: String,
    #[prost(message, optional, tag = "2")]
    params: Option<Params>,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct MsgUpdateParamsResponse {}

macro_rules! names {
    ($($name:ident)*) => {
        $(impl Name for $name {
            const PACKAGE: &'static str = "osmosis.tokenfactory.v1beta1";
            const NAME: &'static str = stringify!($name);

            fn type_url() -> String {
                format!("/{}", Self::full_name())
            }
        })*
    };
}

names!(
    MsgMint MsgMintResponse
    MsgBurn MsgBurnResponse
    MsgCreateDenom MsgCreateDenomResponse
    MsgChangeAdmin MsgChangeAdminResponse
    MsgSetDenomMetadata MsgSetDenomMetadataResponse
    MsgForceTransfer MsgForceTransferResponse
    MsgUpdateParams MsgUpdateParamsResponse
);

fn error(code: u32, log: &str) -> SdkError {
    SdkError::new(STORE, code, log)
}

fn not_enabled() -> SdkError {
    error(11, "this capability is not enabled on chain")
}

/// Executes a contract's `custom` message. Returns the data for its reply, and
/// `None` if it asks nothing.
pub(crate) fn dispatch(
    ctx: &mut Context<'_>,
    contract: &[u8],
    message: &[u8],
) -> Result<Option<Vec<u8>>> {
    let message: ContractMessage = go_json::read_as(message)
        .map_err(|e| plain(format!("token factory msg: {}", e.into_text())))?;
    // Of several, Go executes the first.
    if let Some(message) = message.create_denom {
        let response = create_contract_s_denom(ctx, contract, message)
            .map_err(|e| e.wrap("perform create denom"))?;
        return Ok(Some(response.encode_to_vec()));
    }
    if let Some(message) = message.mint_tokens {
        mint_tokens(ctx, contract, &message).map_err(|e| e.wrap("perform mint"))?;
    } else if let Some(message) = message.change_admin {
        change_admin(ctx, contract, &message).map_err(|e| e.wrap("failed to change admin"))?;
    } else if let Some(message) = message.burn_tokens {
        burn_tokens(ctx, contract, message).map_err(|e| e.wrap("perform burn"))?;
    } else if let Some(message) = message.set_metadata {
        set_metadata(ctx, contract, &message.denom, message.metadata)
            .map_err(|e| e.wrap("perform create denom"))?;
    } else if let Some(message) = message.force_transfer {
        force_transfer(contract, message).map_err(|e| e.wrap("perform force transfer"))?;
    } else {
        return Ok(None);
    }
    Ok(Some(vec![]))
}

/// The `TokenFactoryQuery` of the module's bindings. Of several, Go answers the
/// first.
#[derive(Default, Deserialize)]
#[serde(default)]
struct ContractQuery {
    full_denom: Option<FullDenom>,
    admin: Option<OfDenom>,
    metadata: Option<OfDenom>,
    denoms_by_creator: Option<DenomsByCreator>,
    params: Option<Empty>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct FullDenom {
    creator_addr: Option<String>,
    subdenom: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct OfDenom {
    denom: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct DenomsByCreator {
    creator: Option<String>,
}

#[derive(Deserialize)]
struct Empty {}

/// What a contract gets for a query, in Go's order.
#[derive(Serialize)]
#[serde(untagged)]
enum Answer {
    FullDenom {
        denom: String,
    },
    Admin {
        admin: String,
    },
    Metadata {
        #[serde(skip_serializing_if = "Option::is_none")]
        metadata: Option<MetadataAnswer>,
    },
    Denoms {
        denoms: Vec<String>,
    },
    Params {
        params: ParamsAnswer,
    },
}

#[derive(Serialize)]
struct MetadataAnswer {
    description: String,
    denom_units: Vec<UnitAnswer>,
    base: String,
    display: String,
    name: String,
    symbol: String,
}

#[derive(Serialize)]
struct UnitAnswer {
    denom: String,
    exponent: u32,
    /// `null` if there are none, like below.
    aliases: Option<Vec<String>>,
}

#[derive(Serialize)]
struct ParamsAnswer {
    denom_creation_fee: Option<Vec<CoinAnswer>>,
}

#[derive(Serialize)]
struct CoinAnswer {
    denom: String,
    amount: String,
}

/// Something, unless it is empty.
fn filled<T>(all: Vec<T>) -> Option<Vec<T>> {
    Some(all).filter(|all| !all.is_empty())
}

/// Go's names of the types of `ContractQuery`.
static CONTRACT_QUERY: Type = Type::Struct(&Struct {
    name: "types.TokenFactoryQuery",
    fields: &[
        (
            "full_denom",
            object!(
                "types.FullDenom",
                "creator_addr": Type::String,
                "subdenom": Type::String,
            ),
        ),
        ("admin", object!("types.DenomAdmin", "denom": Type::String)),
        (
            "metadata",
            object!("types.GetMetadata", "denom": Type::String),
        ),
        (
            "denoms_by_creator",
            object!("types.DenomsByCreator", "creator": Type::String),
        ),
        ("params", object!("types.GetParams")),
    ],
});

/// Answers a contract's `custom` query. `None` if it asks nothing.
pub(crate) fn answer(ctx: &mut Context<'_>, query: &[u8]) -> Result<Option<Vec<u8>>> {
    // The contract sees no more of an error than that there is one.
    let failed = |e: String| plain(format!("osmosis query: {e}"));
    let query = go_json::read(query, &CONTRACT_QUERY).map_err(|e| failed(e.into_text()))?;
    let query: ContractQuery = serde_json::from_value(query).map_err(|e| failed(e.to_string()))?;
    let answer = if let Some(query) = query.full_denom {
        let creator = query.creator_addr.unwrap_or_default();
        acc_address(&creator)?;
        Answer::FullDenom {
            denom: token_denom(&creator, &query.subdenom.unwrap_or_default())?,
        }
    } else if let Some(query) = query.admin {
        Answer::Admin {
            admin: get_admin(ctx, &query.denom.unwrap_or_default())?,
        }
    } else if let Some(query) = query.metadata {
        let metadata = get_metadata(ctx, &query.denom.unwrap_or_default())?;
        Answer::Metadata {
            metadata: metadata.map(Into::into),
        }
    } else if let Some(query) = query.denoms_by_creator {
        let denoms = queries::denoms_by(ctx, &query.creator.unwrap_or_default())?;
        Answer::Denoms { denoms }
    } else if query.params.is_some() {
        let fee = get_params(ctx)?.denom_creation_fee.into_iter();
        let fee = fee.map(|coin| CoinAnswer {
            denom: coin.denom,
            amount: coin.amount,
        });
        Answer::Params {
            params: ParamsAnswer {
                denom_creation_fee: filled(fee.collect()),
            },
        }
    } else {
        return Ok(None);
    };
    crate::wasm::go_json(&answer)
        .map(Some)
        .map_err(|e| plain(e.into_text()))
}

impl From<Metadata> for MetadataAnswer {
    fn from(metadata: Metadata) -> Self {
        let units = metadata.denom_units.into_iter().map(|unit| UnitAnswer {
            denom: unit.denom,
            exponent: unit.exponent,
            aliases: filled(unit.aliases),
        });
        Self {
            description: metadata.description,
            denom_units: units.collect(),
            base: metadata.base,
            display: metadata.display,
            name: metadata.name,
            symbol: metadata.symbol,
        }
    }
}

/// `GetDenomMetaData` of x/bank.
pub(crate) fn get_metadata(ctx: &mut Context<'_>, denom: &str) -> Result<Option<Metadata>> {
    let stored = ctx.get(x_bank::STORE_KEY, &metadata_key(denom))?;
    Ok(stored.and_then(|stored| Metadata::decode(stored.as_slice()).ok()))
}

fn get_params(ctx: &mut Context<'_>) -> Result<Params> {
    let params = ctx.get(STORE, &[PARAMS_KEY])?.unwrap_or_default();
    Params::decode(params.as_slice()).map_err(|e| sdk::error::go_panic(e.to_string()))
}

/// `PerformCreateDenom`.
fn create_contract_s_denom(
    ctx: &mut Context<'_>,
    contract: &[u8],
    message: CreateDenom,
) -> Result<MsgCreateDenomResponse> {
    let created = MsgCreateDenom {
        sender: x_auth::bech32(contract)?,
        subdenom: message.subdenom,
    };
    validate_create_denom(&created).map_err(|e| e.wrap("failed validating MsgCreateDenom"))?;
    let response = handle_create_denom(ctx, &created).map_err(|e| e.wrap("creating denom"))?;
    if let Some(metadata) = message.metadata {
        set_metadata(ctx, contract, &response.new_token_denom, metadata)
            .map_err(|e| e.wrap("setting metadata"))?;
    }
    Ok(response)
}

/// `ChangeAdmin` of the bindings.
fn change_admin(ctx: &mut Context<'_>, contract: &[u8], message: &ChangeAdmin) -> Result<()> {
    let admin =
        acc_address(&message.new_admin_address).map_err(|e| e.wrap("address from bech32"))?;
    let message = MsgChangeAdmin {
        sender: x_auth::bech32(contract)?,
        denom: message.denom.clone(),
        new_admin: x_auth::bech32(&admin)?,
    };
    validate_change_admin(&message)?;
    handle_change_admin(ctx, &message)
        .map(|_| ())
        .map_err(|e| e.wrap("failed changing admin from message"))
}

/// `PerformSetMetadata`, which has no event.
fn set_metadata(
    ctx: &mut Context<'_>,
    contract: &[u8],
    denom: &str,
    metadata: JsonMetadata,
) -> Result<()> {
    let contract = x_auth::bech32(contract)?;
    if get_admin(ctx, denom)? != contract {
        return Err(plain("only admin can set metadata"));
    }
    let mut metadata = Metadata::from(metadata);
    if metadata.base.is_empty() {
        denom.clone_into(&mut metadata.base);
    }
    if metadata.base != denom {
        return Err(plain("Base must be the same as denom"));
    }
    validate_metadata(&metadata)?;
    x_bank::set_denom_metadata(ctx, &metadata)
}

/// `PerformForceTransfer`.
fn force_transfer(contract: &[u8], message: ForceTransfer) -> Result<()> {
    for address in [&message.from_address, &message.to_address] {
        acc_address(address).map_err(|e| e.wrap("address from bech32"))?;
    }
    validate_force_transfer(&MsgForceTransfer {
        sender: x_auth::bech32(contract)?,
        amount: Some(json_coin(&message.denom, &message.amount)?.to_proto()),
        transfer_from_address: message.from_address,
        transfer_to_address: message.to_address,
    })?;
    Err(not_enabled().wrap("force transferring from message"))
}

/// `MsgForceTransfer.ValidateBasic`.
pub(crate) fn validate_force_transfer(msg: &MsgForceTransfer) -> Result<()> {
    cosmos_sdk_types::tokenfactory::force::Message {
        sender: &msg.sender,
        from: &msg.transfer_from_address,
        to: &msg.transfer_to_address,
    }
    .validate_addresses(gaia_state::TOKEN_FACTORY_VERSION, |field| {
        acc_address(field).map(drop)
    })
    .map_err(|e| errors::invalid_address(format!("{} ({})", e.context, e.source.log)))?;
    let amount = Coin::from_proto(&msg.amount.clone().unwrap_or_default())?;
    if amount.is_valid() {
        Ok(())
    } else {
        Err(errors::invalid_coins(amount.to_string()))
    }
}

pub(crate) fn handle_force_transfer(
    _: &mut Context<'_>,
    _: &MsgForceTransfer,
) -> Result<MsgForceTransferResponse> {
    Err(not_enabled())
}

/// `BurnCoinMessageHandler`: burns a contract's coins, through the account of
/// x/wasm.
pub(crate) fn burn_coins(ctx: &mut Context<'_>, contract: &[u8], coins: &Coins) -> Result<()> {
    const MODULE: &str = "wasm";
    if coins.is_empty() {
        return Err(SdkError::new(MODULE, 12, "amount: empty"));
    }
    let module = module_account(ctx, MODULE, x_auth::BURNER)?;
    x_bank::send_coins(ctx, contract, &module, coins).map_err(|e| e.wrap("transfer to module"))?;
    burn_from_module(ctx, MODULE, coins).map_err(|e| e.wrap("burn coins"))
}

/// `PerformMint`: mints to the contract, which sends the tokens on.
fn mint_tokens(ctx: &mut Context<'_>, contract: &[u8], message: &MintTokens) -> Result<()> {
    let recipient =
        acc_address(&message.mint_to_address).map_err(|e| e.wrap("address from bech32"))?;
    let coins = positive(json_coin(&message.denom, &message.amount)?)?;
    mint(ctx, &x_auth::bech32(contract)?, &coins, "")
        .map_err(|e| e.wrap("minting coins from message"))?;
    if x_bank::is_blocked(&recipient) {
        // Go means to fail here, but wraps an error that is nil. The contract
        // keeps the tokens.
        return Ok(());
    }
    x_bank::send_coins(ctx, contract, &recipient, &coins)
        .map_err(|e| e.wrap("sending newly minted coins from message"))
}

/// `PerformBurn`.
fn burn_tokens(ctx: &mut Context<'_>, contract: &[u8], message: BurnTokens) -> Result<()> {
    let message = MsgBurn {
        sender: x_auth::bech32(contract)?,
        amount: Some(json_coin(&message.denom, &message.amount)?.to_proto()),
        burn_from_address: message.burn_from_address,
    };
    let coins = validate_burn(&message)?;
    burn(ctx, &message, &coins).map_err(|e| e.wrap("burning coins from message"))
}

fn json_coin(denom: &str, amount: &Amount) -> Result<Coin> {
    // One that is nil is as wrong as a negative one.
    let amount = amount.0.as_deref().unwrap_or("-1");
    let amount = Int::parse(amount).map_err(|e| plain(format!("the amount {amount} ({e})")))?;
    Ok(Coin::with_amount(denom.to_owned(), amount))
}

/// The coin as `Coins`, if that amount of tokens may be minted or burned.
fn positive(coin: Coin) -> Result<Coins> {
    if !coin.is_valid() || coin.is_zero() {
        return Err(errors::invalid_coins(coin.to_string()));
    }
    Ok(Coins(vec![coin]))
}

/// `MsgMint.ValidateBasic`. Returns the coins to mint.
pub(crate) fn validate_mint(msg: &MsgMint) -> Result<Coins> {
    acc_address(&msg.sender)
        .map_err(|e| errors::invalid_address(format!("Invalid sender address ({})", e.log)))?;
    if !msg.mint_to_address.is_empty() {
        acc_address(&msg.mint_to_address)
            .map_err(|e| errors::invalid_address(format!("Invalid mint to address ({})", e.log)))?;
    }
    positive(Coin::from_proto(&msg.amount.clone().unwrap_or_default())?)
}

pub(crate) fn handle_mint(ctx: &mut Context<'_>, msg: &MsgMint) -> Result<MsgMintResponse> {
    let coins = validate_mint(msg)?;
    mint(ctx, &msg.sender, &coins, &msg.mint_to_address)?;
    Ok(MsgMintResponse {})
}

/// `MsgBurn.ValidateBasic`. Returns the coins to burn.
pub(crate) fn validate_burn(msg: &MsgBurn) -> Result<Coins> {
    acc_address(&msg.sender)
        .map_err(|e| errors::invalid_address(format!("Invalid sender address ({})", e.log)))?;
    let coins = positive(Coin::from_proto(&msg.amount.clone().unwrap_or_default())?)?;
    if !msg.burn_from_address.is_empty() {
        acc_address(&msg.burn_from_address).map_err(|e| {
            errors::invalid_address(format!("Invalid burn from address ({})", e.log))
        })?;
    }
    Ok(coins)
}

pub(crate) fn handle_burn(ctx: &mut Context<'_>, msg: &MsgBurn) -> Result<MsgBurnResponse> {
    let coins = validate_burn(msg)?;
    burn(ctx, msg, &coins)?;
    Ok(MsgBurnResponse {})
}

fn check_sender(sender: &str) -> Result<()> {
    acc_address(sender)
        .map(|_| ())
        .map_err(|e| errors::invalid_address(format!("Invalid sender address ({})", e.log)))
}

/// An error that Go makes without a code.
fn plain(log: impl Into<String>) -> SdkError {
    sdk::error::internal(log.into())
}

/// `sdk.ValidateDenom`.
fn validate_denom(denom: &str) -> Result<()> {
    if sdk::coins::is_valid_denom(denom) {
        Ok(())
    } else {
        Err(plain(format!("invalid denom: {denom}")))
    }
}

/// `GetTokenDenom`.
fn token_denom(creator: &str, subdenom: &str) -> Result<String> {
    let rules = DenomRules::for_sdk(crate::SDK_VERSION);
    tokenfactory::create(rules, creator, subdenom).map_err(|e| denom_error(e, creator, subdenom))
}

fn denom_error(e: tokenfactory::Error, creator: &str, subdenom: &str) -> SdkError {
    match e {
        tokenfactory::Error::SubdenomTooLong => {
            let log = format!("subdenom too long, max length is {SUBDENOM_BYTES_MAX} bytes");
            error(8, &log)
        }
        tokenfactory::Error::CreatorTooLong => {
            let log = format!("creator too long, max length is {CREATOR_BYTES_MAX} bytes");
            error(9, &log)
        }
        tokenfactory::Error::InvalidDenom(_) | tokenfactory::Error::InvalidCreator => {
            plain(format!("invalid denom: factory/{creator}/{subdenom}"))
        }
    }
}

/// `MsgCreateDenom.ValidateBasic`. Returns the denom to create.
pub(crate) fn validate_create_denom(msg: &MsgCreateDenom) -> Result<String> {
    check_sender(&msg.sender)?;
    token_denom(&msg.sender, &msg.subdenom).map_err(|e| error(4, "invalid denom").wrap(e.log))
}

fn metadata_key(denom: &str) -> Vec<u8> {
    bank::denom_key(bank::DENOM_METADATA, denom.as_bytes())
}

pub(crate) fn handle_create_denom(
    ctx: &mut Context<'_>,
    msg: &MsgCreateDenom,
) -> Result<MsgCreateDenomResponse> {
    check_sender(&msg.sender)?;
    let denom = register::execute(
        gaia_state::TOKEN_FACTORY_VERSION,
        DenomRules::for_sdk(crate::SDK_VERSION),
        &msg.sender,
        &msg.subdenom,
        &mut Registration(ctx),
    )
    .map_err(|err| match err {
        register::Error::Exists => error(
            2,
            "attempting to create a denom that already exists (has bank metadata)",
        ),
        register::Error::Invalid(e) => {
            let reason = denom_error(e, &msg.sender, &msg.subdenom);
            error(4, "invalid denom").wrap(reason.log)
        }
        register::Error::Native => plain("subdenom already has native supply"),
        register::Error::Keeper(err) => err,
    })?;
    ctx.events.emit(event(
        "create_denom",
        [
            ("creator", msg.sender.clone()),
            ("new_token_denom", denom.clone()),
        ],
    ));
    Ok(MsgCreateDenomResponse {
        new_token_denom: denom,
    })
}

pub(crate) fn validate_update_params(msg: &MsgUpdateParams) -> Result<()> {
    acc_address(&msg.authority).map_err(|e| e.wrap("invalid authority address"))?;
    check_params(&msg.params.clone().unwrap_or_default()).map(|_| ())
}

/// `Params.Validate`.
fn check_params(params: &Params) -> Result<Params> {
    let fee = &params.denom_creation_fee;
    if fee.iter().any(|coin| coin.amount.is_empty()) {
        return Err(crate::params::nil_pointer());
    }
    let fee = Coins::from_proto(fee)?;
    if !fee.is_valid() {
        let log = format!("invalid denom creation fee: {fee}");
        return Err(sdk::error::internal(log));
    }
    Ok(Params {
        denom_creation_fee: fee.to_proto(),
        denom_creation_gas_consume: params.denom_creation_gas_consume,
    })
}

pub(crate) fn update_params(
    ctx: &mut Context<'_>,
    msg: &MsgUpdateParams,
) -> Result<MsgUpdateParamsResponse> {
    crate::params::check_authority(&msg.authority)?;
    let params = check_params(&msg.params.clone().unwrap_or_default())?;
    ctx.set(STORE, [PARAMS_KEY], params.encode_to_vec())?;
    Ok(MsgUpdateParamsResponse {})
}

struct Registration<'a, 'b>(&'a mut Context<'b>);

impl register::Keeper for Registration<'_, '_> {
    type Error = SdkError;
    type Fee = Coins;

    fn has_supply(&mut self, subdenom: &str) -> Result<bool> {
        let key = bank::denom_key(bank::SUPPLY, subdenom.as_bytes());
        self.0.has(x_bank::STORE_KEY, &key)
    }

    fn has_metadata(&mut self, denom: &str) -> Result<bool> {
        Ok(get_metadata(self.0, denom)?.is_some())
    }

    fn cost(&mut self) -> Result<register::Cost<Coins>> {
        let params = get_params(self.0)?;
        let fee = (!params.denom_creation_fee.is_empty())
            .then(|| Coins::from_proto(&params.denom_creation_fee))
            .transpose()?;
        Ok(register::Cost {
            fee,
            gas: params.denom_creation_gas_consume,
            // Gaia enables EnableCommunityPoolFeeFunding.
            community_pool: true,
        })
    }

    fn pay(&mut self, action: FeeAction, creator: &str, fee: &Coins) -> Result<()> {
        match action {
            FeeAction::Fund => {
                x_distribution::keeper::fund_community_pool(self.0, fee, &acc_address(creator)?)
            }
            FeeAction::Debit => {
                x_bank::send_from_account_to_module(self.0, &acc_address(creator)?, STORE, fee)
            }
            FeeAction::Burn => x_bank::burn_coins(self.0, STORE, fee),
        }
    }

    fn consume_gas(&mut self, amount: u64) -> Result<()> {
        let reason = "consume denom creation gas";
        self.0
            .gas
            .consume(amount, reason)
            .map_err(|_| errors::out_of_gas(reason))
    }

    fn install_metadata(&mut self, denom: &str) -> Result<()> {
        let metadata = Metadata {
            denom_units: vec![DenomUnit {
                denom: denom.to_owned(),
                ..DenomUnit::default()
            }],
            base: denom.to_owned(),
            display: denom.to_owned(),
            name: denom.to_owned(),
            symbol: denom.to_owned(),
            ..Metadata::default()
        };
        x_bank::set_denom_metadata(self.0, &metadata)
    }

    fn set_admin(&mut self, denom: &str, admin: &str) -> Result<()> {
        set_admin(self.0, denom, admin)
    }

    fn index(&mut self, creator: &str, denom: &str) -> Result<()> {
        self.0.set(
            STORE,
            layout::creator_key(creator, denom),
            denom.as_bytes().to_vec(),
        )
    }
}

/// `setAuthorityMetadata`.
fn set_admin(ctx: &mut Context<'_>, denom: &str, admin: &str) -> Result<()> {
    let authority = DenomAuthorityMetadata {
        admin: admin.to_owned(),
    };
    ctx.set(STORE, admin_key(denom), authority.encode_to_vec())
}

fn admin_key(denom: &str) -> Vec<u8> {
    layout::authority_key(denom)
}

/// `MsgChangeAdmin.ValidateBasic`.
pub(crate) fn validate_change_admin(msg: &MsgChangeAdmin) -> Result<()> {
    check_sender(&msg.sender)?;
    acc_address(&msg.new_admin)
        .map_err(|e| errors::invalid_address(format!("Invalid address ({})", e.log)))?;
    validate_denom(&msg.denom)?;
    check_denom(&msg.denom)
}

pub(crate) fn handle_change_admin(
    ctx: &mut Context<'_>,
    msg: &MsgChangeAdmin,
) -> Result<MsgChangeAdminResponse> {
    authority::change_admin(
        gaia_state::TOKEN_FACTORY_VERSION,
        &msg.sender,
        &msg.denom,
        &msg.new_admin,
        &mut Registration(ctx),
    )
    .map_err(authority_error)?;
    ctx.events.emit(event(
        "change_admin",
        [
            ("denom", msg.denom.clone()),
            ("new_admin", msg.new_admin.clone()),
        ],
    ));
    Ok(MsgChangeAdminResponse {})
}

/// `MsgSetDenomMetadata.ValidateBasic`.
pub(crate) fn validate_set_denom_metadata(msg: &MsgSetDenomMetadata) -> Result<()> {
    check_sender(&msg.sender)?;
    let metadata = msg.metadata.clone().unwrap_or_default();
    validate_metadata(&metadata)?;
    check_denom(&metadata.base)
}

pub(crate) fn handle_set_denom_metadata(
    ctx: &mut Context<'_>,
    msg: &MsgSetDenomMetadata,
) -> Result<MsgSetDenomMetadataResponse> {
    let metadata = msg.metadata.clone().unwrap_or_default();
    // Gaia enables the metadata capability in its token factory keeper.
    authority::set_metadata(
        gaia_state::TOKEN_FACTORY_VERSION,
        true,
        &msg.sender,
        &metadata,
        &mut Registration(ctx),
    )
    .map_err(authority_error)?;
    ctx.events.emit(event(
        "set_denom_metadata",
        [
            ("denom", metadata.base.clone()),
            ("denom_metadata", metadata_text(&metadata)),
        ],
    ));
    Ok(MsgSetDenomMetadataResponse {})
}

fn bank_record(
    record: &Metadata,
) -> (
    metadata::Record<'_>,
    impl Iterator<Item = metadata::Unit<'_>>,
) {
    let fields = metadata::Metadata {
        name: &record.name,
        symbol: &record.symbol,
        base: &record.base,
        display: &record.display,
    };
    let units = record.denom_units.iter().map(|unit| metadata::Unit {
        denom: &unit.denom,
        exponent: unit.exponent,
        aliases: &unit.aliases,
    });
    let fields = metadata::Record {
        metadata: fields,
        description: &record.description,
        uri: &record.uri,
        uri_hash: &record.uri_hash,
    };
    (fields, units)
}

/// `Metadata.Validate` of x/bank.
fn validate_metadata(record: &Metadata) -> Result<()> {
    let (fields, units) = bank_record(record);
    fields
        .metadata
        .validate(DenomRules::for_sdk(crate::SDK_VERSION), units)
        .map_err(|e| plain(e.to_string()))
}

/// The metadata event attribute in gogoproto compact text.
fn metadata_text(metadata: &Metadata) -> String {
    let (record, units) = bank_record(metadata);
    record.compact_text(units)
}

/// The message server's `Burn` of one coin.
fn burn(ctx: &mut Context<'_>, msg: &MsgBurn, coins: &Coins) -> Result<()> {
    let owner = supply::execute(
        gaia_state::TOKEN_FACTORY_VERSION,
        Action::Burn,
        &msg.sender,
        &msg.burn_from_address,
        &mut Factory { ctx, coins },
    )?;
    ctx.events.emit(event(
        "tf_burn",
        [
            ("burn_from_address", owner.to_owned()),
            ("amount", coins.to_string()),
        ],
    ));
    Ok(())
}

/// `GetAuthorityMetadata`.
fn get_admin(ctx: &mut Context<'_>, denom: &str) -> Result<String> {
    let authority = ctx.get(STORE, &admin_key(denom))?.unwrap_or_default();
    let authority = DenomAuthorityMetadata::decode(authority.as_slice())
        .map_err(|e| errors::logic(e.to_string()))?;
    Ok(authority.admin)
}

fn check_admin(ctx: &mut Context<'_>, denom: &str, sender: &str) -> Result<()> {
    authority::authorize(sender, denom, &mut Registration(ctx)).map_err(authority_error)
}

fn authority_error(err: authority::Error<SdkError>) -> SdkError {
    match err {
        authority::Error::Unauthorized => error(3, "unauthorized account"),
        authority::Error::Capability => not_enabled(),
        authority::Error::Keeper(err) => err,
    }
}

impl authority::Keeper for Registration<'_, '_> {
    type Error = SdkError;

    fn read_admin(&mut self, denom: &str) -> Result<String> {
        get_admin(self.0, denom)
    }

    fn write_admin(&mut self, denom: &str, admin: &str) -> Result<()> {
        set_admin(self.0, denom, admin)
    }
}

impl authority::MetadataKeeper for Registration<'_, '_> {
    type Metadata = Metadata;

    fn validate<'a>(&mut self, record: &'a Metadata) -> Result<&'a str> {
        validate_metadata(record)?;
        Ok(&record.base)
    }

    fn install(&mut self, record: &Metadata) -> Result<()> {
        x_bank::set_denom_metadata(self.0, record)
    }
}

/// The message server's `Mint` of one coin. An empty `recipient` is the sender.
fn mint(ctx: &mut Context<'_>, sender: &str, coins: &Coins, recipient: &str) -> Result<()> {
    let recipient = supply::execute(
        gaia_state::TOKEN_FACTORY_VERSION,
        Action::Mint,
        sender,
        recipient,
        &mut Factory { ctx, coins },
    )?;
    ctx.events.emit(event(
        "tf_mint",
        [
            ("mint_to_address", recipient.to_owned()),
            ("amount", coins.to_string()),
        ],
    ));
    Ok(())
}

// Gaia supplies the bank, authority store and capability configuration.
// The shared message server owns the order of those calls.
struct Factory<'a, 'b> {
    ctx: &'a mut Context<'b>,
    coins: &'a Coins,
}

impl<'a> Factory<'a, '_> {
    fn denom(&self) -> &'a str {
        self.coins.iter().next().map_or("", |coin| &coin.denom)
    }
}

impl supply::Keeper for Factory<'_, '_> {
    type Address = Vec<u8>;
    type Error = SdkError;

    fn check_metadata(&mut self) -> Result<()> {
        let denom = self.denom();
        if get_metadata(self.ctx, denom)?.is_none() {
            return Err(error(10, "denom does not exist").wrap(format!("denom: {}", self.denom())));
        }
        Ok(())
    }

    fn check_admin(&mut self, sender: &str) -> Result<()> {
        let denom = self.denom();
        check_admin(self.ctx, denom, sender)
    }

    fn check_burn_source(&mut self, _: BurnCheck<'_>) -> Result<()> {
        // Gaia disables every explicit source, even the sender.
        Err(not_enabled())
    }

    fn check_denom(&mut self) -> Result<()> {
        check_denom(self.denom())
    }

    fn account(&mut self, action: Action, owner: &str) -> Result<Self::Address> {
        let address = acc_address(owner)?;
        if x_bank::is_blocked(&address) {
            let log = match action {
                Action::Mint => format!(
                    "failed to mint to blocked address: {}",
                    x_auth::bech32(&address)?
                ),
                Action::Burn => format!("failed to burn from blocked address: {owner}"),
            };
            return Err(sdk::error::internal(log));
        }
        Ok(address)
    }

    fn mint(&mut self) -> Result<Self::Address> {
        mint_to_module(self.ctx, self.coins)
    }

    fn credit(&mut self, module: &Self::Address, recipient: &Self::Address) -> Result<()> {
        x_bank::send_coins(self.ctx, module, recipient, self.coins)
    }

    fn debit(&mut self, source: &Self::Address) -> Result<()> {
        let module = module_account(self.ctx, STORE, x_auth::BURNER)?;
        x_bank::send_coins(self.ctx, source, &module, self.coins)
    }

    fn burn(&mut self) -> Result<()> {
        burn_from_module(self.ctx, STORE, self.coins)
    }
}

/// `DeconstructDenom`: `factory/{creator}/{subdenom}`.
fn check_denom(denom: &str) -> Result<()> {
    match tokenfactory::parts(denom) {
        Some((creator, _)) if acc_address(creator).is_ok() => Ok(()),
        _ => Err(error(4, "invalid denom").wrap(denom)),
    }
}

/// The address of a module's account, which is created on its first use.
fn module_account(ctx: &mut Context<'_>, module: &str, permission: &str) -> Result<Vec<u8>> {
    let account = x_auth::get_module_account(ctx, module)?;
    if !account.is_some_and(|account| account.permissions.iter().any(|p| p == permission)) {
        // `MintCoins` and `BurnCoins` panic.
        return Err(sdk::error::go_panic(format!(
            "module account {module} does not have permissions to {} tokens",
            permission.trim_end_matches("er")
        )));
    }
    Ok(x_auth::module_address(module))
}

/// `BurnCoins`.
fn burn_from_module(ctx: &mut Context<'_>, module: &str, coins: &Coins) -> Result<()> {
    let address = module_account(ctx, module, x_auth::BURNER)?;
    x_bank::sub_unlocked_coins(ctx, &address, coins)?;
    x_bank::change_supply(ctx, cosmos_sdk_coins::bank::SupplyChange::Burn, coins)?;
    ctx.events.emit(event(
        "burn",
        [
            ("burner", x_auth::bech32(&address)?),
            ("amount", coins.to_string()),
        ],
    ));
    Ok(())
}

/// `MintCoins`.
fn mint_to_module(ctx: &mut Context<'_>, coins: &Coins) -> Result<Vec<u8>> {
    let address = module_account(ctx, STORE, x_auth::MINTER)?;
    x_bank::add_coins(ctx, &address, coins)?;
    x_bank::change_supply(ctx, cosmos_sdk_coins::bank::SupplyChange::Mint, coins)?;
    ctx.events.emit(event(
        "coinbase",
        [
            ("minter", x_auth::bech32(&address)?),
            ("amount", coins.to_string()),
        ],
    ));
    Ok(address)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use celestia_proto::cosmos::auth::v1beta1::{BaseAccount, ModuleAccount};
    use sdk::store::{Kind, MultiStore};
    use sdk::{ExecMode, Header};

    use serde_json::Value;

    use super::*;

    const CONTRACT: [u8; 32] = [7; 32];
    const RECIPIENT: [u8; 20] = [2; 20];

    /// Runs `check` where the contract is the admin of the denom it is given.
    fn with_denom(check: impl FnOnce(&mut Context<'_>, &str)) {
        crate::configure_shared_crates().unwrap();
        sdk::version::set_app_version(12);
        let mut stores = MultiStore::new();
        let stores_used = [
            STORE,
            x_auth::STORE_KEY,
            x_bank::STORE_KEY,
            x_distribution::STORE_KEY,
        ];
        for store in stores_used {
            stores.mount(store, Kind::Iavl).unwrap();
        }
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        let account = ModuleAccount {
            base_account: Some(BaseAccount {
                address: x_auth::bech32(&x_auth::module_address(STORE)).unwrap(),
                account_number: 1_000,
                ..BaseAccount::default()
            }),
            name: STORE.into(),
            permissions: vec!["minter".into(), "burner".into()],
        };
        x_auth::set_account(ctx, &x_auth::Account::Module(account)).unwrap();
        let admin = x_auth::bech32(&CONTRACT).unwrap();
        let denom = format!("factory/{admin}/share");
        ctx.set(x_bank::STORE_KEY, metadata_key(&denom), vec![])
            .unwrap();
        let authority = DenomAuthorityMetadata { admin };
        let key = format!("denoms|{denom}|authoritymetadata").into_bytes();
        ctx.set(STORE, key, authority.encode_to_vec()).unwrap();
        check(ctx, &denom);
    }

    /// Dispatches a message that asks something.
    fn dispatch(ctx: &mut Context<'_>, contract: &[u8], message: Value) -> Result<Vec<u8>> {
        let answer = super::dispatch(ctx, contract, message.to_string().as_bytes())?;
        Ok(answer.unwrap())
    }

    fn message(denom: &str, amount: &str, to: &[u8]) -> Value {
        serde_json::json!({ "mint_tokens": {
            "denom": denom, "amount": amount, "mint_to_address": x_auth::bech32(to).unwrap(),
        }})
    }

    fn balance(ctx: &mut Context<'_>, address: &[u8], denom: &str) -> Int {
        x_bank::get_balance(ctx, address, denom).unwrap().amount
    }

    #[test]
    fn burn_recovery_includes_the_full_coin() {
        with_denom(|ctx, denom| {
            let amount = Coins(vec![Coin::new(denom, 10)]);
            mint_to_module(ctx, &amount).unwrap();
            x_bank::set_supply(ctx, &Coin::new(denom, 7)).unwrap();
            let error = sdk::error::recover(|| burn_from_module(ctx, STORE, &amount)).unwrap_err();
            assert!(error.is_panic());
            assert_eq!(error.log, format!("negative coin amount: -3{denom}"));
            assert_eq!(
                x_bank::get_supply(ctx, denom).unwrap().amount,
                Int::from_u64(7)
            );
        });
    }

    #[test]
    fn mints_to_a_recipient() {
        with_denom(|ctx, denom| {
            dispatch(ctx, &CONTRACT, message(denom, "5", &RECIPIENT)).unwrap();
            assert_eq!(balance(ctx, &RECIPIENT, denom), Int::from_u64(5));
            assert_eq!(balance(ctx, &CONTRACT, denom), Int::zero());
            let supply = x_bank::get_supply(ctx, denom).unwrap();
            assert_eq!(supply.amount, Int::from_u64(5));
        });
    }

    #[test]
    fn leaves_tokens_for_a_blocked_recipient_with_the_contract() {
        with_denom(|ctx, denom| {
            let blocked = x_auth::module_address("distribution");
            dispatch(ctx, &CONTRACT, message(denom, "5", &blocked)).unwrap();
            assert_eq!(balance(ctx, &CONTRACT, denom), Int::from_u64(5));
            assert_eq!(balance(ctx, &blocked, denom), Int::zero());
        });
    }

    #[test]
    fn refuses_what_the_module_refuses() {
        with_denom(|ctx, denom| {
            let mut code = |contract: &[u8], denom: &str, amount: &str| {
                let message = message(denom, amount, &RECIPIENT);
                let error = dispatch(ctx, contract, message).unwrap_err();
                (error.codespace, error.code)
            };
            assert_eq!(code(&RECIPIENT, denom, "5"), (STORE, 3));
            assert_eq!(code(&CONTRACT, "uatom", "5"), (STORE, 10));
            assert_eq!(code(&CONTRACT, denom, "0"), ("sdk", 10));
            assert!(crate::UNSUPPORTED.take().is_none());
        });
    }

    #[test]
    fn factory_mint_checks_the_recipient_after_the_module_credit() {
        with_denom(|ctx, denom| {
            let module = x_auth::module_address(STORE);
            let blocked = x_auth::module_address("distribution");
            let message = MsgMint {
                sender: x_auth::bech32(&CONTRACT).unwrap(),
                amount: Some(Coin::new(denom, 7).to_proto()),
                mint_to_address: x_auth::bech32(&blocked).unwrap(),
            };
            ctx.events.take();
            assert!(handle_mint(ctx, &message).is_err());
            // This is the message cache before rollback by the caller.
            assert_eq!(balance(ctx, &module, denom), Int::from_u64(7));
            assert_eq!(balance(ctx, &blocked, denom), Int::zero());
            assert_eq!(
                x_bank::get_supply(ctx, denom).unwrap().amount,
                Int::from_u64(7)
            );
            let events = ctx.events.take();
            assert!(events.iter().any(|e| e.r#type == "coinbase"));
            assert!(!events.iter().any(|e| e.r#type == "tf_mint"));
        });
    }

    #[test]
    fn factory_burn_checks_the_admin_before_the_capability() {
        with_denom(|ctx, denom| {
            let mut message = MsgBurn {
                sender: x_auth::bech32(&RECIPIENT).unwrap(),
                amount: Some(Coin::new(denom, 1).to_proto()),
                burn_from_address: x_auth::bech32(&CONTRACT).unwrap(),
            };
            assert_eq!(handle_burn(ctx, &message).unwrap_err().code, 3);
            message.sender.clone_from(&message.burn_from_address);
            assert_eq!(handle_burn(ctx, &message).unwrap_err().code, 11);
            assert_eq!(x_bank::get_supply(ctx, denom).unwrap().amount, Int::zero());
        });
    }

    // Basic validation still runs before the Hub's disabled capability.
    #[test]
    fn force_transfer_validates_both_endpoints_before_the_capability() {
        with_denom(|ctx, denom| {
            let user = x_auth::bech32(&RECIPIENT).unwrap();
            let mut msg = MsgForceTransfer {
                sender: "invalid".into(),
                amount: Some(Coin::new(denom, 5).to_proto()),
                transfer_from_address: "invalid".into(),
                transfer_to_address: "invalid".into(),
            };
            let error = validate_force_transfer(&msg).unwrap_err();
            assert!(
                error.log.starts_with("Invalid sender address ("),
                "{error:?}"
            );
            msg.sender.clone_from(&user);
            let error = validate_force_transfer(&msg).unwrap_err();
            assert!(error.log.starts_with("Invalid from address ("), "{error:?}");
            msg.transfer_from_address = user;
            let error = validate_force_transfer(&msg).unwrap_err();
            assert!(error.log.starts_with("Invalid to address ("), "{error:?}");
            msg.transfer_to_address = x_auth::bech32(&CONTRACT).unwrap();
            validate_force_transfer(&msg).unwrap();
            // The sender is not the current admin. The capability check wins.
            let error = handle_force_transfer(ctx, &msg).unwrap_err();
            assert_eq!(error.code, 11);
            assert_eq!(error.log, not_enabled().log);
        });
    }

    #[test]
    fn mints_with_the_protobuf_message() {
        with_denom(|ctx, denom| {
            let mut message = MsgMint {
                sender: x_auth::bech32(&CONTRACT).unwrap(),
                amount: Some(Coin::new(denom, 5).to_proto()),
                mint_to_address: x_auth::bech32(&RECIPIENT).unwrap(),
            };
            handle_mint(ctx, &message).unwrap();
            assert_eq!(balance(ctx, &RECIPIENT, denom), Int::from_u64(5));
            message.mint_to_address = String::new();
            handle_mint(ctx, &message).unwrap();
            assert_eq!(balance(ctx, &CONTRACT, denom), Int::from_u64(5));

            // Unlike with the contract's own message, this is an error.
            let blocked = x_auth::module_address("distribution");
            message.mint_to_address = x_auth::bech32(&blocked).unwrap();
            assert!(handle_mint(ctx, &message).is_err());
            message.mint_to_address = "cosmos1".into();
            assert_eq!(validate_mint(&message).unwrap_err().code, 7);
        });
    }

    #[test]
    fn factory_uses_the_bank_metadata_lookup_for_creation_and_mint() {
        with_denom(|ctx, denom| {
            let creator = x_auth::bech32(&CONTRACT).unwrap();
            let create = MsgCreateDenom {
                sender: creator.clone(),
                subdenom: "share".into(),
            };
            // A valid, empty protobuf record still counts as present.
            assert_eq!(handle_create_denom(ctx, &create).unwrap_err().code, 2);

            // GetDenomMetaData reports a failed decode as absent.
            ctx.set(x_bank::STORE_KEY, metadata_key(denom), vec![0x80])
                .unwrap();
            assert!(get_metadata(ctx, denom).unwrap().is_none());
            let mint = MsgMint {
                sender: creator.clone(),
                amount: Some(Coin::new(denom, 5).to_proto()),
                mint_to_address: x_auth::bech32(&RECIPIENT).unwrap(),
            };
            assert_eq!(handle_mint(ctx, &mint).unwrap_err().code, 10);
            let registered = handle_create_denom(ctx, &create).unwrap();
            assert_eq!(registered.new_token_denom, denom);
            let metadata = get_metadata(ctx, denom).unwrap().unwrap();
            assert_eq!(metadata.denom_units.len(), 1);
            assert_eq!(metadata.denom_units[0].exponent, 0);
            assert_eq!(metadata.base, denom);
            assert_eq!(metadata.display, denom);
            assert_eq!(metadata.name, denom);
            assert_eq!(metadata.symbol, denom);
            check_admin(ctx, denom, &creator).unwrap();
            handle_mint(ctx, &mint).unwrap();
            assert_eq!(balance(ctx, &RECIPIENT, denom), Int::from_u64(5));
        });
    }

    #[test]
    fn creates_denoms_for_a_fee() {
        with_denom(|ctx, denom| {
            let creator = x_auth::bech32(&RECIPIENT).unwrap();
            let params = Params {
                denom_creation_fee: vec![Coin::new("uatom", 10).to_proto()],
                denom_creation_gas_consume: 2_000_000,
            };
            ctx.set(STORE, [PARAMS_KEY], params.encode_to_vec())
                .unwrap();
            x_distribution::store::set_fee_pool(ctx, &sdk::dec_coins::DecCoins::default()).unwrap();
            let mut msg = MsgCreateDenom {
                sender: creator.clone(),
                subdenom: "a/b".into(),
            };
            assert_eq!(handle_create_denom(ctx, &msg).unwrap_err().code, 5);
            x_bank::set_balance(ctx, &RECIPIENT, &Coin::new("uatom", 15)).unwrap();
            let before = ctx.gas.consumed();
            let created = handle_create_denom(ctx, &msg).unwrap().new_token_denom;
            assert!(ctx.gas.consumed() - before > 2_000_000);
            assert_eq!(created, format!("factory/{creator}/a/b"));
            assert_eq!(balance(ctx, &RECIPIENT, "uatom"), Int::from_u64(5));
            let pool = x_distribution::store::get_fee_pool(ctx).unwrap();
            assert_eq!(pool.truncate_decimal().unwrap().0.to_string(), "10uatom");
            check_admin(ctx, &created, &creator).unwrap();
            let key = format!("creator|{creator}|{created}");
            let stored = ctx.get(STORE, key.as_bytes()).unwrap();
            assert_eq!(stored, Some(created.into_bytes()));

            assert_eq!(handle_create_denom(ctx, &msg).unwrap_err().code, 2);
            for subdenom in ["not valid", &"x".repeat(45)] {
                msg.subdenom = subdenom.into();
                assert_eq!(validate_create_denom(&msg).unwrap_err().code, 4);
            }
            assert_ne!(denom, msg.subdenom);
        });
    }

    #[test]
    fn contracts_create_denoms_with_json() {
        with_denom(|ctx, denom| {
            let contract = x_auth::bech32(&CONTRACT).unwrap();
            let params = Params {
                denom_creation_fee: vec![],
                denom_creation_gas_consume: 0,
            };
            ctx.set(STORE, [PARAMS_KEY], params.encode_to_vec())
                .unwrap();
            let created = format!("factory/{contract}/new");
            let metadata = serde_json::json!({
                "description": null,
                "denom_units": [{ "denom": created, "exponent": 0, "aliases": null }],
                "display": created, "name": "New", "symbol": "NEW",
            });
            let message = serde_json::json!({
                "create_denom": { "subdenom": "new", "metadata": metadata },
            });
            let data = dispatch(ctx, &CONTRACT, message).unwrap();
            let response = MsgCreateDenomResponse::decode(&*data).unwrap();
            assert_eq!(response.new_token_denom, created);
            let stored = ctx.get(x_bank::STORE_KEY, &metadata_key(&created)).unwrap();
            let stored = Metadata::decode(&*stored.unwrap()).unwrap();
            assert_eq!((stored.base, &*stored.symbol), (created, "NEW"));

            let mut set = serde_json::json!({
                "set_metadata": { "denom": denom, "metadata": metadata },
            });
            let error = dispatch(ctx, &RECIPIENT, set.clone()).unwrap_err();
            assert!(error.log.contains("only admin can set metadata"));
            set["set_metadata"]["metadata"]["base"] = "other".into();
            let error = dispatch(ctx, &CONTRACT, set).unwrap_err();
            assert!(error.log.contains("Base must be the same as denom"));

            let recipient = x_auth::bech32(&RECIPIENT).unwrap();
            let change = serde_json::json!({
                "change_admin": { "denom": denom, "new_admin_address": recipient },
            });
            assert!(dispatch(ctx, &CONTRACT, change).unwrap().is_empty());
            check_admin(ctx, denom, &recipient).unwrap();

            let force = serde_json::json!({ "force_transfer": {
                "denom": denom, "amount": "1", "from_address": contract, "to_address": recipient,
            }});
            let error = dispatch(ctx, &CONTRACT, force).unwrap_err();
            assert_eq!((error.codespace, error.code), (STORE, 11));
        });
    }

    #[test]
    fn contracts_burn_their_coins() {
        with_denom(|ctx, _| {
            let address = x_auth::module_address("wasm");
            let account = ModuleAccount {
                base_account: Some(BaseAccount {
                    address: x_auth::bech32(&address).unwrap(),
                    account_number: 1_001,
                    ..BaseAccount::default()
                }),
                name: "wasm".into(),
                permissions: vec!["burner".into()],
            };
            x_auth::set_account(ctx, &x_auth::Account::Module(account)).unwrap();
            x_bank::set_balance(ctx, &CONTRACT, &Coin::new("uatom", 15)).unwrap();
            x_bank::set_supply(ctx, &Coin::new("uatom", 100)).unwrap();
            burn_coins(ctx, &CONTRACT, &Coins(vec![Coin::new("uatom", 5)])).unwrap();
            assert_eq!(balance(ctx, &CONTRACT, "uatom"), Int::from_u64(10));
            assert_eq!(balance(ctx, &address, "uatom"), Int::from_u64(0));
            let supply = x_bank::get_supply(ctx, "uatom").unwrap();
            assert_eq!(supply.amount, Int::from_u64(95));
            let error = burn_coins(ctx, &CONTRACT, &Coins::new()).unwrap_err();
            assert_eq!((error.codespace, error.code), ("wasm", 12));
        });
    }

    #[test]
    fn only_the_admin_changes_the_admin() {
        with_denom(|ctx, denom| {
            let [old, new] =
                [&CONTRACT[..], &RECIPIENT].map(|address| x_auth::bech32(address).unwrap());
            let msg = MsgChangeAdmin {
                sender: old.clone(),
                denom: denom.into(),
                new_admin: new.clone(),
            };
            validate_change_admin(&msg).unwrap();
            handle_change_admin(ctx, &msg).unwrap();
            check_admin(ctx, denom, &new).unwrap();
            assert_eq!(handle_change_admin(ctx, &msg).unwrap_err().code, 3);
            let mut other = msg.clone();
            other.denom = "uatom".into();
            assert_eq!(validate_change_admin(&other).unwrap_err().code, 4);
            other.new_admin = String::new();
            assert_eq!(validate_change_admin(&other).unwrap_err().code, 7);
        });
    }

    #[test]
    fn metadata_keeps_the_bank_validation_error_order() {
        let unit = DenomUnit {
            denom: "uatom".into(),
            exponent: 1,
            aliases: vec!["a".into(), "a".into()],
        };
        let mut m = Metadata {
            base: "uatom".into(),
            display: "uatom".into(),
            name: "Atom".into(),
            symbol: "ATOM".into(),
            denom_units: vec![unit],
            ..Metadata::default()
        };
        assert_eq!(
            validate_metadata(&m).unwrap_err().log,
            "the exponent for base denomination unit uatom must be 0"
        );
        m.denom_units[0].exponent = 0;
        assert_eq!(
            validate_metadata(&m).unwrap_err().log,
            "duplicate denomination unit alias a"
        );
        m.denom_units[0].aliases = vec!["\u{2003}".into()];
        assert_eq!(
            validate_metadata(&m).unwrap_err().log,
            "alias for denom unit uatom cannot be blank"
        );
    }

    #[test]
    fn sets_metadata() {
        with_denom(|ctx, denom| {
            let unit = |denom: &str, exponent| DenomUnit {
                denom: denom.into(),
                exponent,
                aliases: vec![],
            };
            let metadata = Metadata {
                description: "The \"share\"\né".into(),
                denom_units: vec![unit(denom, 0), unit("share", 6)],
                base: denom.into(),
                display: "share".into(),
                name: "Share".into(),
                symbol: "SHARE".into(),
                ..Metadata::default()
            };
            let msg = MsgSetDenomMetadata {
                sender: x_auth::bech32(&CONTRACT).unwrap(),
                metadata: Some(metadata.clone()),
            };
            validate_set_denom_metadata(&msg).unwrap();
            handle_set_denom_metadata(ctx, &msg).unwrap();
            // As in mainnet block 34404259.
            let expected = format!(
                r#"description:"The \"share\"\n\303\251" denom_units:<denom:"{denom}" > denom_units:<denom:"share" exponent:6 > base:"{denom}" display:"share" name:"Share" symbol:"SHARE" "#
            );
            let event = ctx.events.take().pop().unwrap();
            assert_eq!(event.attributes[1].value, expected);

            let changes: [fn(&mut Metadata); 6] = [
                |m| m.name = " ".into(),
                |m| m.symbol = String::new(),
                |m| m.display = "other".into(),
                |m| m.denom_units.reverse(),
                |m| m.denom_units[1].exponent = 0,
                |m| m.denom_units[1].aliases = vec!["a".into(), "a".into()],
            ];
            for change in changes {
                let mut metadata = metadata.clone();
                change(&mut metadata);
                assert_eq!(validate_metadata(&metadata).unwrap_err().code, 1);
            }
        });
    }

    #[test]
    fn refuses_incomplete_messages() {
        with_denom(|ctx, denom| {
            let incomplete = serde_json::json!({ "burn_tokens": { "denom": denom } });
            let other = serde_json::json!({ "force_transfer": { "denom": denom } });
            for message in [incomplete, other] {
                assert!(dispatch(ctx, &CONTRACT, message).is_err());
                assert!(crate::UNSUPPORTED.take().is_none());
            }
        });
    }

    #[test]
    fn burns_the_tokens_of_the_admin() {
        with_denom(|ctx, denom| {
            dispatch(ctx, &CONTRACT, message(denom, "5", &CONTRACT)).unwrap();
            let burn = |amount: &str, from: &str| {
                serde_json::json!({ "burn_tokens": {
                    "denom": denom, "amount": amount, "burn_from_address": from,
                }})
            };
            ctx.events.take();
            dispatch(ctx, &CONTRACT, burn("2", "")).unwrap();
            let kinds: Vec<_> = ctx.events.take().into_iter().map(|e| e.r#type).collect();
            // As in mainnet block 34395139, but for `message`, which is not
            // kept of a contract's messages.
            let expected = [
                "coin_spent",
                "coin_received",
                "transfer",
                "message",
                "coin_spent",
                "burn",
                "tf_burn",
            ];
            assert_eq!(kinds, expected);

            let mut msg = MsgBurn {
                sender: x_auth::bech32(&CONTRACT).unwrap(),
                amount: Some(Coin::new(denom, 1).to_proto()),
                burn_from_address: String::new(),
            };
            handle_burn(ctx, &msg).unwrap();
            assert_eq!(balance(ctx, &CONTRACT, denom), Int::from_u64(2));
            assert_eq!(
                balance(ctx, &x_auth::module_address(STORE), denom),
                Int::zero()
            );
            let supply = x_bank::get_supply(ctx, denom).unwrap();
            assert_eq!(supply.amount, Int::from_u64(2));

            let own = x_auth::bech32(&CONTRACT).unwrap();
            let mut code = |contract: &[u8], message| {
                let error = dispatch(ctx, contract, message).unwrap_err();
                (error.codespace, error.code)
            };
            assert_eq!(code(&CONTRACT, burn("1", &own)), (STORE, 11));
            assert_eq!(code(&RECIPIENT, burn("1", "")), (STORE, 3));
            assert_eq!(code(&CONTRACT, burn("0", "")), ("sdk", 10));
            assert_eq!(code(&CONTRACT, burn("3", "")), ("sdk", 5));
            assert!(crate::UNSUPPORTED.take().is_none());
            msg.burn_from_address = "cosmos1".into();
            assert_eq!(validate_burn(&msg).unwrap_err().code, 7);
        });
    }
}
