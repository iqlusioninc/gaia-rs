//! `MsgUpdateParams` of the modules that are not in Gaia or that the shared
//! crates have with other rules. Only governance may send these messages. A
//! failed proposal keeps the error's text.

use celestia_core_proto::tendermint::types::{
    AbciParams, BlockParams, ConsensusParams, EvidenceParams, ValidatorParams, VersionParams,
};
pub(crate) use celestia_proto::cosmos::auth::v1beta1::MsgUpdateParams as Auth;
use celestia_proto::cosmos::auth::v1beta1::MsgUpdateParamsResponse as AuthResponse;
pub(crate) use celestia_proto::cosmos::consensus::v1::MsgUpdateParams as Consensus;
use celestia_proto::cosmos::consensus::v1::MsgUpdateParamsResponse as ConsensusResponse;
pub(crate) use celestia_proto::ibc::applications::interchain_accounts::host::v1::MsgUpdateParams as Host;
use celestia_proto::ibc::applications::interchain_accounts::host::v1::MsgUpdateParamsResponse as HostResponse;
pub(crate) use celestia_proto::ibc::applications::transfer::v1::MsgUpdateParams as Transfer;
use celestia_proto::ibc::applications::transfer::v1::MsgUpdateParamsResponse as TransferResponse;
pub(crate) use celestia_proto::ibc::core::client::v1::MsgUpdateParams as Clients;
use celestia_proto::ibc::core::client::v1::MsgUpdateParamsResponse as ClientsResponse;
pub(crate) use celestia_proto::ibc::core::connection::v1::MsgUpdateParams as Connections;
use celestia_proto::ibc::core::connection::v1::MsgUpdateParamsResponse as ConnectionsResponse;
use prost::Message;
use sdk::error::{go_panic, internal};
use sdk::event::event;
use sdk::time::{duration_nanos, go_duration_string};
use sdk::{Context, Result, SdkError};
use x_ibc::errors::ibc as ibc_errors;
use x_ibc::{client, connection};
use x_transfer::relay::acc_address;

use crate::SHARED_MODULE_RULES;

/// CometBFT v0.38's `MaxBlockSizeBytes`.
const MAX_BLOCK_SIZE: i64 = 100 * 1024 * 1024;
const PUB_KEY_TYPES: [&str; 3] = ["ed25519", "secp256k1", "ml_dsa_65"];
const MAX_ALLOWED_CLIENTS: usize = 200;
const MAX_ALLOWED_MESSAGES: usize = 500;

/// What Go panics with for a number that is not in a message.
pub(crate) fn nil_pointer() -> SdkError {
    go_panic("runtime error: invalid memory address or nil pointer dereference")
}

/// The check of cosmos-sdk's modules.
pub(crate) fn check_authority(authority: &str) -> Result<()> {
    let governance = x_staking::msgs::gov_authority()?;
    if authority == governance {
        return Ok(());
    }
    Err(x_staking::errors::gov_invalid_signer().wrap(format!(
        "invalid authority; expected {governance}, got {authority}"
    )))
}

/// The check of ibc-go's modules.
pub(crate) fn check_signer(signer: &str) -> Result<()> {
    let governance = x_staking::msgs::gov_authority()?;
    if signer == governance {
        return Ok(());
    }
    let log = format!("expected {governance}, got {signer}");
    Err(ibc_errors::unauthorized(log))
}

/// The part of `ValidateBasic` that ibc-go's messages have in common.
pub(crate) fn validate_signer(signer: &str) -> Result<()> {
    acc_address(signer).map(|_| ()).map_err(|e| {
        ibc_errors::invalid_address(format!("string could not be parsed as address: {}", e.log))
    })
}

