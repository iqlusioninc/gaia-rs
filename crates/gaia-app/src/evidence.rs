//! `x/evidence`'s begin blocker: what becomes of validators that signed two
//! blocks of the same height, or attacked light clients.

pub(crate) mod queries;

use sdk::{Context, Result};

pub(crate) fn begin_block(ctx: &mut Context<'_>) -> Result<()> {
    for misbehavior in ctx.misbehavior.clone() {
        let (evidence, address) = x_evidence::from_abci(&misbehavior);
        // Unlike in Celestia's version, the validator has to exist.
        x_staking::store::get_validator_by_cons_addr(ctx, &address)?
            .ok_or_else(x_staking::errors::no_validator_found)?;
        x_evidence::handle_equivocation(ctx, &evidence, &address)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn punishes_validators_as_gaia_does() {
        let fixtures = include_str!("../testdata/evidence.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }
}
