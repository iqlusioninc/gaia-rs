//! What a scheduled upgrade does to the blocks before it.

use sdk::{Context, Result};

use crate::unsupported;

/// The upgrade that Gaia v29.2 has a handler for (`app/upgrades`).
const HANDLED: &str = "v29.1.0";

/// x/upgrade's pre-blocker and x/ibc's begin blocker.
///
/// # Errors
///
/// Fails at the upgrade's height, where Gaia v29 stops as well: the next
/// version executes that block.
pub(crate) fn begin_block(ctx: &mut Context<'_>) -> Result<()> {
    let Some(plan) = x_upgrade::get_upgrade_plan(ctx)? else {
        return Ok(());
    };
    if plan.height <= ctx.height() {
        let (name, height) = (plan.name, plan.height);
        return Err(unsupported(&format!("upgrade {name} at height {height}")));
    }
    if plan.name == HANDLED {
        return Err(unsupported("an upgrade to this version"));
    }
    let client = x_upgrade::upgraded_client_key(plan.height);
    if ctx.get(x_upgrade::STORE_KEY, &client)?.is_some() {
        return Err(unsupported("an upgrade of this chain's IBC clients"));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use celestia_proto::Any;
    use celestia_proto::cosmos::upgrade::v1beta1::{MsgCancelUpgrade, MsgSoftwareUpgrade, Plan};
    use sdk::router::MsgRouter as _;
    use sdk::store::{Kind, MultiStore};
    use sdk::{ExecMode, Header};

    use super::*;
    use crate::router::Router;
    use crate::wasm::Contracts;

    const GOVERNANCE: &str = "cosmos10d07y265gmmuvt4z0w9aw880jnsr700j6zn9kn";

    fn schedule(name: &str, height: i64) -> Any {
        Any::pack(&MsgSoftwareUpgrade {
            authority: GOVERNANCE.into(),
            plan: Some(Plan {
                name: name.into(),
                height,
                ..Plan::default()
            }),
        })
    }

    /// Runs `test` at height 5, without an upgrade.
    fn run(test: impl FnOnce(&mut Context<'_>, &Router<'_>)) {
        crate::configure_shared_crates().unwrap();
        crate::UNSUPPORTED.take();
        let mut stores = MultiStore::new();
        stores.mount(x_upgrade::STORE_KEY, Kind::Iavl).unwrap();
        let header = Header {
            height: 5,
            ..Header::default()
        };
        let ctx = &mut Context::new(&mut stores, header, ExecMode::Finalize);
        let contracts = Contracts::new(std::path::PathBuf::new());
        test(ctx, &Router::new(&contracts, None, 0));
        crate::UNSUPPORTED.take();
    }

    #[test]
    fn blocks_continue_until_the_upgrade() {
        run(|ctx, router| {
            begin_block(ctx).unwrap();
            router.handle(ctx, &schedule("v30.0.0", 7)).unwrap();
            // With Go's zero time, which is never left out.
            let stored = ctx.get(x_upgrade::STORE_KEY, &[0]).unwrap().unwrap();
            let expected =
                b"\x0a\x07v30.0.0\x12\x0b\x08\x80\x92\xb8\xc3\x98\xfe\xff\xff\xff\x01\x18\x07";
            assert_eq!(stored, expected);

            ctx.header.height = 6;
            begin_block(ctx).unwrap();
            ctx.header.height = 7;
            assert!(begin_block(ctx).is_err());
        });
    }

    #[test]
    fn upgrades_are_replaced_and_cancelled() {
        run(|ctx, router| {
            router.handle(ctx, &schedule("v30.0.0", 6)).unwrap();
            router.handle(ctx, &schedule("v31.0.0", 9)).unwrap();
            ctx.header.height = 6;
            begin_block(ctx).unwrap();
            let cancel = Any::pack(&MsgCancelUpgrade {
                authority: GOVERNANCE.into(),
            });
            router.handle(ctx, &cancel).unwrap();
            ctx.header.height = 9;
            begin_block(ctx).unwrap();

            for (message, problem) in [
                (
                    schedule("v30.0.0", 8),
                    "upgrade cannot be scheduled in the past: invalid request",
                ),
                (schedule("", 9), "name cannot be empty: invalid request"),
                (
                    schedule("v30.0.0", 0),
                    "height must be greater than 0: invalid request",
                ),
            ] {
                assert_eq!(router.handle(ctx, &message).unwrap_err().log, problem);
            }
        });
    }

    #[test]
    fn stops_before_what_is_not_implemented() {
        run(|ctx, router| {
            router.handle(ctx, &schedule(HANDLED, 7)).unwrap();
            assert!(begin_block(ctx).is_err());
            router.handle(ctx, &schedule("v30.0.0", 7)).unwrap();
            begin_block(ctx).unwrap();
            let client = x_upgrade::upgraded_client_key(7);
            ctx.set(x_upgrade::STORE_KEY, client, vec![1]).unwrap();
            assert!(begin_block(ctx).is_err());
        });
    }
}
