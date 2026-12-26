//! Compiles the protobuf definitions of the messages that Gaia has and Celestia
//! does not, or has with other fields, for `celestia_proto::extension`.

use std::error::Error;
use std::path::Path;

const FILES: [&str; 22] = [
    "cosmos/tx/v1beta1/tx.proto",
    "cosmos/vesting/v1beta1/tx.proto",
    "cosmwasm/wasm/v1/authz.proto",
    "cosmwasm/wasm/v1/ibc.proto",
    "cosmwasm/wasm/v1/proposal_legacy.proto",
    "cosmwasm/wasm/v1/query.proto",
    "cosmwasm/wasm/v1/tx.proto",
    "feemarket/feemarket/v1/tx.proto",
    "gaia/liquid/v1beta1/query.proto",
    "gaia/liquid/v1beta1/tx.proto",
    "gaia/metaprotocols/extensions.proto",
    "ibc/applications/transfer/v1/tx.proto",
    "ibc/core/channel/v1/tx.proto",
    "ibc/core/channel/v2/tx.proto",
    "ibc/core/client/v1/tx.proto",
    "ibc/core/client/v10/query.proto",
    "ibc/core/client/v2/tx.proto",
    "ibc/core/commitment/v2/commitment.proto",
    "interchain_security/ccv/provider/v1/removed.proto",
    "osmosis/tokenfactory/v1beta1/tx.proto",
    "ratelimit/v1/tx.proto",
    "tendermint/crypto/keys.proto",
];

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=proto");
    let mut compiler = protox::Compiler::new(["proto"])?;
    compiler.include_imports(true).open_files(FILES)?;
    let out = std::env::var("OUT_DIR")?;
    // This way, unlike with `file_descriptor_set`, options are kept.
    let descriptors = compiler.encode_file_descriptor_set();
    std::fs::write(Path::new(&out).join("messages.bin"), descriptors)?;
    Ok(())
}