pub(crate) fn auth(ctx: &mut Context<'_>, msg: &Auth) -> Result<AuthResponse> {
    let governance = x_staking::msgs::gov_authority()?;
    if msg.authority != governance {
        return Err(internal(format!(
            "expected gov account as only signer for proposal message; invalid authority; \
             expected {governance}, got {}",
            msg.authority
        )));
    }
    let params = msg.params.unwrap_or_default();
    for (value, name) in [
        (params.tx_sig_limit, "tx signature limit"),
        (
            params.sig_verify_cost_ed25519,
            "ED25519 signature verification cost",
        ),
        (
            params.sig_verify_cost_secp256k1,
            "SECK256k1 signature verification cost",
        ),
        (params.max_memo_characters, "max memo characters"),
        (params.tx_size_cost_per_byte, "tx size cost per byte"),
    ] {
        if value == 0 {
            return Err(internal(format!("invalid {name}: 0")));
        }
    }
    x_auth::set_params(ctx, &params)?;
    Ok(AuthResponse {})
}

/// Unlike the shared crate's, this one lets governance change the maximum gas
/// of a block, as upstream cosmos-sdk does, and has CometBFT's limits.
pub(crate) fn consensus(ctx: &mut Context<'_>, msg: &Consensus) -> Result<ConsensusResponse> {
    check_authority(&msg.authority)?;
    let (Some(block), Some(evidence), Some(validator)) = (msg.block, msg.evidence, &msg.validator)
    else {
        return Err(internal("all parameters must be present"));
    };
    let requested = ConsensusParams {
        block: Some(BlockParams {
            max_bytes: block.max_bytes,
            max_gas: block.max_gas,
        }),
        evidence: Some(EvidenceParams {
            max_age_num_blocks: evidence.max_age_num_blocks,
            max_age_duration: Some(evidence.max_age_duration.unwrap_or_default()),
            max_bytes: evidence.max_bytes,
        }),
        validator: Some(ValidatorParams {
            pub_key_types: validator.pub_key_types.clone(),
        }),
        // Always the default, also when another one is stored.
        version: Some(VersionParams::default()),
        abci: msg.abci.map(|abci| AbciParams {
            vote_extensions_enable_height: abci.vote_extensions_enable_height,
        }),
    };
    let current = x_consensus::get_params(ctx)?.ok_or_else(|| {
        internal("collections: not found: key 'no_key' of type tendermint.types.ConsensusParams")
    })?;
    let next = ConsensusParams {
        abci: Some(requested.abci.or(current.abci).unwrap_or_default()),
        ..requested.clone()
    };
    validate_consensus(&next)?;
    let new_height = requested
        .abci
        .map(|abci| abci.vote_extensions_enable_height);
    x_consensus::validate_update(&current, new_height, ctx.height())?;
    x_consensus::set_params(ctx, &next)?;

    let parameters = x_ante::gogotext::compact_text(
        "/tendermint.types.ConsensusParams",
        &requested.encode_to_vec(),
        SHARED_MODULE_RULES,
    )
    .ok_or_else(|| sdk::error::sdk::logic("consensus params without a text form"))?;
    ctx.events.emit(event(
        "update_consensus_params",
        [
            ("authority", msg.authority.clone()),
            ("parameters", parameters),
        ],
    ));
    Ok(ConsensusResponse {})
}

