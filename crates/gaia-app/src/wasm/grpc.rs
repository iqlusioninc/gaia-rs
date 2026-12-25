//! The gRPC queries that Gaia lets contracts make.

use celestia_proto::cosmos::gov::v1::{
    MsgExecLegacyContent, Proposal, QueryProposalRequest, QueryProposalResponse,
};
use celestia_proto::cosmos::staking::v1beta1::{QueryValidatorRequest, QueryValidatorResponse};
use cosmwasm_std::GrpcQuery;
use prost::{Message, Name};
use sdk::Context;
use sdk::error::internal;

use super::{Result, query};
use crate::router::decode;
use crate::unsupported;

/// Gaia's `grpcAcceptList`.
pub(super) fn answer(ctx: &mut Context<'_>, request: &GrpcQuery) -> Result<Vec<u8>> {
    match request.path.as_str() {
        "/cosmos.staking.v1beta1.Query/Validator" => validator(ctx, &parse(request)?),
        "/cosmos.gov.v1.Query/Proposal" => proposal(ctx, &parse(request)?),
        path => Err(query::not_allowed(format!(
            "'{path}' path is not allowed from the contract"
        ))),
    }
}

/// Go may accept what this refuses.
fn parse<M: Message + Default>(request: &GrpcQuery) -> Result<M> {
    M::decode(request.data.as_slice())
        .map_err(|e| unsupported(&format!("a query of {} ({e})", request.path)).into())
}

fn validator(ctx: &mut Context<'_>, request: &QueryValidatorRequest) -> Result<Vec<u8>> {
    let address = &request.validator_addr;
    if address.is_empty() {
        return Err(internal("validator address cannot be empty").into());
    }
    let operator =
        x_staking::addr::val_from_string(address).map_err(|error| internal(error.log))?;
    let validator = x_staking::store::get_validator(ctx, &operator)?
        .ok_or_else(|| internal(format!("validator {address} not found")))?;
    let response = QueryValidatorResponse {
        validator: Some(validator.to_proto()),
    };
    Ok(response.encode_to_vec())
}

fn proposal(ctx: &mut Context<'_>, request: &QueryProposalRequest) -> Result<Vec<u8>> {
    let id = request.proposal_id;
    if id == 0 {
        return Err(internal("proposal id can not be 0").into());
    }
    let proposal = x_gov::keeper::get_proposal(ctx, id)?
        .ok_or_else(|| internal(format!("proposal {id} doesn't exist")))?;
    check_messages(&proposal)?;
    let response = QueryProposalResponse {
        proposal: Some(proposal),
    };
    Ok(response.encode_to_vec())
}

/// Go cannot read a proposal with a message that is not registered. Gaia does
/// register those of modules that it removed. Only the packages of messages
/// that it is known to have pass.
fn check_messages(proposal: &Proposal) -> sdk::Result<()> {
    let check = |type_url: &str| {
        let known = [
            "/cosmos.",
            "/cosmwasm.",
            "/gaia.",
            "/ibc.",
            "/interchain_security.",
        ];
        if known.iter().any(|package| type_url.starts_with(package)) {
            Ok(())
        } else {
            Err(unsupported(&format!(
                "a query of a proposal with {type_url}"
            )))
        }
    };
    for message in &proposal.messages {
        check(&message.type_url)?;
        if message.type_url == MsgExecLegacyContent::type_url() {
            let legacy: MsgExecLegacyContent = decode(message)?;
            check(&legacy.content.unwrap_or_default().type_url)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use celestia_proto::Any;

    use super::super::FailureKind;
    use super::*;
    use crate::liquid::tests::{context, delegate, stores};

    fn ask(ctx: &mut Context<'_>, path: &str, request: &impl Message) -> Result<Vec<u8>> {
        let data = request.encode_to_vec().into();
        let path = path.into();
        answer(ctx, &GrpcQuery { path, data })
    }

    #[test]
    fn answers_with_a_validator() {
        const PATH: &str = "/cosmos.staking.v1beta1.Query/Validator";
        let stores = &mut stores();
        let ctx = &mut context(stores);
        let validator_addr = delegate(ctx);
        let request = QueryValidatorRequest {
            validator_addr: validator_addr.clone(),
        };
        let answer = ask(ctx, PATH, &request).unwrap();
        let answer = QueryValidatorResponse::decode(answer.as_slice()).unwrap();
        let validator = answer.validator.unwrap();
        assert_eq!(validator.operator_address, validator_addr);
        assert_eq!(validator.tokens, "2000");

        let unknown = x_staking::addr::val_to_string(&[8; 20]).unwrap();
        for validator_addr in [String::new(), "cosmosvaloper1".into(), unknown] {
            let failure = ask(ctx, PATH, &QueryValidatorRequest { validator_addr }).unwrap_err();
            assert_eq!(failure.into_text(), "codespace: undefined, code: 1");
        }
    }

    #[test]
    fn answers_with_a_proposal_that_go_can_read() {
        const PATH: &str = "/cosmos.gov.v1.Query/Proposal";
        let stores = &mut stores();
        let ctx = &mut context(stores);
        let legacy = |type_url: &str| {
            Any::pack(&MsgExecLegacyContent {
                content: Some(Any {
                    type_url: type_url.into(),
                    value: vec![],
                }),
                authority: String::new(),
            })
        };
        let text = "/cosmos.gov.v1beta1.TextProposal";
        for (id, content) in [(1, text), (2, "/other.v1.Proposal")] {
            let proposal = Proposal {
                id,
                messages: vec![legacy(content)],
                ..Proposal::default()
            };
            x_gov::set_proposal(ctx, &proposal).unwrap();
        }
        let mut ask = |proposal_id| ask(ctx, PATH, &QueryProposalRequest { proposal_id });

        let answer = QueryProposalResponse::decode(ask(1).unwrap().as_slice()).unwrap();
        assert_eq!(answer.proposal.unwrap().messages, [legacy(text)]);
        for id in [0, 3] {
            let failure = ask(id).unwrap_err();
            assert_eq!(failure.into_text(), "codespace: undefined, code: 1");
        }
        assert!(crate::UNSUPPORTED.take().is_none());
        assert!(ask(2).is_err());
        assert!(crate::UNSUPPORTED.take().is_some());
    }

    #[test]
    fn refuses_other_queries() {
        let stores = &mut stores();
        let ctx = &mut context(stores);
        let path = "/cosmos.bank.v1beta1.Query/Balance";
        let failure = ask(ctx, path, &QueryProposalRequest::default()).unwrap_err();
        assert!(matches!(failure.kind, FailureKind::System(_)));
        assert!(crate::UNSUPPORTED.take().is_none());
    }
}
