//! The errors of `x/liquid`.

use sdk::SdkError;

macro_rules! errors {
    ($($name:ident = $code:literal $text:literal,)*) => {
        $(pub(super) fn $name() -> SdkError {
            SdkError::new(super::STORE, $code, $text)
        })*
    };
}

errors! {
    no_validator = 3 "validator does not exist",
    insufficient_shares = 22 "insufficient delegation shares",
    not_enough_balance = 101 "not enough balance",
    no_record = 102 "tokenize share record not exists",
    record_exists = 103 "tokenize share record already exists",
    not_owner = 104 "not tokenize share record owner",
    vesting = 105 "trying to exceed vested free delegation for vesting account",
    only_bond_denom = 106 "only bond denom is allowed for tokenize",
    global_cap = 111 "delegation or tokenization exceeds the global cap",
    validator_cap = 112 "delegation or tokenization exceeds the validator cap",
    disabled = 113 "tokenize shares currently disabled for account",
    already_enabled = 115 "tokenize shares is already enabled for this account",
    already_disabled = 116 "tokenize shares is already disabled for this account",
    validator_underflow = 117 "validator liquid shares underflow",
    total_underflow = 118 "total liquid staked underflow",
    tiny_redemption = 119 "too few tokens to redeem (truncates to zero tokens)",
    redelegation_in_progress = 120
        "delegator is not allowed to tokenize shares from validator with a redelegation in progress",
}
