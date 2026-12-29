//! Governance has sent hardly any of these messages on mainnet.

#[test]
fn does_what_go_does() {
    crate::go_cases::repeat(include_str!("../../testdata/governed.json"), 0);
}

#[test]
fn client_list_limit_follows_signer_validation_and_precedes_entries() -> sdk::Result<()> {
    use celestia_proto::ibc::core::client::v1::Params;

    crate::configure_shared_crates()?;
    let signer = x_auth::bech32(&[4; 20])?;
    let mut allowed_clients: Vec<_> = (0..200).map(|i| format!("client-{i}")).collect();
    super::validate_clients(&super::Clients {
        signer: signer.clone(),
        params: Some(Params {
            allowed_clients: allowed_clients.clone(),
        }),
    })?;
    allowed_clients.push("*".into());
    let mut message = super::Clients {
        signer,
        params: Some(Params { allowed_clients }),
    };
    assert!(
        super::validate_clients(&message)
            .is_err_and(|e| e.log == "allowed clients length must not exceed 200 items")
    );
    message.signer.clear();
    assert!(super::validate_clients(&message).is_err_and(|e| e.log.contains("address")));
    Ok(())
}
