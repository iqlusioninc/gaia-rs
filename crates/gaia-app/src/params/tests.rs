//! Governance has sent hardly any of these messages on mainnet.

#[test]
fn does_what_go_does() {
    crate::go_cases::repeat(include_str!("../../testdata/governed.json"), 0);
}
