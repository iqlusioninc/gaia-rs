//! Grants for contracts and `MsgExec` of contract messages, which the shared
//! x/authz does not know.

use gojson::Kind;
use std::collections::BTreeSet;

use celestia_proto::Any;
use celestia_proto::cosmos::authz::v1beta1::{
    GenericAuthorization, MsgExec, MsgExecResponse, MsgGrant, MsgGrantResponse,
};
use celestia_proto::cosmos::base::v1beta1::Coin;
use cosmwasm_std::Checksum;
use prost::{Message, Name};
use sdk::coins::{Coin as SdkCoin, Coins, new_coins_go, raw_coins_validate};
use sdk::error::sdk as errors;
use sdk::router::MsgRouter;
use sdk::{Context, Result, SdkError};
use x_authz::Authorization;
use x_authz::errors as authz_errors;

use super::json::check_json;
use super::manage::{AccessConfig, MsgMigrateContract, MsgStoreCode};
use super::{MsgExecuteContract, gzip, is_wasm_message, name, parse_address, wasm_error};
use crate::router::{Router, decode};
use crate::unsupported;

const CALLS: &str = "/cosmwasm.wasm.v1.ContractExecutionAuthorization";
const MIGRATIONS: &str = "/cosmwasm.wasm.v1.ContractMigrationAuthorization";
const STORING: &str = "/cosmwasm.wasm.v1.StoreCodeAuthorization";

/// The type of the messages that one of wasmd's authorizations is for.
fn authorized_message(type_url: &str) -> Option<String> {
    match type_url {
        CALLS => Some(MsgExecuteContract::type_url()),
        MIGRATIONS => Some(MsgMigrateContract::type_url()),
        STORING => Some(MsgStoreCode::type_url()),
        _ => None,
    }
}

/// x/authz's `Grant`.
pub(crate) fn grant(
    ctx: &mut Context<'_>,
    router: &Router<'_>,
    msg: &MsgGrant,
) -> Result<MsgGrantResponse> {
    let grant = msg.grant.clone().unwrap_or_default();
    let Some(authorization) = &grant.authorization else {
        return x_authz::handle_grant(ctx, router, msg);
    };
    let Some(message) = authorized_message(&authorization.type_url) else {
        if authorization.type_url.starts_with("/cosmwasm.") {
            return Err(unsupported(&authorization.type_url));
        }
        return x_authz::handle_grant(ctx, router, msg);
    };
    if gostr::equal_fold(&msg.grantee, &msg.granter) {
        return Err(authz_errors::grantee_is_granter());
    }
    let grantee = address(&msg.grantee, "grantee")?;
    let granter = address(&msg.granter, "granter")?;
    if authorization.type_url == STORING {
        decode::<StoreCodeAuthorization>(authorization)?.validate()?;
    } else {
        decode::<ContractAuthorization>(authorization)?.validate()?;
    }
    if x_auth::get_account(ctx, &grantee)?.is_none() {
        if x_bank::is_blocked(&grantee) {
            return Err(errors::unauthorized(format!(
                "{} is not allowed to receive funds",
                gostr::from_go_bytes(&grantee)
            )));
        }
        let account = x_auth::new_account_with_address(ctx, &grantee)?;
        x_auth::set_account(ctx, &account)?;
    }
    // Only the type of the message is taken from this one.
    let any_call = Authorization::Generic(GenericAuthorization { msg: message });
    x_authz::save_grant(
        ctx,
        &grantee,
        &granter,
        &any_call,
        grant.expiration.as_ref(),
        Some(authorization),
    )?;
    Ok(MsgGrantResponse {})
}

fn address(text: &str, whose: &str) -> Result<Vec<u8>> {
    sdk::address::acc_codec_to_bytes(text)
        .map_err(|e| errors::invalid_address(format!("invalid {whose} address: {}", e.log)))
}