/// CometBFT's `ConsensusParams.ValidateBasic`.
fn validate_consensus(params: &ConsensusParams) -> Result<()> {
    let block = params.block.unwrap_or_default();
    let evidence = params.evidence.unwrap_or_default();
    let max_bytes = block.max_bytes;
    if max_bytes == 0 {
        return Err(internal("block.MaxBytes cannot be 0"));
    }
    if max_bytes < -1 {
        return Err(internal(format!(
            "block.MaxBytes must be -1 or greater than 0. Got {max_bytes}"
        )));
    }
    if max_bytes > MAX_BLOCK_SIZE {
        return Err(internal(format!(
            "block.MaxBytes is too big. {max_bytes} > {MAX_BLOCK_SIZE}"
        )));
    }
    if block.max_gas < -1 {
        return Err(internal(format!(
            "block.MaxGas must be greater or equal to -1. Got {}",
            block.max_gas
        )));
    }
    if evidence.max_age_num_blocks <= 0 {
        return Err(internal(format!(
            "evidence.MaxAgeNumBlocks must be greater than 0. Got {}",
            evidence.max_age_num_blocks
        )));
    }
    let max_age = evidence.max_age_duration.as_ref().map_or(0, duration_nanos);
    if max_age <= 0 {
        return Err(internal(format!(
            "evidence.MaxAgeDuration must be grater than 0 if provided, Got {}",
            go_duration_string(max_age)
        )));
    }
    let limit = if max_bytes == -1 {
        MAX_BLOCK_SIZE
    } else {
        max_bytes
    };
    if evidence.max_bytes > limit {
        return Err(internal(format!(
            "evidence.MaxBytesEvidence is greater than upper bound, {} > {max_bytes}",
            evidence.max_bytes
        )));
    }
    if evidence.max_bytes < 0 {
        return Err(internal(format!(
            "evidence.MaxBytes must be non negative. Got: {}",
            evidence.max_bytes
        )));
    }
    let height = params
        .abci
        .map_or(0, |abci| abci.vote_extensions_enable_height);
    if height < 0 {
        return Err(internal(format!(
            "ABCI.VoteExtensionsEnableHeight cannot be negative. Got: {height}"
        )));
    }
    let types = params
        .validator
        .as_ref()
        .map_or(&[][..], |validator| &validator.pub_key_types);
    if types.is_empty() {
        return Err(internal(
            "len(Validator.PubKeyTypes) must be greater than 0",
        ));
    }
    for (index, name) in types.iter().enumerate() {
        if !PUB_KEY_TYPES.contains(&name.as_str()) {
            return Err(internal(format!(
                "params.Validator.PubKeyTypes[{index}], {name}, is an unknown pubkey type"
            )));
        }
    }
    Ok(())
}

pub(crate) fn validate_clients(msg: &Clients) -> Result<()> {
    validate_signer(&msg.signer)?;
    let params = msg.params.clone().unwrap_or_default();
    if params.allowed_clients.len() > MAX_ALLOWED_CLIENTS {
        return Err(internal(format!(
            "allowed clients length must not exceed {MAX_ALLOWED_CLIENTS} items"
        )));
    }
    client::validate_params(&params)
}

pub(crate) fn clients(ctx: &mut Context<'_>, msg: &Clients) -> Result<ClientsResponse> {
    check_signer(&msg.signer)?;
    client::set_params(ctx, &msg.params.clone().unwrap_or_default())?;
    Ok(ClientsResponse {})
}

pub(crate) fn connections(ctx: &mut Context<'_>, msg: &Connections) -> Result<ConnectionsResponse> {
    check_signer(&msg.signer)?;
    connection::set_params(ctx, &msg.params.unwrap_or_default())?;
    Ok(ConnectionsResponse {})
}

/// Unlike the others, this does not need to be an address.
pub(crate) fn validate_transfer(msg: &Transfer) -> Result<()> {
    if gostr::is_blank(&msg.signer) {
        return Err(ibc_errors::invalid_address("missing sender address"));
    }
    Ok(())
}

pub(crate) fn transfer(ctx: &mut Context<'_>, msg: &Transfer) -> Result<TransferResponse> {
    check_signer(&msg.signer)?;
    x_transfer::set_params(ctx, &msg.params.unwrap_or_default())?;
    Ok(TransferResponse {})
}

pub(crate) fn validate_host(msg: &Host) -> Result<()> {
    validate_signer(&msg.signer)?;
    let params = msg.params.clone().unwrap_or_default();
    let allowed = &params.allow_messages;
    if allowed.len() > MAX_ALLOWED_MESSAGES {
        return Err(internal(format!(
            "allow list length must not exceed {MAX_ALLOWED_MESSAGES} items"
        )));
    }
    if allowed.len() > 1 && allowed.iter().any(|name| name == "*") {
        return Err(internal(
            "allow list must have only one element because the allow all host messages wildcard \
             (*) is present",
        ));
    }
    x_icahost::validate_params(&params)
}

pub(crate) fn host(ctx: &mut Context<'_>, msg: &Host) -> Result<HostResponse> {
    check_signer(&msg.signer)?;
    x_icahost::set_params(ctx, &msg.params.clone().unwrap_or_default())?;
    Ok(HostResponse {})
}

#[cfg(test)]
mod tests;
