//! `MsgMultiSend`, which Gaia makes more expensive the more recipients it has.
//! The rest is that of cosmos-sdk v0.53, which creates the recipients' accounts
//! before it moves any coins. The shared one is that of v0.50.

use celestia_proto::cosmos::bank::v1beta1::{Input, MsgMultiSend, MsgMultiSendResponse, Output};
use sdk::coins::Coins;
use sdk::error::sdk as errors;
use sdk::event::event;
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

    let input = match msg.inputs.as_slice() {
        [] => return Err(msgs::errors::no_inputs()),
        [input] => input,
        _ => return Err(msgs::errors::multiple_senders()),
    };
    if msg.outputs.is_empty() {
        return Err(msgs::errors::no_outputs());
    }
    msgs::validate_input_outputs(input, &msg.outputs)?;
    msgs::is_send_enabled_coins(ctx, &Coins::from_proto(&input.coins)?)?;
    for output in &msg.outputs {
        if x_bank::is_blocked(&x_auth::parse_bech32(&output.address)?) {
            return Err(errors::unauthorized(format!(
                "{} is not allowed to receive funds",
                output.address
            )));
        }
    }
    move_coins(ctx, input, &msg.outputs)?;
    Ok(MsgMultiSendResponse {})
}

/// `InputOutputCoins`.
fn move_coins(ctx: &mut Context<'_>, input: &Input, outputs: &[Output]) -> Result<()> {
    let sender = x_auth::parse_bech32(&input.address)?;
    let from_sender = || ("sender", input.address.clone());
    ctx.events.emit(event("message", [from_sender()]));
    for output in outputs {
        let recipient = x_auth::parse_bech32(&output.address)?;
        if !x_auth::has_account(ctx, &recipient)? {
            let account = x_auth::new_account_with_address(ctx, &recipient)?;
            x_auth::set_account(ctx, &account)?;
        }
    }
    x_bank::sub_unlocked_coins(ctx, &sender, &Coins::from_proto(&input.coins)?)?;
    for output in outputs {
        let coins = Coins::from_proto(&output.coins)?;
        x_bank::add_coins(ctx, &x_auth::parse_bech32(&output.address)?, &coins)?;
        ctx.events.emit(event(
            "transfer",
            [
                ("recipient", output.address.clone()),
                from_sender(),
                ("amount", coins.to_string()),
            ],
        ));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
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