/// x/authz's `Exec`.
pub(crate) fn exec(
    ctx: &mut Context<'_>,
    router: &Router<'_>,
    msg: &MsgExec,
) -> Result<MsgExecResponse> {
    if !msg.grantee.is_empty() && msg.msgs.iter().any(|m| m.type_url.is_empty()) {
        address(&msg.grantee, "grantee")?;
        let log = "messages contains *types.Any which is not a sdk.MsgRequest";
        return Err(sdk::error::sdk::invalid_request(log));
    }
    if !msg.msgs.iter().any(|m| is_wasm_message(&m.type_url)) {
        return x_authz::handle_exec(ctx, router, msg);
    }
    if msg.grantee.is_empty() {
        return Err(sdk::error::internal("empty address string is not allowed"));
    }
    let grantee = address(&msg.grantee, "grantee")?;
    for (i, message) in msg.msgs.iter().enumerate() {
        router
            .validate_basic(message)
            .map_err(|e| e.wrap(format!("msg {i}")))?;
    }
    let mut results = vec![];
    for (i, message) in msg.msgs.iter().enumerate() {
        if !is_wasm_message(&message.type_url) {
            results.push(x_authz::dispatch_action(ctx, router, &grantee, i, message)?);
            continue;
        }
        let signers = x_ante::txview::msg_signers(message)?;
        let [granter] = signers.as_slice() else {
            return Err(authz_errors::authorization_num_of_signers());
        };
        if *granter != grantee {
            use_grant(ctx, granter, &grantee, message)?;
        }
        let before = ctx.events.len();
        let response = router
            .handle_wasm(ctx, message)
            .unwrap_or_else(|| Err(unsupported(&message.type_url).into()))
            .map_err(|e| {
                let text = router.msg_text(message);
                let doing = format!("failed to execute message; message {text}");
                e.error.wrap(doing)
            })?;
        ctx.events
            .append_attribute_since(before, "authz_msg_index", &i.to_string());
        results.push(response.value);
    }
    Ok(MsgExecResponse { results })
}

/// Checks that `grantee` may send the message for `granter`, and counts it.
fn use_grant(ctx: &mut Context<'_>, granter: &[u8], grantee: &[u8], message: &Any) -> Result<()> {
    let url = &message.type_url;
    let key = x_authz::grant_key(grantee, granter, url);
    let Some(mut grant) = x_authz::get_grant(ctx, &key)? else {
        let [granter, grantee] = [granter, grantee].map(x_auth::bech32);
        return Err(authz_errors::no_authorization_found().wrap(format!(
            "failed to get grant with given granter: {}, grantee: {} & msgType: {url} ",
            granter?, grantee?
        )));
    };
    if let Some(expiration) = &grant.expiration
        && sdk::time::before(expiration, &ctx.header.time)
    {
        return Err(authz_errors::authorization_expired());
    }
    let Some(authorization) = &grant.authorization else {
        return Err(unsupported("a grant without an authorization"));
    };
    if authorization.type_url == GenericAuthorization::type_url() {
        return Ok(());
    }
    if authorized_message(&authorization.type_url).as_ref() != Some(url) {
        return Err(unsupported(&authorization.type_url));
    }
    if authorization.type_url == STORING {
        let authorization: StoreCodeAuthorization = decode(authorization)?;
        return if authorization.accepts(&decode(message)?)? {
            Ok(())
        } else {
            Err(errors::unauthorized(""))
        };
    }
    // Go encodes what is inside again when it reads the grant.
    let Some(authorization) = txdecode::prost_compatible_repacked(authorization) else {
        return Err(unsupported("a grant that cannot be read"));
    };
    let message = if authorization.type_url == MIGRATIONS {
        let message: MsgMigrateContract = decode(message)?;
        Call {
            contract: message.contract,
            msg: message.msg,
            funds: Coins::new(),
        }
    } else {
        let message: MsgExecuteContract = decode(message)?;
        Call {
            contract: message.contract,
            msg: message.msg,
            funds: Coins::from_proto(&message.funds)?,
        }
    };
    match decode::<ContractAuthorization>(&authorization)?.accept(ctx, &message)? {
        Answer::Rejected => Err(errors::unauthorized("")),
        Answer::Accepted => Ok(()),
        Answer::UsedUp => x_authz::delete_grant(ctx, grantee, granter, url),
        Answer::Updated(updated) => {
            // `update` reads the grant again.
            x_authz::get_grant(ctx, &key)?;
            grant.authorization = Some(Any {
                type_url: authorization.type_url,
                value: updated.encode_to_vec(),
            });
            ctx.set(x_authz::STORE_KEY, key, grant.encode_to_vec())
        }
    }
}

#[derive(Clone, PartialEq, Message)]
struct StoreCodeAuthorization {
    #[prost(message, repeated, tag = "1")]
    grants: Vec<CodeGrant>,
}

