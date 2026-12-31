//! Run the shared bank vesting handlers against the Gaia v29 message fixtures.

mod tests {
    #[test]
    fn does_what_go_does_with_vesting_accounts() {
        let fixtures = include_str!("../testdata/vesting.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }
}
