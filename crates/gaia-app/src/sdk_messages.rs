//! Messages of the Cosmos SDK that differ from Celestia's in small ways.

use celestia_proto::cosmos::gov::v1::{MsgExecLegacyContent, MsgExecLegacyContentResponse};
use celestia_proto::cosmos::gov::v1beta1::{
    MsgSubmitProposal, MsgSubmitProposalResponse, TextProposal,
};
use prost::Name;
use sdk::{Context, Result};

use crate::router::Router;
use crate::unsupported;

/// `ExecLegacyContent`. Gaia's only route for old kinds of proposals is that of
/// texts, which do nothing.
pub(crate) fn exec_legacy_content(
    ctx: &mut Context<'_>,
    msg: &MsgExecLegacyContent,
) -> Result<MsgExecLegacyContentResponse> {
    let result = x_gov::msgs::exec_legacy_content(ctx, msg);
    let is_text = |content: &celestia_proto::Any| content.type_url == TextProposal::type_url();
    if msg.content.as_ref().is_some_and(is_text)
        && let Err(error) = &result
        && *error == x_gov::errors::no_proposal_handler_exists().wrap("gov")
    {
        return Ok(MsgExecLegacyContentResponse {});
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
    if ["/interchain_security.", "/ibc."]
        .iter()
        .any(|package| kind.starts_with(package))
    {
        return Err(unsupported(&format!("a proposal of the type {kind}")));
    }
    x_gov::msgs::legacy_submit_proposal(ctx, router, msg)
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
