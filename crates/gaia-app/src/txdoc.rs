//! Decodes transactions, and checks their signatures.
//!
//! The shared decoder knows Celestia's messages, not Gaia's own. It gets a
//! [`stand_in`] for each of those: a message that it knows, with the same
//! signer. The ante handler then only needs the original to check signatures.

use celestia_proto::Any;
use celestia_proto::cosmos::authz::v1beta1::MsgExec;
use celestia_proto::cosmos::bank::v1beta1::MsgSend;
use prost::encoding::{DecodeContext, WireType, decode_key, decode_varint, skip_field};
use prost::encoding::{encode_key, encode_varint};
use prost::{Message, Name};
use sdk::error::sdk as errors;
use sdk::tx::Tx;
use sdk::{Context, ExecMode, Result};
use serde_json::{Value, json};
use x_ante::pubkey::PubKey;
use x_ante::signing::SignerData;
use x_ante::txview::{self, SigData};
use x_ante::{StoreDeps, aminojson, sigverify};

use crate::unsupported;
use crate::wasm::{MsgExecuteContract, check_json, escape_html};

/// `SIGN_MODE_LEGACY_AMINO_JSON`.
const AMINO_JSON: i32 = 127;

/// A decoded transaction.
pub(crate) struct Decoded {
    /// With the original bytes, but with stand-ins as its messages.
    pub(crate) tx: Tx,
    /// The messages.
    pub(crate) messages: Vec<Any>,
    /// What the stand-ins are for, if there are any.
    replaced: Option<Replaced>,
}

/// The messages that the decoder does not know.
struct Replaced {
    messages: Vec<MsgExecuteContract>,
    /// The transaction's body with stand-ins for them.
    body: Vec<u8>,
}

/// `DefaultTxDecoder`.
pub(crate) fn decode(bytes: &[u8]) -> Result<Decoded> {
    // The error may not be the transaction's.
    let decode = |bytes: &[u8]| {
        txdecode::default_tx_decode(bytes)
            .map_err(|e| unsupported(&format!("a transaction ({})", e.log)))
    };
    let Some((original, replaced)) = with_stand_ins(bytes)? else {
        let tx = decode(bytes)?;
        let messages = tx.gogo_msgs().to_vec();
        return Ok(Decoded {
            tx,
            messages,
            replaced: None,
        });
    };
    let mut tx = decode(&replaced)?;
    let mut messages = tx.gogo_msgs().to_vec();
    for (message, original) in messages.iter_mut().zip(original.messages) {
        if let Some(original) = original {
            *message = original;
        }
    }
    tx.tx_bytes = bytes.to_vec();
    let body = std::mem::replace(&mut tx.body_bytes, original.body);
    Ok(Decoded {
        tx,
        messages,
        replaced: Some(Replaced {
            messages: original.unknown,
            body,
        }),
    })
}

struct Original {
    body: Vec<u8>,
    /// Those of the messages that have a stand-in.
    messages: Vec<Option<Any>>,
    unknown: Vec<MsgExecuteContract>,
}

/// The transaction with stand-ins, if it needs any.
fn with_stand_ins(bytes: &[u8]) -> Result<Option<(Original, Vec<u8>)>> {
    let mut original = None;
    let mut failed = None;
    let replaced = replace_field(bytes, |body| {
        let mut unknown = vec![];
        let mut messages = vec![];
        let replaced = replace_field(body, |bytes| {
            // The decoder reports what is not a message.
            let message = Any::decode(bytes).ok()?;
            let replaced = stand_in(&message, &mut unknown).unwrap_or_else(|error| {
                failed = Some(error);
                None
            });
            messages.push(replaced.is_some().then_some(message));
            replaced.map(|any| any.encode_to_vec())
        })?;
        if unknown.is_empty() {
            return None;
        }
        original = Some(Original {
            body: body.to_vec(),
            messages,
            unknown,
        });
        Some(replaced)
    });
    match (failed, original, replaced) {
        (Some(error), ..) => Err(error),
        (None, Some(original), Some(replaced)) => Ok(Some((original, replaced))),
        // Including what is not a transaction, which the decoder rejects.
        _ => Ok(None),
    }
}

