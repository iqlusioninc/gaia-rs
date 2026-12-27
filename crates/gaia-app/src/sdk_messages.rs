//! Messages of the Cosmos SDK that differ from Celestia's in small ways.

use celestia_proto::Any;
use celestia_proto::cosmos::gov::v1::{self, MsgExecLegacyContent, MsgExecLegacyContentResponse};
use celestia_proto::cosmos::gov::v1beta1::{
    MsgSubmitProposal, MsgSubmitProposalResponse, TextProposal,
};
use prost::Name;
use sdk::{Context, Result, SdkError};

use crate::router::Router;
use crate::wasm;

/// The routes of the old proposals that the shared crates do not know, by the
/// start of their types.
const OTHER_ROUTES: [(&str, &str); 4] = [
    ("/cosmos.distribution.", "distribution"),
    ("/cosmwasm.wasm.v1.", "wasm"),
    ("/ibc.core.client.v1.", "client"),
    (REMOVED, "provider"),
];

/// `ExecLegacyContent`. Gaia's only route for old kinds of proposals is that of
/// texts, which do nothing.
pub(crate) fn exec_legacy_content(
    ctx: &mut Context<'_>,
    msg: &MsgExecLegacyContent,
) -> Result<MsgExecLegacyContentResponse> {
    let result = x_gov::msgs::exec_legacy_content(ctx, msg);
    let is_text = |content: &Any| content.type_url == TextProposal::type_url();
    if msg.content.as_ref().is_some_and(is_text)
        && let Err(error) = &result
        && *error == x_gov::errors::no_proposal_handler_exists().wrap("gov")
    {
        return Ok(MsgExecLegacyContentResponse {});
    }
    let unrouted = [
        x_gov::errors::invalid_proposal_content().code,
        x_gov::errors::no_proposal_handler_exists().code,
    ];
    if let Some(content) = &msg.content
        && let Err(error) = &result
        && unrouted.contains(&error.code)
    {
        let mut routes = OTHER_ROUTES.iter();
        if let Some((_, route)) = routes.find(|(kind, _)| content.type_url.starts_with(kind)) {
            return Err(x_gov::errors::no_proposal_handler_exists().wrap(route));
        }
    }
    result
}

/// The `SubmitProposal` of v1beta1.
pub(crate) fn submit_legacy_proposal(
    ctx: &mut Context<'_>,
    router: &Router<'_>,
    msg: &MsgSubmitProposal,
) -> Result<MsgSubmitProposalResponse> {
    let kind = msg.content.as_ref().map_or("", |content| &content.type_url);
    if kind.starts_with("/ibc.") || kind.starts_with(REMOVED) {
        // They are not registered as kinds of proposals.
        let name = kind.rsplit('.').next().unwrap_or_default();
        let name = match name.trim_end_matches("Proposal") {
            "Upgrade" => "IBCUpgrade",
            other => other,
        };
        return Err(x_gov::errors::invalid_proposal_type().wrap(name));
    }
    if let Some(content) = &msg.content
        && let Some(texts) = wasm::read_old_proposal(content)
    {
        let (title, summary) = texts?;
        return submit_contract_proposal(ctx, router, msg, content, title, summary);
    }
    x_gov::msgs::legacy_submit_proposal(ctx, router, msg)
}

/// Submits a valid proposal as a message that runs it, as `SubmitProposal` does
/// for every kind.
fn submit_contract_proposal(
    ctx: &mut Context<'_>,
    router: &Router<'_>,
    msg: &MsgSubmitProposal,
    content: &Any,
    title: String,
    summary: String,
) -> Result<MsgSubmitProposalResponse> {
    let message = MsgExecLegacyContent {
        content: Some(txdecode::gogo_repack(content)),
        authority: x_auth::bech32(&x_gov::keeper::module_address())?,
    };
    let proposal = v1::MsgSubmitProposal {
        messages: vec![Any::pack(&message)],
        initial_deposit: msg.initial_deposit.clone(),
        proposer: msg.proposer.clone(),
        title,
        summary,
        ..v1::MsgSubmitProposal::default()
    };
    let response = x_gov::msgs::submit_proposal(ctx, router, &proposal)?;
    Ok(MsgSubmitProposalResponse {
        proposal_id: response.proposal_id,
    })
}

/// The package of messages and proposals of the interchain security that Gaia
/// had until v29. It still decodes them, but refuses to run them.
pub(crate) const REMOVED: &str = "/interchain_security.ccv.provider.v1.";

/// Whether a message is one of them. Gaia drops what they contain.
pub(crate) fn is_removed(type_url: &str) -> bool {
    type_url.starts_with(REMOVED)
}

/// Their `ValidateBasic`.
pub(crate) fn validate_removed(msg: &Any) -> Option<Result<()>> {
    let log = "legacy ICS message: cannot submit new transaction with removed ICS provider message type: unauthorized";
    let error = || SdkError::new("gaia", 2, log.to_owned());
    is_removed(&msg.type_url).then(|| Err(error()))
}

#[cfg(test)]
mod tests {
    use crate::{router, wasm};

    /// `messages.txt` lists what `MsgServiceRouter` of Gaia v29.2.1 handles.
    #[test]
    fn knows_every_message_of_gaia() {
        for name in include_str!("../testdata/messages.txt").lines() {
            let is_handled = router::has_handler(name) || wasm::is_wasm_message(name);
            let is_missing = crate::UNSUPPORTED.take().is_some();
            assert!(is_handled != is_missing, "{name}");
        }
        assert!(!router::has_handler("/x"));
        assert!(crate::UNSUPPORTED.take().is_none());
    }

    #[test]
    fn does_what_go_does_with_sdk_messages() {
        let fixtures = include_str!("../testdata/sdk.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }
}
