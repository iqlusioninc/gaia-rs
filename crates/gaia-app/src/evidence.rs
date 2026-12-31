//! `x/evidence`'s begin blocker: what becomes of validators that signed two
//! blocks of the same height, or attacked light clients.

pub(crate) mod queries;

use sdk::{Context, Result};

pub(crate) fn begin_block(ctx: &mut Context<'_>) -> Result<()> {
    x_evidence::begin_block_with_version(ctx, crate::MODULES.evidence)
}

#[cfg(test)]
mod tests {
    // Gaia v29 dispatches only duplicate votes and light client attacks.
    // Both recognized kinds report a missing validator to the application.
    #[test]
    fn evidence_dispatch_uses_the_gaia_keeper() -> sdk::Result<()> {
        use celestia_core_proto::abci::{Misbehavior, Validator};
        use sdk::{Context, ExecMode, Header, Kind, MultiStore};

        crate::configure_shared_crates()?;
        let mut stores = MultiStore::new();
        stores.mount(x_staking::STORE_KEY, Kind::Iavl)?;
        let mut ctx = Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        ctx.misbehavior.push(Misbehavior {
            validator: Some(Validator {
                address: vec![7; 20],
                power: 4,
            }),
            ..Default::default()
        });
        super::begin_block(&mut ctx)?;
        for kind in [1, 2] {
            ctx.misbehavior[0].r#type = kind;
            let result = super::begin_block(&mut ctx);
            assert_eq!(
                result.err().map(|e| (e.codespace, e.code)),
                Some(("staking", 3))
            );
        }
        Ok(())
    }

    #[test]
    fn punishes_validators_as_gaia_does() {
        let fixtures = include_str!("../testdata/evidence.json");
        crate::go_cases::repeat(fixtures, 1_700_000_000);
    }
}
