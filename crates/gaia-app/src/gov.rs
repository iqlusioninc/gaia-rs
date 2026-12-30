//! Governance votes, which Gaia only takes from those who staked enough. It
//! checks that in the ante handler, for contracts, and in the message server.

use celestia_proto::Any;
use celestia_proto::cosmos::authz::v1beta1::MsgExec;
use celestia_proto::cosmos::gov::{v1, v1beta1};
use math::{Int, LegacyDec};
use prost::Name;
use sdk::{Context, Result, SdkError};
use x_staking::types::Delegation;
use x_transfer::relay::acc_address;

use crate::router::decode;

/// `minStakedTokens`: 1 ATOM.
const MIN_STAKE: u64 = 1_000_000;
/// `maxDelegationsChecked`.
const MAX_DELEGATIONS: usize = 100;
/// `maxWrappedMessageDepth`.
const MAX_DEPTH: u32 = 20;

fn error(code: u32, log: &str) -> SdkError {
    SdkError::new("gaia", code, log)
}

/// `GovVoteDecorator`.
pub(crate) fn check_votes(ctx: &mut Context<'_>, messages: &[Any]) -> Result<()> {
    messages.iter().try_for_each(|msg| check_vote(ctx, msg, 0))
}

fn check_vote(ctx: &mut Context<'_>, msg: &Any, depth: u32) -> Result<()> {
    if depth >= MAX_DEPTH {
        return Err(
            error(11, "nested message limit exceeded").wrap("too many wrapped sdk messages")
        );
    }
    let compatible = txdecode::prost_compatible(msg);
    let msg = compatible.as_ref().unwrap_or(msg);
    if msg.type_url == MsgExec::type_url() {
        let exec: MsgExec = decode(msg)?;
        return (exec.msgs.iter()).try_for_each(|msg| check_vote(ctx, msg, depth + 1));
    }
    match voter(msg)? {
        Some(voter) => check_stake(ctx, &acc_address(&voter)?),
        None => Ok(()),
    }
}

/// Who votes, if the message is a vote.
fn voter(msg: &Any) -> Result<Option<String>> {
    Ok(Some(match msg.type_url.as_str() {
        url if url == v1::MsgVote::type_url() => decode::<v1::MsgVote>(msg)?.voter,
        url if url == v1::MsgVoteWeighted::type_url() => decode::<v1::MsgVoteWeighted>(msg)?.voter,
        url if url == v1beta1::MsgVote::type_url() => decode::<v1beta1::MsgVote>(msg)?.voter,
        url if url == v1beta1::MsgVoteWeighted::type_url() => {
            decode::<v1beta1::MsgVoteWeighted>(msg)?.voter
        }
        _ => return Ok(None),
    }))
}

/// `GovVoteMessageHandler`: a contract that sends a vote must have the stake,
/// whoever the vote says is the voter.
pub(crate) fn is_vote(type_url: &str) -> bool {
    let votes = [
        v1::MsgVote::type_url(),
        v1::MsgVoteWeighted::type_url(),
        v1beta1::MsgVote::type_url(),
        v1beta1::MsgVoteWeighted::type_url(),
    ];
    votes.iter().any(|url| url == type_url)
}

/// `ValidateVoterStake`.
pub(crate) fn check_stake(ctx: &mut Context<'_>, voter: &[u8]) -> Result<()> {
    let min = LegacyDec::from_int(&Int::from_u64(MIN_STAKE));
    let mut stake = LegacyDec::zero();
    let prefix = x_staking::keys::delegations(voter);
    let mut delegations = ctx.prefix_iter(x_staking::STORE_KEY, &prefix)?;
    // Stopping early matters: every further delegation costs gas.
    for _ in 0..MAX_DELEGATIONS {
        let Some((_, delegation)) = delegations.next(ctx)? else {
            break;
        };
        let delegation = Delegation::decode(&delegation)?;
        let operator = x_staking::addr::val_from_string(&delegation.validator_address)?;
        if let Some(validator) = x_staking::store::get_validator(ctx, &operator)? {
            let tokens = validator.tokens_from_shares_truncated(&delegation.shares)?;
            stake = stake
                .checked_add(&tokens)
                .map_err(|e| sdk::error::go_panic(e.to_string()))?;
            if stake >= min {
                return Ok(());
            }
        }
    }
    Err(error(9, "insufficient stake").wrap(format!(
        "insufficient stake for voting - min required {min}"
    )))
}

