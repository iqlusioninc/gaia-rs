//! Accounts of modules.

/// `maccPerms` and `BlockedModuleAccountAddrs`.
pub(crate) const MODULE_ACCOUNTS: x_auth::ModuleAccounts = x_auth::ModuleAccounts {
    permissions: &[
        (x_auth::FEE_COLLECTOR, &[]),
        ("distribution", &[]),
        ("interchainaccounts", &[]),
        ("mint", &[x_auth::MINTER]),
        ("bonded_tokens_pool", &[x_auth::BURNER, x_auth::STAKING]),
        ("not_bonded_tokens_pool", &[x_auth::BURNER, x_auth::STAKING]),
        ("gov", &[x_auth::BURNER]),
        ("transfer", &[x_auth::MINTER, x_auth::BURNER]),
        ("wasm", &[x_auth::BURNER]),
        ("feemarket", &[]),
        ("feemarket-fee-collector", &[]),
        ("tokenfactory", &[x_auth::MINTER, x_auth::BURNER]),
    ],
    receivers: &["gov"],
    also_blocked: &["consumer_rewards_pool"],
};

#[cfg(test)]
mod tests {
    #[test]
    fn does_what_go_does_with_accounts_of_modules() {
        let fixtures = include_str!("../testdata/accounts.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }
}
