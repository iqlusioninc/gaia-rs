//! Gaia caps recipients and charges a quadratic surcharge. The shared
//! keeper selects upstream v0.53 account, balance and event order.

use celestia_proto::cosmos::bank::v1beta1::{MsgMultiSend, MsgMultiSendResponse};
use sdk::error::sdk as errors;
use sdk::{Context, Result};
use x_bank::msgs;

const MAX_RECIPIENTS: usize = 500;
const GAS_FACTOR: u64 = 300;

pub(crate) fn multi_send(
    ctx: &mut Context<'_>,
    msg: &MsgMultiSend,
) -> Result<MsgMultiSendResponse> {
    let recipients = msg.outputs.len();
    if recipients > MAX_RECIPIENTS {
        return Err(errors::invalid_request(format!(
            "too many recipients in MultiSend: max {MAX_RECIPIENTS}, got {recipients}"
        )));
    }
    let surcharge = GAS_FACTOR * (recipients * recipients) as u64;
    ctx.gas
        .consume(surcharge, "MultiSend quadratic surcharge")
        .map_err(|_| errors::out_of_gas("MultiSend quadratic surcharge"))?;

    msgs::handle_multi_send(ctx, msg)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use celestia_proto::cosmos::bank::v1beta1::{Input, Output};
    use sdk::coins::Coin;

    use super::*;
    use crate::liquid::tests::{context, delegate, stores};

    /// Whom `delegate` leaves with 4000uatom.
    const SENDER: [u8; 20] = [1; 20];

    fn message(recipients: &[[u8; 20]]) -> MsgMultiSend {
        let coins = |amount| vec![Coin::new("uatom", amount).to_proto()];
        let output = |address: &[u8; 20]| Output {
            address: x_auth::bech32(address).unwrap(),
            coins: coins(5),
        };
        MsgMultiSend {
            inputs: vec![Input {
                address: x_auth::bech32(&SENDER).unwrap(),
                coins: coins(5 * recipients.len() as u64),
            }],
            outputs: recipients.iter().map(output).collect(),
        }
    }

    /// A transfer rewrites a pre-migration balance in the current encoding.
    #[test]
    fn multisend_spends_a_legacy_balance_and_writes_plain_amounts() {
        use prost::Message as _;

        let stores = &mut stores();
        let ctx = &mut context(stores);
        delegate(ctx);
        let key = x_bank::balance_key(&SENDER, "uatom");
        let legacy = Coin::new("uatom", 4000).to_proto().encode_to_vec();
        ctx.set(x_bank::STORE_KEY, key.clone(), legacy).unwrap();
        multi_send(ctx, &message(&[[8; 20], [9; 20]])).unwrap();
        let stored = ctx.get(x_bank::STORE_KEY, &key).unwrap();
        assert_eq!(stored.as_deref(), Some(b"3990".as_slice()));
        for recipient in [[8; 20], [9; 20]] {
            let received = x_bank::get_balance(ctx, &recipient, "uatom").unwrap();
            assert_eq!(received, Coin::new("uatom", 5));
        }
    }

    /// Upstream prepares multi-send recipients before the debit. For a
    /// single send a failed debit must leave the new recipient absent.
    #[test]
    fn single_send_creates_the_account_only_after_a_successful_payment() {
        use celestia_proto::cosmos::bank::v1beta1::MsgSend;

        let stores = &mut stores();
        let ctx = &mut context(stores);
        delegate(ctx);
        ctx.events.take();
        let recipient = [9; 20];
        let address = x_auth::bech32(&recipient).unwrap();
        let mut msg = MsgSend {
            from_address: x_auth::bech32(&SENDER).unwrap(),
            to_address: address.to_ascii_uppercase(),
            amount: vec![Coin::new("uatom", 4_001).to_proto()],
        };
        let error = msgs::handle_send(ctx, &msg).unwrap_err();
        assert_eq!(error.code, 5);
        assert!(!x_auth::has_account(ctx, &recipient).unwrap());
        assert_eq!(ctx.events.len(), 0);

        msg.amount[0] = Coin::new("uatom", 4_000).to_proto();
        msgs::handle_send(ctx, &msg).unwrap();
        assert!(x_auth::has_account(ctx, &recipient).unwrap());
        let received = x_bank::get_balance(ctx, &recipient, "uatom").unwrap();
        assert_eq!(received, Coin::new("uatom", 4_000));
        let events = ctx.events.take();
        let kinds: Vec<_> = events.iter().map(|e| e.r#type.as_str()).collect();
        assert_eq!(
            kinds,
            ["coin_spent", "coin_received", "transfer", "message"]
        );
        assert_eq!(events[2].attributes[0].value, address);
    }

    #[test]
    fn disabled_sends_leave_accounts_untouched_and_keep_the_surcharge() {
        use celestia_proto::cosmos::bank::v1beta1::MsgSend;

        let stores = &mut stores();
        let ctx = &mut context(stores);
        delegate(ctx);
        ctx.events.take();
        let recipient = [9; 20];
        let msg = MsgSend {
            from_address: x_auth::bech32(&SENDER).unwrap(),
            to_address: x_auth::bech32(&recipient).unwrap(),
            amount: vec![Coin::new("uatom", 5).to_proto()],
        };
        x_bank::set_send_enabled(ctx, "uatom", false).unwrap();
        let before = ctx.gas.consumed();
        let error = msgs::handle_send(ctx, &msg).unwrap_err();
        assert_eq!((error.codespace, error.code), ("bank", 5));
        let single = ctx.gas.consumed() - before;
        let before = ctx.gas.consumed();
        let error = multi_send(ctx, &message(&[recipient, recipient])).unwrap_err();
        assert_eq!((error.codespace, error.code), ("bank", 5));
        assert_eq!(ctx.gas.consumed() - before, single + 4 * super::GAS_FACTOR);
        assert_eq!(ctx.events.len(), 0);
        assert!(!x_auth::has_account(ctx, &recipient).unwrap());
        assert_eq!(
            x_bank::get_balance(ctx, &SENDER, "uatom").unwrap(),
            Coin::new("uatom", 4_000)
        );
        x_bank::set_send_enabled(ctx, "uatom", true).unwrap();
        msgs::handle_send(ctx, &msg).unwrap();
        assert_eq!(
            x_bank::get_balance(ctx, &recipient, "uatom").unwrap(),
            Coin::new("uatom", 5)
        );
    }

    #[test]
    fn sends_to_several_accounts() {
        let stores = &mut stores();
        let ctx = &mut context(stores);
        delegate(ctx);
        ctx.events.take();
        let recipients = [[8; 20], [9; 20]];
        multi_send(ctx, &message(&recipients)).unwrap();
        for address in &recipients {
            assert!(x_auth::has_account(ctx, address).unwrap());
            let balance = x_bank::get_balance(ctx, address, "uatom").unwrap();
            assert_eq!(balance, Coin::new("uatom", 5));
        }
        let left = x_bank::get_balance(ctx, &SENDER, "uatom").unwrap();
        assert_eq!(left, Coin::new("uatom", 3_990));
        let events = ctx.events.take();
        let kinds: Vec<_> = events.iter().map(|event| event.r#type.as_str()).collect();
        assert_eq!(
            kinds,
            [
                "message",
                "coin_spent",
                "coin_received",
                "transfer",
                "coin_received",
                "transfer"
            ]
        );
    }

    #[test]
    fn repeated_recipients_keep_their_original_address_spelling() {
        let stores = &mut stores();
        let ctx = &mut context(stores);
        delegate(ctx);
        ctx.events.take();
        let to = [8; 20];
        let mut msg = message(&[to, to]);
        msg.outputs[0].address.make_ascii_uppercase();
        multi_send(ctx, &msg).unwrap();
        let events = ctx.events.take();
        let addresses: Vec<_> = events
            .iter()
            .filter(|event| event.r#type == "transfer")
            .map(|event| event.attributes[0].value.as_str())
            .collect();
        assert_eq!(
            addresses,
            [
                msg.outputs[0].address.as_str(),
                msg.outputs[1].address.as_str()
            ]
        );
        assert_eq!(
            x_bank::get_balance(ctx, &to, "uatom").unwrap(),
            Coin::new("uatom", 10)
        );
    }

    /// Check the upstream order on the message cache, before the caller
    /// rolls back the failed transaction.
    #[test]
    fn recipients_are_prepared_even_when_the_debit_fails() {
        let stores = &mut stores();
        let ctx = &mut context(stores);
        delegate(ctx);
        ctx.events.take();
        let to = [9; 20];
        let mut msg = message(&[to]);
        let amount = Coin::new("uatom", 4_001).to_proto();
        msg.inputs[0].coins = vec![amount.clone()];
        msg.outputs[0].coins = vec![amount];
        let error = multi_send(ctx, &msg).unwrap_err();
        assert_eq!(error.code, 5);
        assert!(x_auth::has_account(ctx, &to).unwrap());
        assert_eq!(ctx.events.len(), 1);
        assert_eq!(ctx.events.events()[0].r#type, "message");
        assert!(x_bank::get_balance(ctx, &to, "uatom").unwrap().is_zero());
    }

    #[test]
    fn charges_for_the_square_of_the_recipients() {
        let stores = &mut stores();
        let ctx = &mut context(stores);
        // Without an input nothing else costs gas.
        let cost = |ctx: &mut Context<'_>, recipients| {
            let mut message = message(&vec![[8; 20]; recipients]);
            message.inputs.clear();
            let before = ctx.gas.consumed();
            let error = multi_send(ctx, &message).unwrap_err();
            (ctx.gas.consumed() - before, error.codespace, error.code)
        };
        assert_eq!(cost(ctx, 1), (300, "bank", 2));
        assert_eq!(cost(ctx, 500), (75_000_000, "bank", 2));
        assert_eq!(cost(ctx, 501), (0, "sdk", 18));
    }
}