/// The bytes of a message, with what `replace` returns for its field 1.
fn replace_field(
    mut bytes: &[u8],
    mut replace: impl FnMut(&[u8]) -> Option<Vec<u8>>,
) -> Option<Vec<u8>> {
    let mut out = vec![];
    while !bytes.is_empty() {
        let field = bytes;
        let (tag, wire_type) = decode_key(&mut bytes).ok()?;
        if tag != 1 || wire_type != WireType::LengthDelimited {
            skip_field(wire_type, tag, &mut bytes, DecodeContext::default()).ok()?;
            out.extend_from_slice(&field[..field.len() - bytes.len()]);
            continue;
        }
        let len = usize::try_from(decode_varint(&mut bytes).ok()?).ok()?;
        let (value, rest) = bytes.split_at_checked(len)?;
        bytes = rest;
        if let Some(value) = replace(value) {
            encode_key(1, WireType::LengthDelimited, &mut out);
            encode_varint(value.len() as u64, &mut out);
            out.extend_from_slice(&value);
        } else {
            out.extend_from_slice(&field[..field.len() - bytes.len()]);
        }
    }
    Some(out)
}

/// What the decoder gets instead of a message, if it does not know the message
/// or one inside it. Adds the unknown ones to `unknown`.
fn stand_in(message: &Any, unknown: &mut Vec<MsgExecuteContract>) -> Result<Option<Any>> {
    if message.type_url == MsgExecuteContract::type_url() {
        let original: MsgExecuteContract = decode_exactly(message)?;
        let replaced = placeholder(unknown.len(), original.sender.clone());
        unknown.push(original);
        return Ok(Some(Any::pack(&replaced)));
    }
    if message.type_url != MsgExec::type_url() {
        return Ok(None);
    }
    let Ok(mut exec) = MsgExec::decode(message.value.as_slice()) else {
        return Ok(None);
    };
    let before = unknown.len();
    for inner in &mut exec.msgs {
        if let Some(replaced) = stand_in(inner, unknown)? {
            *inner = replaced;
        }
    }
    if unknown.len() == before {
        return Ok(None);
    }
    decode_exactly::<MsgExec>(message)?;
    Ok(Some(Any::pack(&exec)))
}

/// Decodes a message of which nothing is lost. Go rejects unknown fields, for
/// one.
fn decode_exactly<M: Message + Default>(message: &Any) -> Result<M> {
    M::decode(message.value.as_slice())
        .ok()
        .filter(|decoded| decoded.encode_to_vec() == message.value)
        .ok_or_else(|| unsupported("a contract message with an unusual encoding"))
}

fn placeholder(index: usize, sender: String) -> MsgSend {
    MsgSend {
        from_address: sender,
        // No other message can have it, so that the sign bytes show where
        // this one is.
        to_address: format!("instead of contract message {index}"),
        amount: vec![],
    }
}

/// `SigVerificationDecorator`.
pub(crate) fn verify_signatures(
    ctx: &mut Context<'_>,
    decoded: &Decoded,
    deps: &StoreDeps,
) -> x_ante::R<()> {
    let tx = &decoded.tx;
    let signatures = txview::signatures_v2(tx)?;
    let Some(replaced) = decoded.replaced.as_ref().filter(|_| {
        signatures
            .iter()
            .any(|s| !matches!(s.data, Some(SigData::Single { mode: 1, .. })))
    }) else {
        return sigverify::sig_verification(ctx, tx, false, deps);
    };

    // Everything but the signatures.
    let mode = std::mem::replace(&mut ctx.mode, ExecMode::ReCheck);
    let result = sigverify::sig_verification(ctx, tx, false, deps);
    ctx.mode = mode;
    result?;

    let mut with_stand_ins = tx.clone();
    with_stand_ins.body_bytes.clone_from(&replaced.body);
    for (signature, signer) in signatures.iter().zip(txview::signers(tx)?) {
        let Some(SigData::Single {
            mode: AMINO_JSON,
            signature,
        }) = &signature.data
        else {
            return Err(unsupported("how a contract message is signed").into());
        };
        // The decorator above consumed the gas for this.
        let gas = ctx.gas.clone();
        let account = x_auth::get_account(ctx, &signer)?;
        ctx.gas = gas;
        let account = account.ok_or_else(|| errors::unknown_address("signer"))?;
        let key = account
            .pub_key()
            .ok_or_else(|| errors::invalid_pub_key("pubkey on account is not set"))?;
        let key = PubKey::from_any(key)?;
        let data = SignerData {
            address: account.address_str().to_owned(),
            chain_id: ctx.header.chain_id.clone(),
            account_number: account.account_number(),
            sequence: account.sequence(),
            pub_key: key.to_any(),
        };
        let doc = aminojson::sign_bytes(&data, &with_stand_ins).map_err(errors::unauthorized)?;
        let doc = amino_doc(&doc, &replaced.messages)?;
        if !key.verify_signature(doc.as_bytes(), signature)? {
            return Err(errors::unauthorized("signature verification failed").into());
        }
    }
    Ok(())
}

