//! Accounts of modules.

use cosmos_sdk_types::address::ModuleAccounts;

/// `maccPerms` and `BlockedModuleAccountAddrs`.
pub(crate) const MODULE_ACCOUNTS: ModuleAccounts = ModuleAccounts {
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

    // The Gaia keeper can start with the v0.46 number in a historical
    // state. Collections takes over on the first allocation.
    #[test]
    fn historical_account_number_and_index_follow_the_gaia_keeper() -> sdk::Result<()> {
        use cosmos_sdk_store::auth;
        use sdk::store::{Kind, MultiStore};
        use sdk::{Context, ExecMode, Header};
        use x_auth::STORE_KEY;

        crate::configure_shared_crates()?;
        sdk::version::set_app_version(crate::SHARED_MODULE_RULES);
        let mut stores = MultiStore::new();
        stores.mount(STORE_KEY, Kind::Iavl)?;
        let mut ctx = Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        assert_eq!(ctx.sdk_version(), crate::SDK_VERSION);
        ctx.set(STORE_KEY, b"globalAccountNumber".to_vec(), vec![8, 37])?;
        let addr = [5; 20];
        let first = x_auth::new_account_with_address(&mut ctx, &addr)?;
        assert_eq!(first.account_number(), 37);
        assert!(first.address_str().starts_with("cosmos1"));
        x_auth::set_account(&mut ctx, &first)?;
        assert_eq!(
            ctx.get(STORE_KEY, &auth::number_key(37))?,
            Some(addr.to_vec())
        );
        let mut replacement = first.clone();
        replacement.base_mut().account_number = x_auth::next_account_number(&mut ctx)?;
        x_auth::set_account(&mut ctx, &replacement)?;
        assert_eq!(ctx.get(STORE_KEY, &auth::number_key(37))?, None);
        assert_eq!(
            ctx.get(STORE_KEY, &auth::number_key(38))?,
            Some(addr.to_vec())
        );
        x_auth::remove_account(&mut ctx, &first)?;
        assert_eq!(ctx.get(STORE_KEY, &auth::number_key(38))?, None);
        assert!(x_auth::get_account(&mut ctx, &addr)?.is_none());
        assert_eq!(
            ctx.get(STORE_KEY, b"globalAccountNumber")?,
            Some(vec![8, 37])
        );
        Ok(())
    }

    #[test]
    fn stored_account_and_key_share_the_sdk_unpacking_budget() -> sdk::Result<()> {
        use celestia_proto::Any;
        use celestia_proto::cosmos::auth::v1beta1::BaseAccount;
        use celestia_proto::cosmos::crypto::multisig::LegacyAminoPubKey;
        use sdk::store::{Kind, MultiStore};
        use sdk::{Context, ExecMode, Header};

        crate::configure_shared_crates()?;
        sdk::version::set_app_version(crate::SHARED_MODULE_RULES);
        let mut stores = MultiStore::new();
        stores.mount(x_auth::STORE_KEY, Kind::Iavl)?;
        let mut ctx = Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        let key = Any {
            type_url: "/cosmos.crypto.ed25519.PubKey".into(),
            value: [&[0x0a, 0x20][..], &[7; 32]].concat(),
        };
        // cosmos-sdk v0.53.9 UnmarshalInterface spends one call for
        // the account and one for the threshold key before its members.
        for width in [98_u8, 99] {
            let addr = [width; 20];
            let address = x_auth::bech32(&addr)?;
            assert!(address.starts_with("cosmos1"));
            let account = x_auth::Account::Base(BaseAccount {
                address,
                pub_key: Some(Any::pack(&LegacyAminoPubKey {
                    threshold: 1,
                    public_keys: vec![key.clone(); usize::from(width)],
                })),
                account_number: u64::from(width),
                sequence: 0,
            });
            x_auth::set_account(&mut ctx, &account)?;
            let read = x_auth::get_account(&mut ctx, &addr);
            if width == 98 {
                assert!(read?.is_some());
            } else {
                assert!(read.is_err_and(
                    |error| error.is_panic() && error.log.ends_with("call limit exceeded")
                ));
                assert!(x_auth::set_account(&mut ctx, &account).is_err_and(|err| err.is_panic()));
                assert!(
                    x_auth::remove_account(&mut ctx, &account).is_err_and(|err| err.is_panic())
                );
                assert!(x_auth::all_accounts(&mut ctx).is_err_and(|err| err.is_panic()));
            }
        }
        Ok(())
    }
}
