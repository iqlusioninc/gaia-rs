//! `x/tokenfactory`: tokens that contracts mint.

use celestia_proto::cosmos::base::v1beta1::Coin as ProtoCoin;
use math::Int;
use prost::{Message, Name};
use sdk::coins::{Coin, Coins};
use sdk::error::sdk as errors;
use sdk::event::event;
use sdk::{Context, Result, SdkError};
use serde::Deserialize;
use serde_json::Value;
use x_auth::Account;
use x_transfer::relay::acc_address;

use crate::{tx, unsupported};

const STORE: &str = "tokenfactory";
/// `DenomMetadataPrefix` of x/bank.
const BANK_METADATA_KEY: u8 = 1;

/// The `TokenFactoryMsg` of the module's bindings. Go's decoder accepts more
/// than this one does; what this one refuses is not supported.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ContractMessage {
    MintTokens(MintTokens),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MintTokens {
    denom: String,
    amount: String,
    mint_to_address: String,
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

names!(MsgMint MsgMintResponse);

fn error(code: u32, log: &str) -> SdkError {
    SdkError::new(STORE, code, log)
}

/// Executes a contract's `custom` message.
pub(crate) fn dispatch(ctx: &mut Context<'_>, contract: &[u8], message: Value) -> Result<()> {
    let kind = crate::wasm::messages::kind(&message);
    let message = serde_json::from_value(message)
        .map_err(|e| unsupported(&format!("a contract's message of the kind {kind} ({e})")))?;
    match message {
        ContractMessage::MintTokens(message) => {
            mint_tokens(ctx, contract, &message).map_err(|e| e.wrap("perform mint"))
        }
    }
}

/// `PerformMint`: mints to the contract, which sends the tokens on.
fn mint_tokens(ctx: &mut Context<'_>, contract: &[u8], message: &MintTokens) -> Result<()> {
    let recipient =
        acc_address(&message.mint_to_address).map_err(|e| e.wrap("address from bech32"))?;
    if tx::is_disputed(&recipient) {
        return Err(unsupported("tokens minted to a module account"));
    }
    let amount = Int::parse(&message.amount)
        .map_err(|e| unsupported(&format!("the amount {} ({e})", message.amount)))?;
    let coins = mintable(Coin::with_amount(message.denom.clone(), amount))?;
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

/// The coin as `Coins`, if tokens may be minted in that amount.
fn mintable(coin: Coin) -> Result<Coins> {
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
    mintable(Coin::from_proto(&msg.amount.clone().unwrap_or_default())?)
}

pub(crate) fn handle_mint(ctx: &mut Context<'_>, msg: &MsgMint) -> Result<MsgMintResponse> {
    let coins = validate_mint(msg)?;
    mint(ctx, &msg.sender, &coins, &msg.mint_to_address)?;
    Ok(MsgMintResponse {})
}

/// The message server's `Mint` of one coin. An empty `recipient` is the sender.
fn mint(ctx: &mut Context<'_>, sender: &str, coins: &Coins, recipient: &str) -> Result<()> {
    let denom = coins.iter().next().map_or("", |coin| &coin.denom);
    let metadata = [&[BANK_METADATA_KEY], denom.as_bytes()].concat();
    if ctx.get(x_bank::STORE_KEY, &metadata)?.is_none() {
        return Err(error(10, "denom does not exist").wrap(format!("denom: {denom}")));
    }
    let authority = format!("denoms|{denom}|authoritymetadata");
    let authority = ctx.get(STORE, authority.as_bytes())?.unwrap_or_default();
    let authority = DenomAuthorityMetadata::decode(authority.as_slice())
        .map_err(|e| errors::logic(e.to_string()))?;
    if authority.admin != sender {
        return Err(error(3, "unauthorized account"));
    }
    check_denom(denom)?;

    let recipient = if recipient.is_empty() {
        sender
    } else {
        recipient
    };
    let module = mint_to_module(ctx, coins)?;
    let address = acc_address(recipient)?;
    if tx::is_disputed(&address) {
        return Err(unsupported("tokens minted to a module account"));
    }
    if x_bank::is_blocked(&address) {
        return Err(sdk::error::internal(format!(
            "failed to mint to blocked address: {}",
            x_auth::bech32(&address)?
        )));
    }
    x_bank::send_coins(ctx, &module, &address, coins)?;
    ctx.events.emit(event(
        "tf_mint",
        [
            ("mint_to_address", recipient.to_owned()),
            ("amount", coins.to_string()),
        ],
    ));
    Ok(())
}

/// `DeconstructDenom`: `factory/{creator}/{subdenom}`.
fn check_denom(denom: &str) -> Result<()> {
    let parts: Vec<&str> = denom.splitn(3, '/').collect();
    match parts.as_slice() {
        ["factory", creator, _] if acc_address(creator).is_ok() => Ok(()),
        _ => Err(error(4, "invalid denom").wrap(denom)),
    }
}

/// `MintCoins`. The shared one does not know this module's account.
fn mint_to_module(ctx: &mut Context<'_>, coins: &Coins) -> Result<Vec<u8>> {
    let address = x_auth::module_address(STORE);
    let account = x_auth::get_account(ctx, &address)?;
    let may_mint = matches!(
        account,
        Some(Account::Module(account)) if account.permissions.iter().any(|p| p == x_auth::MINTER)
    );
    if !may_mint {
        return Err(unsupported("the first use of tokenfactory's account"));
    }
    x_bank::add_coins(ctx, &address, coins)?;
    for coin in coins {
        let supply = x_bank::get_supply(ctx, &coin.denom)?.amount;
        let supply = supply
            .checked_add(&coin.amount)
            .map_err(sdk::coins::add_panic)?;
        x_bank::set_supply(ctx, &Coin::with_amount(coin.denom.clone(), supply))?;
    }
    ctx.events.emit(event(
        "coinbase",
        [
            ("minter", x_auth::bech32(&address)?),
            ("amount", coins.to_string()),
        ],
    ));
    Ok(address.to_vec())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use celestia_proto::cosmos::auth::v1beta1::{BaseAccount, ModuleAccount};
    use sdk::store::{Kind, MultiStore};
    use sdk::{ExecMode, Header};

    use super::*;

    const CONTRACT: [u8; 32] = [7; 32];
    const RECIPIENT: [u8; 20] = [2; 20];

    /// Runs `check` where the contract is the admin of the denom it is given.
    fn with_denom(check: impl FnOnce(&mut Context<'_>, &str)) {
        crate::configure_shared_crates().unwrap();
        sdk::version::set_app_version(12);
        let mut stores = MultiStore::new();
        for store in [STORE, x_auth::STORE_KEY, x_bank::STORE_KEY] {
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
        x_auth::set_account(ctx, &Account::Module(account)).unwrap();
        let admin = x_auth::bech32(&CONTRACT).unwrap();
        let denom = format!("factory/{admin}/share");
        let metadata = [&[BANK_METADATA_KEY], denom.as_bytes()].concat();
        ctx.set(x_bank::STORE_KEY, metadata, vec![]).unwrap();
        let authority = DenomAuthorityMetadata { admin };
        let key = format!("denoms|{denom}|authoritymetadata").into_bytes();
        ctx.set(STORE, key, authority.encode_to_vec()).unwrap();
        check(ctx, &denom);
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
    fn stops_at_other_messages() {
        with_denom(|ctx, denom| {
            let burn = serde_json::json!({ "burn_tokens": { "denom": denom } });
            assert!(dispatch(ctx, &CONTRACT, burn).is_err());
            assert!(crate::UNSUPPORTED.take().is_some());
        });
    }
}
