//! `MsgExec` of contract messages, which the shared x/authz does not know.

use celestia_proto::Any;
use celestia_proto::cosmos::authz::v1beta1::{GenericAuthorization, MsgExec, MsgExecResponse};
use celestia_proto::cosmos::base::v1beta1::Coin;
use prost::{Message, Name};
use sdk::error::sdk as errors;
use sdk::{Context, Result};
use x_authz::errors as authz_errors;

use super::MsgExecuteContract;
use crate::router::{Router, decode};
use crate::unsupported;

fn is_contract_message(message: &Any) -> bool {
    message.type_url == MsgExecuteContract::type_url()
}

/// x/authz's `Exec`.
pub(crate) fn exec(
    ctx: &mut Context<'_>,
    router: &Router<'_>,
    msg: &MsgExec,
) -> Result<MsgExecResponse> {
    if !msg.msgs.iter().any(is_contract_message) {
        return x_authz::handle_exec(ctx, router, msg);
    }
    if !msg.msgs.iter().all(is_contract_message) {
        return Err(unsupported("contract messages among others in a MsgExec"));
    }
    let grantee = sdk::address::acc_codec_to_bytes(&msg.grantee)
        .map_err(|e| errors::invalid_address(format!("invalid grantee address: {}", e.log)))?;
    let messages = msg
        .msgs
        .iter()
        .map(decode::<MsgExecuteContract>)
        .collect::<Result<Vec<_>>>()?;
    for message in &messages {
        message.validate()?;
    }
    let mut results = vec![];
    for (i, message) in messages.iter().enumerate() {
        let granter = sdk::address::acc_codec_to_bytes(&message.sender)?;
        if granter != grantee {
            use_grant(ctx, &granter, &grantee, message)?;
        }
        let before = ctx.events.len();
        let response = router
            .execute_contract(ctx, message)
            .map_err(|e| e.error.wrap("failed to execute message"))?;
        ctx.events
            .append_attribute_since(before, "authz_msg_index", &i.to_string());
        results.push(response.value);
    }
    Ok(MsgExecResponse { results })
}

/// Checks that `grantee` may execute the message for `granter`, and counts it.
fn use_grant(
    ctx: &mut Context<'_>,
    granter: &[u8],
    grantee: &[u8],
    message: &MsgExecuteContract,
) -> Result<()> {
    let url = MsgExecuteContract::type_url();
    let key = x_authz::grant_key(grantee, granter, &url);
    let mut grant =
        x_authz::get_grant(ctx, &key)?.ok_or_else(authz_errors::no_authorization_found)?;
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
    if authorization.type_url != ContractExecutionAuthorization::type_url() {
        return Err(unsupported(&authorization.type_url));
    }
    let authorization: ContractExecutionAuthorization = decode(authorization)?;
    match authorization.accept(ctx, message)? {
        Answer::Rejected => Err(errors::unauthorized("")),
        Answer::Accepted => Ok(()),
        Answer::UsedUp => x_authz::delete_grant(ctx, grantee, granter, &url),
        Answer::Updated(updated) => {
            // `update` reads the grant again.
            x_authz::get_grant(ctx, &key)?;
            grant.authorization = Some(Any::pack(&updated));
            ctx.set(x_authz::STORE_KEY, key, grant.encode_to_vec())
        }
    }
}

macro_rules! name {
    ($message:ident) => {
        impl Name for $message {
            const PACKAGE: &'static str = "cosmwasm.wasm.v1";
            const NAME: &'static str = stringify!($message);
        }
    };
}

/// Lets the grantee execute some contracts.
#[derive(Clone, PartialEq, Message)]
struct ContractExecutionAuthorization {
    #[prost(message, repeated, tag = "1")]
    grants: Vec<ContractGrant>,
}
name!(ContractExecutionAuthorization);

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
    Updated(ContractExecutionAuthorization),
}

/// What a grant's limit says.
enum Limit {
    Exceeded,
    Unchanged,
    UsedUp,
    Updated(Any),
}

impl ContractExecutionAuthorization {
    /// `AcceptGrantedMessage`.
    fn accept(mut self, ctx: &mut Context<'_>, message: &MsgExecuteContract) -> Result<Answer> {
        message.validate()?;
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

fn check_limit(limit: Option<&Any>, message: &MsgExecuteContract) -> Result<Limit> {
    let Some(limit) = limit else {
        return Err(unsupported("a contract grant without a limit"));
    };
    if limit.type_url == MaxCallsLimit::type_url() {
        if !message.funds.is_empty() {
            return Ok(Limit::Exceeded);
        }
        return match decode::<MaxCallsLimit>(limit)?.remaining {
            0 => Err(errors::unauthorized("no calls left").wrap("limit")),
            1 => Ok(Limit::UsedUp),
            n => Ok(Limit::Updated(Any::pack(&MaxCallsLimit {
                remaining: n - 1,
            }))),
        };
    }
    if limit.type_url == MaxFundsLimit::type_url() && message.funds.is_empty() {
        return Ok(Limit::Unchanged);
    }
    Err(unsupported(&format!("{} with funds", limit.type_url)))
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
        return match serde_json::from_slice::<serde_json::Value>(message) {
            Ok(serde_json::Value::Object(object)) => {
                Ok(object.len() == 1 && object.keys().all(|key| keys.contains(key)))
            }
            Ok(_) => Ok(false),
            // Go's parser differs, for example on large numbers.
            Err(_) => Err(unsupported("a contract message with unusual JSON")),
        };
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

    fn message(msg: &str) -> MsgExecuteContract {
        MsgExecuteContract {
            sender: "cosmos1j5s63zu4xrj08edxed7uw49cgjv3h9ctrtkyfe".into(),
            contract: "cosmos1tl0ptdmlz422z5pj20zujzyt3c96qp2g9vp83uj9pyj8q994tzhsl77adr".into(),
            msg: msg.into(),
            funds: vec![],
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

    fn accept(grants: Vec<ContractGrant>, message: &MsgExecuteContract) -> Result<Answer> {
        crate::configure_shared_crates().unwrap();
        let mut stores = MultiStore::new();
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        ContractExecutionAuthorization { grants }.accept(ctx, message)
    }

    #[test]
    fn counts_calls() {
        let run = message(r#"{"run":{}}"#);
        let answer = accept(vec![grant(3, &["run"])], &run).unwrap();
        let left = ContractExecutionAuthorization {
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
        let left = ContractExecutionAuthorization {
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
        other.contract.clone_from(&other.sender);
        assert_eq!(accept(grants(), &other).unwrap(), Answer::Rejected);
        let mut with_funds = message(r#"{"run":{}}"#);
        with_funds.funds.push(Coin {
            denom: "uatom".into(),
            amount: "1".into(),
        });
        assert_eq!(accept(grants(), &with_funds).unwrap(), Answer::Rejected);
    }
}