/// Puts the messages back into a document that was made with stand-ins.
fn amino_doc(doc: &[u8], messages: &[MsgExecuteContract]) -> Result<String> {
    let mut doc = String::from_utf8_lossy(doc).into_owned();
    for (index, message) in messages.iter().enumerate() {
        let to = placeholder(index, String::new()).to_address;
        let stand_in = json!({
            "type": "cosmos-sdk/MsgSend",
            "value": {"amount": [], "from_address": message.sender, "to_address": to},
        });
        let original = json!({
            "type": "wasm/MsgExecuteContract",
            "value": {
                "contract": message.contract,
                "funds": message.funds.iter().map(|coin| {
                    json!({"amount": coin.amount, "denom": coin.denom})
                }).collect::<Vec<_>>(),
                "msg": inline_json(&message.msg)?,
                "sender": message.sender,
            },
        });
        let stand_in = stand_in.to_string();
        if doc.matches(&stand_in).count() != 1 {
            return Err(unsupported("the sign bytes of a contract message"));
        }
        doc = doc.replace(&stand_in, &escape_html(&original.to_string()));
    }
    Ok(doc)
}

/// Go decodes and encodes it, which sorts keys.
fn inline_json(message: &[u8]) -> Result<Value> {
    fn has_uncertain_number(value: &Value) -> bool {
        match value {
            // Go turns them into floats.
            Value::Number(n) => n.as_i64().is_none_or(|n| n.unsigned_abs() > 1 << 53),
            Value::Array(values) => values.iter().any(has_uncertain_number),
            Value::Object(values) => values.values().any(has_uncertain_number),
            Value::Null | Value::Bool(_) | Value::String(_) => false,
        }
    }
    check_json(message)?;
    let value: Value =
        serde_json::from_slice(message).map_err(|e| errors::json_unmarshal(e.to_string()))?;
    if has_uncertain_number(&value) {
        return Err(unsupported("a contract message with a large number"));
    }
    Ok(value)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use celestia_proto::cosmos::auth::v1beta1::BaseAccount;
    use celestia_proto::cosmos::tx::v1beta1::{AuthInfo, TxBody, TxRaw};
    use sdk::Header;
    use sdk::store::{Kind, MultiStore};

    use super::*;

    /// A mainnet transaction (height 34394737) with a contract message and an
    /// amino JSON signature.
    const AMINO_TX: &str = "0a83020a80020a242f636f736d7761736d2e7761736d2e76312e4d736745786563757465436f6e747261637412d7010a2d636f736d6f73316a357336337a753478726a30386564786564377577343963676a76336839637472746b7966651241636f736d6f7331746c307074646d6c7a3432327a35706a32307a756a7a797433633936717032673976703833756a3970796a3871393934747a68736c37376164721a637b2272656d6f76655f636f6c6c656374696f6e5f626964223a7b226964223a2235316532636165616432626465653634353464653636373964663066383762396464383335316534393132393732646631383739643836663836623362363366227d7d12680a510a460a1f2f636f736d6f732e63727970746f2e736563703235366b312e5075624b657912230a2102a6f9490c3a564fa2aaddb6ec4e163c39d1c0dcd133d25f79779590b7d9d7673912040a02087f18e00c12130a0d0a057561746f6d120431333434109bd50d1a402a31d2ac27fff38335bebe2dbb223cd1a160c8459440b83feff82a28ba9db30b326de2455369f5cc65f3327c36c8020ae018ced294d36d53cb5bbb22d3226819";
    const SEQUENCE: u64 = 1632;
    const ACCOUNT: u64 = 3_694_653;

    fn verify(tx: &[u8], sequence: u64) -> x_ante::R<()> {
        crate::use_cosmos_addresses().unwrap();
        sdk::version::set_app_version(12);
        let decoded = decode(tx).unwrap();
        let mut stores = MultiStore::new();
        stores.mount(x_auth::STORE_KEY, Kind::Iavl).unwrap();
        let header = Header {
            height: 34_394_737,
            chain_id: "cosmoshub-4".into(),
            ..Header::default()
        };
        let ctx = &mut Context::new(&mut stores, header, ExecMode::Finalize);
        let raw = TxRaw::decode(tx).unwrap();
        let auth_info = AuthInfo::decode(raw.auth_info_bytes.as_slice()).unwrap();
        let signer = txview::signers(&decoded.tx).unwrap().remove(0);
        let account = x_auth::Account::Base(BaseAccount {
            address: x_auth::bech32(&signer).unwrap(),
            pub_key: Some(auth_info.signer_infos[0].public_key.clone().unwrap()),
            account_number: ACCOUNT,
            sequence,
        });
        x_auth::set_account(ctx, &account).unwrap();
        verify_signatures(ctx, &decoded, &StoreDeps::new(None))
    }

    #[test]
    fn checks_amino_signatures_of_contract_messages() {
        let tx = hex::decode(AMINO_TX).unwrap();
        verify(&tx, SEQUENCE).unwrap();
        assert!(verify(&tx, SEQUENCE + 1).is_err());

        // The signature covers the message to the contract.
        let id = tx.windows(4).position(|part| part == b"51e2").unwrap();
        let mut changed = tx;
        changed[id] = b'6';
        assert!(verify(&changed, SEQUENCE).is_err());
    }

    fn contract_message() -> Any {
        Any::pack(&MsgExecuteContract {
            sender: "cosmos1j5s63zu4xrj08edxed7uw49cgjv3h9ctrtkyfe".into(),
            contract: "cosmos1tl0ptdmlz422z5pj20zujzyt3c96qp2g9vp83uj9pyj8q994tzhsl77adr".into(),
            msg: br#"{"b":{"y":"<&>"},"a":1}"#.to_vec(),
            funds: vec![],
        })
    }

    fn with_messages(messages: Vec<Any>) -> Vec<u8> {
        let tx = hex::decode(AMINO_TX).unwrap();
        let mut raw = TxRaw::decode(tx.as_slice()).unwrap();
        let body = TxBody {
            messages,
            ..TxBody::default()
        };
        raw.body_bytes = body.encode_to_vec();
        raw.encode_to_vec()
    }

    #[test]
    fn decodes_contract_messages_inside_others() {
        crate::use_cosmos_addresses().unwrap();
        let exec = Any::pack(&MsgExec {
            grantee: "cosmos1j5s63zu4xrj08edxed7uw49cgjv3h9ctrtkyfe".into(),
            msgs: vec![contract_message()],
        });
        let messages = vec![contract_message(), exec];
        let bytes = with_messages(messages.clone());
        let decoded = decode(&bytes).unwrap();
        assert_eq!(decoded.messages, messages);
        assert_eq!(decoded.tx.tx_bytes, bytes);
        let body = TxBody::decode(decoded.tx.body_bytes.as_slice()).unwrap();
        assert_eq!(body.messages, messages);
        assert_eq!(decoded.replaced.unwrap().messages.len(), 2);
    }

    #[test]
    fn refuses_contract_messages_with_unknown_fields() {
        crate::use_cosmos_addresses().unwrap();
        let mut message = contract_message();
        message.value.extend_from_slice(&[0x38, 1]);
        assert!(decode(&with_messages(vec![message])).is_err());
        assert!(crate::UNSUPPORTED.take().is_some());
    }

    #[test]
    fn puts_messages_into_sign_docs_as_go_does() {
        let message: MsgExecuteContract = crate::router::decode(&contract_message()).unwrap();
        let doc = format!(
            r#"{{"msgs":[{{"type":"cosmos-sdk/MsgSend","value":{{"amount":[],"from_address":"{}","to_address":"instead of contract message 0"}}}}]}}"#,
            message.sender
        );
        let expected = format!(
            r#"{{"msgs":[{{"type":"wasm/MsgExecuteContract","value":{{"contract":"{}","funds":[],"msg":{{"a":1,"b":{{"y":"\u003c\u0026\u003e"}}}},"sender":"{}"}}}}]}}"#,
            message.contract, message.sender
        );
        let messages = [message];
        assert_eq!(amino_doc(doc.as_bytes(), &messages).unwrap(), expected);
        assert!(amino_doc(b"{}", &messages).is_err());
        assert!(inline_json(br#"{"a":1.5}"#).is_err());
    }
}