#[derive(Clone, PartialEq, Message)]
struct CodeGrant {
    /// Or `*` for any code.
    #[prost(bytes = "vec", tag = "1")]
    code_hash: Vec<u8>,
    #[prost(message, optional, tag = "2")]
    instantiate_permission: Option<AccessConfig>,
}

const ANY_CODE: &[u8] = b"*";

impl StoreCodeAuthorization {
    /// `ValidateBasic`.
    fn validate(&self) -> Result<()> {
        if self.grants.is_empty() {
            return Err(empty("grants"));
        }
        let is_only_one = self.grants.len() == 1;
        let mut hashes = BTreeSet::new();
        for (i, grant) in self.grants.iter().enumerate() {
            if !is_only_one && grant.code_hash == ANY_CODE {
                return Err(errors::invalid_request(
                    "cannot have multiple grants when wildcard grant is one of them",
                ));
            }
            grant
                .validate()
                .map_err(|e| e.wrap(format!("position {i}")))?;
            hashes.insert(lower_case(&grant.code_hash));
        }
        if hashes.len() != self.grants.len() {
            return Err(errors::invalid_request(
                "cannot have multiple grants with same code hash",
            ));
        }
        Ok(())
    }

    /// `Accept`.
    fn accepts(&self, msg: &MsgStoreCode) -> Result<bool> {
        let code = &msg.wasm_byte_code;
        if gzip::is_packed(code) {
            // Only a decorator that Gaia does not have would tell what it costs.
            return Err(errors::not_found("gas register"));
        }
        if !code.starts_with(b"\0asm") {
            return Err(errors::invalid_request("checksum"));
        }
        let hash = Checksum::generate(code);
        for grant in &self.grants {
            if grant.accepts(hash.as_slice(), msg.instantiate_permission.as_ref())? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl CodeGrant {
    fn validate(&self) -> Result<()> {
        if self.code_hash.is_empty() {
            return Err(empty("code hash"));
        }
        (self.instantiate_permission.as_ref()).map_or(Ok(()), AccessConfig::validate)
    }

    fn accepts(&self, hash: &[u8], permission: Option<&AccessConfig>) -> Result<bool> {
        // Go compares hashes as if they were texts.
        let [ours, theirs] = [&self.code_hash, hash].map(gostr::from_go_bytes);
        if self.code_hash != ANY_CODE && !gostr::equal_fold(&ours, &theirs) {
            return Ok(false);
        }
        let Some(most) = &self.instantiate_permission else {
            return Ok(true);
        };
        let permission = permission.ok_or_else(|| {
            sdk::error::go_panic("runtime error: invalid memory address or nil pointer dereference")
        })?;
        Ok(permission.is_subset(most))
    }
}

/// Go's `strings.ToLower`, which also replaces each byte that is not UTF-8.
fn lower_case(text: &[u8]) -> Vec<char> {
    let mut lower = vec![];
    for chunk in text.utf8_chunks() {
        // Where Rust has more characters than one, Go has the first.
        let chars = chunk.valid().chars();
        lower.extend(chars.filter_map(|c| c.to_lowercase().next()));
        lower.extend(chunk.invalid().iter().map(|_| char::REPLACEMENT_CHARACTER));
    }
    lower
}

/// `AuthzableWasmMsg`: a message to a contract that a grant may allow.
struct Call {
    contract: String,
    msg: Vec<u8>,
    funds: Coins,
}

/// `ContractExecutionAuthorization` or `ContractMigrationAuthorization`.
#[derive(Clone, PartialEq, Message)]
struct ContractAuthorization {
    #[prost(message, repeated, tag = "1")]
    grants: Vec<ContractGrant>,
}

#[derive(Clone, PartialEq, Message)]
struct ContractGrant {
    #[prost(string, tag = "1")]
    contract: String,
    #[prost(message, optional, tag = "2")]
    limit: Option<Any>,
    #[prost(message, optional, tag = "3")]
    filter: Option<Any>,
}

/// So many calls, without funds.
#[derive(Clone, PartialEq, Message)]
struct MaxCallsLimit {
    #[prost(uint64, tag = "1")]
    remaining: u64,
}
name!(MaxCallsLimit);

/// Any calls, with so many funds in total.
#[derive(Clone, PartialEq, Message)]
struct MaxFundsLimit {
    #[prost(message, repeated, tag = "1")]
    amounts: Vec<Coin>,
}
name!(MaxFundsLimit);

/// So many calls, with so many funds in total.
#[derive(Clone, PartialEq, Message)]
struct CombinedLimit {
    #[prost(uint64, tag = "1")]
    calls_remaining: u64,
    #[prost(message, repeated, tag = "2")]
    amounts: Vec<Coin>,
}
name!(CombinedLimit);

#[derive(Clone, PartialEq, Message)]
struct AllowAllMessagesFilter {}
name!(AllowAllMessagesFilter);

/// JSON objects with one key, which must be one of these.
#[derive(Clone, PartialEq, Message)]
struct AcceptedMessageKeysFilter {
    #[prost(string, repeated, tag = "1")]
    keys: Vec<String>,
}
name!(AcceptedMessageKeysFilter);

/// Exactly these messages.
#[derive(Clone, PartialEq, Message)]
struct AcceptedMessagesFilter {
    #[prost(bytes = "vec", repeated, tag = "1")]
    messages: Vec<Vec<u8>>,
}
name!(AcceptedMessagesFilter);

#[derive(Debug, PartialEq)]
enum Answer {
    Rejected,
    Accepted,
    /// The grant ends.
    UsedUp,
    Updated(ContractAuthorization),
}

/// `ErrEmpty`.
fn empty(what: &str) -> SdkError {
    wasm_error(12, what)
}

fn validate_amounts(amounts: &[Coin]) -> Result<()> {
    raw_coins_validate(amounts)?.map_err(sdk::error::internal)
}

/// The limit's or filter's type, or nothing if Go has none.
fn kind(any: Option<&Any>) -> Option<&Any> {
    any.filter(|any| !any.type_url.is_empty())
}

impl ContractGrant {
    fn validate(&self) -> Result<()> {
        parse_address(&self.contract, "contract")?;
        self.validate_limit().map_err(|e| e.wrap("limit"))?;
        self.validate_filter().map_err(|e| e.wrap("filter"))
    }

    fn validate_limit(&self) -> Result<()> {
        let Some(limit) = kind(self.limit.as_ref()) else {
            return Err(errors::invalid_type("undefined limit"));
        };
        if limit.type_url == MaxCallsLimit::type_url() {
            if decode::<MaxCallsLimit>(limit)?.remaining == 0 {
                return Err(empty("remaining calls"));
            }
        } else if limit.type_url == MaxFundsLimit::type_url() {
            let amounts = decode::<MaxFundsLimit>(limit)?.amounts;
            validate_amounts(&amounts)?;
            if amounts.is_empty() {
                return Err(empty("amounts"));
            }
        } else if limit.type_url == CombinedLimit::type_url() {
            let limit: CombinedLimit = decode(limit)?;
            if limit.calls_remaining == 0 {
                return Err(empty("remaining calls"));
            }
            if Coins::from_proto(&limit.amounts)?
                .iter()
                .all(SdkCoin::is_zero)
            {
                return Err(empty("amounts"));
            }
            validate_amounts(&limit.amounts).map_err(|e| e.wrap("amounts"))?;
        } else {
            return Err(unsupported(&limit.type_url));
        }
        Ok(())
    }

    fn validate_filter(&self) -> Result<()> {
        let Some(filter) = kind(self.filter.as_ref()) else {
            return Err(errors::invalid_type("undefined filter"));
        };
        if filter.type_url == AcceptedMessageKeysFilter::type_url() {
            let keys = decode::<AcceptedMessageKeysFilter>(filter)?.keys;
            if keys.is_empty() {
                return Err(empty("keys"));
            }
            for (i, key) in keys.iter().enumerate() {
                if key.is_empty() {
                    return Err(empty("key"));
                }
                let quoted = || gostr::quote(key);
                if key.trim() != key {
                    let log = format!("key {} contains whitespaces", quoted());
                    return Err(wasm_error(14, &log));
                }
                if keys[..i].contains(key) {
                    return Err(wasm_error(15, &format!("key {}", quoted())));
                }
            }
        } else if filter.type_url == AcceptedMessagesFilter::type_url() {
            let messages = decode::<AcceptedMessagesFilter>(filter)?.messages;
            if messages.is_empty() {
                return Err(empty("messages"));
            }
            for (i, message) in messages.iter().enumerate() {
                if message.is_empty() {
                    return Err(empty("message"));
                }
                check_json(message)?;
                if messages[..i].contains(message) {
                    return Err(wasm_error(15, "message"));
                }
            }
        } else if filter.type_url != AllowAllMessagesFilter::type_url() {
            return Err(unsupported(&filter.type_url));
        }
        Ok(())
    }
}

/// What a grant's limit says.
enum Limit {
    Exceeded,
    Unchanged,
    UsedUp,
    Updated(Any),
}

impl ContractAuthorization {
    fn validate(&self) -> Result<()> {
        if self.grants.is_empty() {
            return Err(empty("grants"));
        }
        for (i, grant) in self.grants.iter().enumerate() {
            (grant.validate()).map_err(|e| e.wrap(format!("position {i}")))?;
        }
        Ok(())
    }

    /// `AcceptGrantedMessage`, of a message that was validated.
    fn accept(mut self, ctx: &mut Context<'_>, message: &Call) -> Result<Answer> {
        for i in 0..self.grants.len() {
            let grant = &self.grants[i];
            if grant.contract != message.contract {
                continue;
            }
            let limit = check_limit(grant.limit.as_ref(), message)?;
            if matches!(limit, Limit::Exceeded)
                || !passes_filter(ctx, grant.filter.as_ref(), &message.msg)?
            {
                continue;
            }
            return Ok(match limit {
                Limit::UsedUp => {
                    self.grants.remove(i);
                    if self.grants.is_empty() {
                        Answer::UsedUp
                    } else {
                        Answer::Updated(self)
                    }
                }
                Limit::Updated(limit) => {
                    self.grants[i].limit = Some(limit);
                    Answer::Updated(self)
                }
                Limit::Exceeded | Limit::Unchanged => Answer::Accepted,
            });
        }
        Ok(Answer::Rejected)
    }
}

/// What is left of `amounts` without `funds`, unless that is more.
fn spend(amounts: &[Coin], funds: &Coins) -> Result<Option<Vec<Coin>>> {
    let amounts = new_coins_go(amounts)?;
    if (funds.iter()).any(|coin| coin.amount > amounts.amount_of(&coin.denom)) {
        return Ok(None);
    }
    let mut left = vec![];
    for coin in amounts.iter() {
        let amount = (coin.amount)
            .checked_sub(&funds.amount_of(&coin.denom))
            .map_err(sdk::coins::math_err)?;
        if !amount.is_zero() {
            left.push(SdkCoin::with_amount(&coin.denom, amount).to_proto());
        }
    }
    Ok(Some(left))
}

fn check_limit(limit: Option<&Any>, message: &Call) -> Result<Limit> {
    let Some(limit) = limit else {
        return Err(unsupported("a contract grant without a limit"));
    };
    let no_calls_left = || Err(errors::unauthorized("no calls left").wrap("limit"));
    if limit.type_url == MaxCallsLimit::type_url() {
        if !message.funds.is_empty() {
            return Ok(Limit::Exceeded);
        }
        return match decode::<MaxCallsLimit>(limit)?.remaining {
            0 => no_calls_left(),
            1 => Ok(Limit::UsedUp),
            n => Ok(Limit::Updated(Any::pack(&MaxCallsLimit {
                remaining: n - 1,
            }))),
        };
    }
    if limit.type_url == MaxFundsLimit::type_url() {
        if message.funds.is_empty() {
            return Ok(Limit::Unchanged);
        }
        let limit: MaxFundsLimit = decode(limit)?;
        return Ok(match spend(&limit.amounts, &message.funds)? {
            None => Limit::Exceeded,
            Some(amounts) if amounts.is_empty() => Limit::UsedUp,
            Some(amounts) => Limit::Updated(Any::pack(&MaxFundsLimit { amounts })),
        });
    }
    if limit.type_url == CombinedLimit::type_url() {
        let limit: CombinedLimit = decode(limit)?;
        let Some(amounts) = spend(&limit.amounts, &message.funds)? else {
            return Ok(Limit::Exceeded);
        };
        return match limit.calls_remaining {
            0 => no_calls_left(),
            1 => Ok(Limit::UsedUp),
            _ if amounts.is_empty() => Ok(Limit::UsedUp),
            n => Ok(Limit::Updated(Any::pack(&CombinedLimit {
                calls_remaining: n - 1,
                amounts,
            }))),
        };
    }
    Err(unsupported(&limit.type_url))
}

fn passes_filter(ctx: &mut Context<'_>, filter: Option<&Any>, message: &[u8]) -> Result<bool> {
    let Some(filter) = filter else {
        return Err(unsupported("a contract grant without a filter"));
    };
    if filter.type_url == AllowAllMessagesFilter::type_url() {
        return Ok(true);
    }
    if filter.type_url == AcceptedMessageKeysFilter::type_url() {
        super::charge(ctx, message.len() as u64, "contract authorization")?;
        let keys = decode::<AcceptedMessageKeysFilter>(filter)?.keys;
        return Ok(gojson::on_large_stack(message.len(), || {
            let Ok(message) = gojson::parse(message) else {
                return false;
            };
            // Go cannot decode larger numbers.
            let is_finite = |value: &gojson::Value| match &value.kind {
                Kind::Number(number) => number.parse().is_ok_and(f64::is_finite),
                _ => true,
            };
            match &message.kind {
                Kind::Object(members) => {
                    matches!(&members[..], [(key, _)] if keys.contains(key))
                        && message.all(is_finite)
                }
                _ => false,
            }
        }));
    }
    if filter.type_url == AcceptedMessagesFilter::type_url() {
        let accepted = decode::<AcceptedMessagesFilter>(filter)?.messages;
        return Ok(accepted.iter().any(|accepted| accepted == message));
    }
    Err(unsupported(&filter.type_url))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use sdk::store::MultiStore;
    use sdk::{ExecMode, Header};

    use super::*;

    fn message(msg: &str) -> Call {
        Call {
            contract: "cosmos1tl0ptdmlz422z5pj20zujzyt3c96qp2g9vp83uj9pyj8q994tzhsl77adr".into(),
            msg: msg.into(),
            funds: Coins::new(),
        }
    }

    fn grant(calls: u64, keys: &[&str]) -> ContractGrant {
        ContractGrant {
            contract: message("").contract,
            limit: Some(Any::pack(&MaxCallsLimit { remaining: calls })),
            filter: Some(Any::pack(&AcceptedMessageKeysFilter {
                keys: keys.iter().map(ToString::to_string).collect(),
            })),
        }
    }

    fn accept(grants: Vec<ContractGrant>, message: &Call) -> Result<Answer> {
        crate::configure_shared_crates().unwrap();
        let mut stores = MultiStore::new();
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        ContractAuthorization { grants }.accept(ctx, message)
    }

    fn coins(coins: &[(&str, u64)]) -> Vec<Coin> {
        let coin = |(denom, amount): &(&str, u64)| SdkCoin::new(*denom, *amount).to_proto();
        coins.iter().map(coin).collect()
    }

    fn with_limit(limit: Any) -> ContractGrant {
        ContractGrant {
            limit: Some(limit),
            ..grant(1, &["run"])
        }
    }

    #[test]
    fn counts_funds() {
        let max = |amounts: &[(&str, u64)]| {
            let amounts = coins(amounts);
            with_limit(Any::pack(&MaxFundsLimit { amounts }))
        };
        let both = |calls_remaining, amounts: &[(&str, u64)]| {
            with_limit(Any::pack(&CombinedLimit {
                calls_remaining,
                amounts: coins(amounts),
            }))
        };
        let send = |grant: ContractGrant, funds: &[(&str, u64)]| {
            let mut run = message(r#"{"run":{}}"#);
            run.funds = Coins::from_proto(&coins(funds)).unwrap();
            accept(vec![grant], &run)
        };
        let updated = |grant| {
            Answer::Updated(ContractAuthorization {
                grants: vec![grant],
            })
        };
        let amounts = &[("uatom", 5), ("ustake", 7)];

        let left = updated(max(&[("ustake", 6)]));
        let answer = send(max(amounts), &[("uatom", 5), ("ustake", 1)]);
        assert_eq!(answer.unwrap(), left);
        assert_eq!(send(max(amounts), &[]).unwrap(), Answer::Accepted);
        assert_eq!(send(max(amounts), amounts).unwrap(), Answer::UsedUp);
        for too_much in [&[("uatom", 6)], &[("uosmo", 1)]] {
            assert_eq!(send(max(amounts), too_much).unwrap(), Answer::Rejected);
            assert_eq!(send(both(2, amounts), too_much).unwrap(), Answer::Rejected);
        }

        let left = updated(both(2, &[("uatom", 1), ("ustake", 7)]));
        assert_eq!(send(both(3, amounts), &[("uatom", 4)]).unwrap(), left);
        assert_eq!(
            send(both(3, amounts), &[]).unwrap(),
            updated(both(2, amounts))
        );
        assert_eq!(send(both(3, amounts), amounts).unwrap(), Answer::UsedUp);
        assert_eq!(send(both(1, amounts), &[]).unwrap(), Answer::UsedUp);
        assert!(send(both(0, amounts), &[]).is_err());
    }

    #[test]
    fn checks_grants() {
        crate::configure_shared_crates().unwrap();
        let check = |grants| ContractAuthorization { grants }.validate();
        let combined = |calls_remaining, amounts| {
            with_limit(Any::pack(&CombinedLimit {
                calls_remaining,
                amounts,
            }))
        };
        let funds = |amounts| with_limit(Any::pack(&MaxFundsLimit { amounts }));
        let exact = |messages: &[&str]| ContractGrant {
            filter: Some(Any::pack(&AcceptedMessagesFilter {
                messages: messages.iter().map(|m| m.as_bytes().to_vec()).collect(),
            })),
            ..grant(1, &[])
        };
        let atoms = |amount| coins(&[("uatom", amount)]);
        check(vec![
            grant(1, &["a", "b"]),
            combined(1, atoms(1)),
            funds(atoms(1)),
            exact(&["{}", "[]"]),
        ])
        .unwrap();

        let without = |limit: Option<Any>| ContractGrant {
            limit,
            ..grant(1, &["a"])
        };
        for (grant, problem) in [
            (without(None), "limit: undefined limit"),
            (without(Some(Any::default())), "limit: undefined limit"),
            (grant(0, &["a"]), "limit: remaining calls: empty"),
            (combined(0, atoms(1)), "limit: remaining calls: empty"),
            (combined(1, vec![]), "limit: amounts: empty"),
            (combined(1, atoms(0)), "limit: amounts: empty"),
            (funds(vec![]), "limit: amounts: empty"),
            (funds(atoms(0)), "limit: coin 0uatom amount is not positive"),
            (grant(1, &[]), "filter: keys: empty"),
            (grant(1, &[""]), "filter: key: empty"),
            (
                grant(1, &[" a"]),
                r#"filter: key " a" contains whitespaces"#,
            ),
            (grant(1, &["a", "a"]), r#"filter: key "a": duplicate"#),
            (exact(&[]), "filter: messages: empty"),
            (exact(&["{"]), "filter: "),
            (exact(&["{}", "{}"]), "filter: message: duplicate"),
        ] {
            let error = check(vec![super::tests::grant(1, &["a"]), grant]).unwrap_err();
            let expected = format!("position 1: {problem}");
            assert!(error.log.starts_with(&expected), "{} {expected}", error.log);
        }
        assert_eq!(check(vec![]).unwrap_err().log, "grants: empty");
    }

    #[test]
    fn counts_calls() {
        let run = message(r#"{"run":{}}"#);
        let answer = accept(vec![grant(3, &["run"])], &run).unwrap();
        let left = ContractAuthorization {
            grants: vec![grant(2, &["run"])],
        };
        assert_eq!(answer, Answer::Updated(left));
        assert_eq!(
            accept(vec![grant(1, &["run"])], &run).unwrap(),
            Answer::UsedUp
        );
        assert!(accept(vec![grant(0, &["run"])], &run).is_err());

        // The first grant that allows the message is the one that is used.
        let answer = accept(vec![grant(1, &["stop"]), grant(1, &["run"])], &run).unwrap();
        let left = ContractAuthorization {
            grants: vec![grant(1, &["stop"])],
        };
        assert_eq!(answer, Answer::Updated(left));
    }

    #[test]
    fn rejects_what_no_grant_allows() {
        let grants = || vec![grant(3, &["run"])];
        for msg in [
            r#"{"stop":{}}"#,
            r#"{"run":{},"stop":{}}"#,
            r#""run""#,
            "{}",
        ] {
            assert_eq!(accept(grants(), &message(msg)).unwrap(), Answer::Rejected);
        }
        let mut other = message(r#"{"run":{}}"#);
        other.contract = "cosmos1j5s63zu4xrj08edxed7uw49cgjv3h9ctrtkyfe".into();
        assert_eq!(accept(grants(), &other).unwrap(), Answer::Rejected);
        let mut with_funds = message(r#"{"run":{}}"#);
        with_funds.funds = Coins::from_proto(&coins(&[("uatom", 1)])).unwrap();
        assert_eq!(accept(grants(), &with_funds).unwrap(), Answer::Rejected);
    }

    #[test]
    fn does_what_go_does_with_grants() {
        let fixtures = include_str!("../../testdata/contract_grants.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }
}
