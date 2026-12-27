#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

use celestia_proto::cosmos::base::v1beta1::Coin;
use celestia_proto::cosmos::distribution::v1beta1::MsgFundCommunityPool;
use celestia_proto::cosmos::staking::v1beta1::{MsgDelegate, MsgUndelegate};
use celestia_proto::ibc::applications::transfer::v1::MsgTransfer;

use super::*;
use crate::handshake::tests::with_chain;

/// Gaia v29.2.1 fails with these codes, not with the one of a panic.
#[test]
fn an_amount_that_is_not_there_is_zero() {
    with_chain(|ctx, router| {
        let sender = x_auth::bech32(&[1; 20]).unwrap();
        let validator = sdk::address::to_bech32("cosmosvaloper", &[2; 20]);
        let coin = Coin {
            denom: "uatom".into(),
            amount: String::new(),
        };
        let coins = vec![coin.clone()];
        let send = Any::pack(&bank::v1beta1::MsgSend {
            from_address: sender.clone(),
            to_address: sender.clone(),
            amount: coins.clone(),
        });
        let delegate = Any::pack(&MsgDelegate {
            delegator_address: sender.clone(),
            validator_address: validator.clone(),
            amount: Some(coin.clone()),
        });
        let undelegate = Any::pack(&MsgUndelegate {
            delegator_address: sender.clone(),
            validator_address: validator,
            amount: None,
        });
        let fund = Any::pack(&MsgFundCommunityPool {
            amount: coins,
            depositor: sender.clone(),
        });
        let transfer = Any::pack(&MsgTransfer {
            source_port: "transfer".into(),
            source_channel: "channel-7".into(),
            token: Some(coin),
            sender: sender.clone(),
            receiver: sender,
            timeout_timestamp: 1,
            ..MsgTransfer::default()
        });
        for (message, codespace, code) in [
            (send, "sdk", 10),
            (delegate, "sdk", 18),
            (undelegate, "sdk", 18),
            (fund, "sdk", 10),
            (transfer.clone(), "ibc", 6),
        ] {
            let error = router.handle(ctx, &message).unwrap_err();
            let found = (error.codespace, error.code);
            assert_eq!(found, (codespace, code), "{}", message.type_url);
        }
        // Also before a transaction runs.
        assert_eq!(router.validate_basic(&transfer).unwrap_err().code, 6);
    });
}

#[test]
fn runs_messages_with_gaias_types_inside() {
    let fixtures = include_str!("../../testdata/nested_types.json");
    crate::go_cases::repeat(fixtures, 1_700_000_000);
}