macro_rules! handlers {
    ($($name:ident: $module:ident::$message:ident => $handler:ident -> $response:ident,)*) => {
        $(pub(crate) fn $name(
            ctx: &mut Context<'_>,
            msg: &$module::$message,
        ) -> Result<$module::$response> {
            check_stake(ctx, &acc_address(&msg.voter)?)?;
            x_gov::msgs::$handler(ctx, msg)
        })*
    };
}

handlers! {
    vote: v1::MsgVote => vote -> MsgVoteResponse,
    vote_weighted: v1::MsgVoteWeighted => vote_weighted -> MsgVoteWeightedResponse,
    legacy_vote: v1beta1::MsgVote => legacy_vote -> MsgVoteResponse,
    legacy_vote_weighted: v1beta1::MsgVoteWeighted =>
        legacy_vote_weighted -> MsgVoteWeightedResponse,
}

#[cfg(test)]
mod proposals {
    #[test]
    fn runs_proposals_as_gaia_does() {
        let fixtures = include_str!("../testdata/proposals.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use celestia_proto::cosmos::staking::v1beta1::MsgDelegate;
    use sdk::coins::Coin;

    use super::*;
    use crate::liquid::tests::{context, delegate, stores};

    /// Whom `delegate` gives a stake of 1000uatom.
    const VOTER: [u8; 20] = [1; 20];

    fn vote_message() -> Any {
        Any::pack(&v1beta1::MsgVote {
            proposal_id: 1,
            voter: x_auth::bech32(&VOTER).unwrap(),
            option: 1,
        })
    }

    fn stake(ctx: &mut Context<'_>, validator_address: &str, amount: u64) {
        x_bank::set_balance(ctx, &VOTER, &Coin::new("uatom", amount)).unwrap();
        let message = MsgDelegate {
            delegator_address: x_auth::bech32(&VOTER).unwrap(),
            validator_address: validator_address.into(),
            amount: Some(Coin::new("uatom", amount).to_proto()),
        };
        x_staking::handle_delegate(ctx, &message).unwrap();
    }

    #[test]
    fn takes_votes_only_with_enough_stake() {
        let stores = &mut stores();
        let ctx = &mut context(stores);
        let validator = delegate(ctx);
        let exec = |msg| {
            Any::pack(&MsgExec {
                grantee: String::new(),
                msgs: vec![msg],
            })
        };
        let messages = [vote_message(), exec(vote_message())];

        stake(ctx, &validator, MIN_STAKE - 1_001);
        for message in &messages {
            let error = check_votes(ctx, std::slice::from_ref(message)).unwrap_err();
            assert_eq!((error.codespace, error.code), ("gaia", 9));
            assert_eq!(
                error.log,
                "insufficient stake for voting - min required 1000000.000000000000000000: \
                 insufficient stake"
            );
        }
        let vote: v1beta1::MsgVote = decode(&vote_message()).unwrap();
        assert_eq!(legacy_vote(ctx, &vote).unwrap_err().code, 9);
        let url = v1::MsgVoteWeighted::type_url();
        assert!(is_vote(&url));
        assert_eq!(check_stake(ctx, &VOTER).unwrap_err().code, 9);
        assert!(!is_vote(&MsgExec::type_url()));

        stake(ctx, &validator, 1);
        check_votes(ctx, &messages).unwrap();
        check_stake(ctx, &VOTER).unwrap();
        // There is no such proposal yet.
        assert_eq!(legacy_vote(ctx, &vote).unwrap_err().codespace, "gov");
        let voting = [
            &[x_gov::VOTING_PERIOD_PROPOSAL_PREFIX][..],
            &1u64.to_be_bytes(),
        ]
        .concat();
        ctx.set(x_gov::STORE_KEY, voting, vec![1]).unwrap();
        ctx.events.take();
        legacy_vote(ctx, &vote).unwrap();
        assert_eq!(ctx.events.take()[0].r#type, "proposal_vote");
    }

    // Gaia checks stake before ballot errors. Accepted replacements preserve
    // v1 weight spelling, while the legacy wire format supplies scaled integers.
    #[test]
    fn weighted_votes_keep_gaia_admission_and_replace_the_same_record() {
        use cosmos_sdk_store::{governance, length_prefixed};
        use prost::Message;

        let stores = &mut stores();
        let ctx = &mut context(stores);
        let validator = delegate(ctx);
        let option = |option, weight: &str| v1::WeightedVoteOption {
            option,
            weight: weight.to_owned(),
        };
        let mut message = v1::MsgVoteWeighted {
            proposal_id: 17,
            voter: x_auth::bech32(&VOTER).unwrap(),
            options: vec![option(1, "0.25"), option(1, "0.750")],
            metadata: "v1 ballot".to_owned(),
        };
        let err = vote_weighted(ctx, &message).unwrap_err();
        assert_eq!((err.codespace, err.code), ("gaia", 9));
        stake(ctx, &validator, MIN_STAKE);
        let err = vote_weighted(ctx, &message).unwrap_err();
        assert_eq!((err.codespace, err.code), ("gov", 7));
        assert_eq!(err.log, "duplicated vote option: invalid vote option");
        message.options[1].option = 3;
        let err = vote_weighted(ctx, &message).unwrap_err();
        assert_eq!((err.codespace, err.code), ("gov", 3));
        let index = governance::voting_period(ctx.sdk_version(), 17).unwrap();
        ctx.set(x_gov::STORE_KEY, index.to_vec(), vec![1]).unwrap();
        let key = governance::vote(17, &length_prefixed(&VOTER).unwrap());
        assert!(!ctx.has(x_gov::STORE_KEY, &key).unwrap());
        vote_weighted(ctx, &message).unwrap();
        let read = |ctx: &mut Context<'_>| {
            let raw = ctx.get(x_gov::STORE_KEY, &key).unwrap().unwrap();
            v1::Vote::decode(raw.as_slice()).unwrap()
        };
        let first = read(ctx);
        assert_eq!(first.options, message.options);
        assert_eq!(first.metadata, message.metadata);
        let legacy = v1beta1::MsgVoteWeighted {
            proposal_id: 17,
            voter: message.voter,
            options: vec![v1beta1::WeightedVoteOption {
                option: 2,
                weight: "1000000000000000000".to_owned(),
            }],
        };
        legacy_vote_weighted(ctx, &legacy).unwrap();
        let replacement = read(ctx);
        assert!(replacement.metadata.is_empty());
        assert_eq!(replacement.options, [option(2, "1.000000000000000000")]);
    }

    #[test]
    fn tally_removes_votes_only_after_a_successful_walk() {
        use cosmos_sdk_store::{governance, length_prefixed};

        let stores = &mut stores();
        let ctx = &mut context(stores);
        delegate(ctx);
        let vote = v1::Vote {
            proposal_id: 18,
            voter: x_auth::bech32(&VOTER).unwrap(),
            options: vec![v1::WeightedVoteOption {
                option: 1,
                weight: "1".to_owned(),
            }],
            metadata: String::new(),
        };
        x_gov::set_vote(ctx, &vote).unwrap();
        let key = governance::vote(18, &length_prefixed(&VOTER).unwrap());
        let later = governance::vote(18, &length_prefixed(&[2; 20]).unwrap());
        ctx.set(x_gov::STORE_KEY, later.clone(), vec![0xff])
            .unwrap();
        // A decoding error on a later key leaves even earlier ballots alone.
        assert!(x_gov::tally::count_votes(ctx, 18).is_err());
        assert!(ctx.has(x_gov::STORE_KEY, &key).unwrap());
        ctx.delete(x_gov::STORE_KEY, &later).unwrap();
        x_gov::tally::count_votes(ctx, 18).unwrap();
        assert!(!ctx.has(x_gov::STORE_KEY, &key).unwrap());
    }

    #[test]
    fn limits_how_deep_messages_are_nested() {
        let stores = &mut stores();
        let ctx = &mut context(stores);
        let nested = |depth| {
            (0..depth).fold(Any::pack(&MsgExec::default()), |inner, _| {
                Any::pack(&MsgExec {
                    grantee: String::new(),
                    msgs: vec![inner],
                })
            })
        };
        check_votes(ctx, &[nested(19)]).unwrap();
        assert_eq!(check_votes(ctx, &[nested(20)]).unwrap_err().code, 11);
    }
}
