//! What a scheduled upgrade does to the blocks before it, and at its height.

use celestia_proto::cosmos::upgrade::v1beta1::Plan;
use sdk::error::sdk::not_found;
use sdk::{Context, Result};
use x_upgrade::{NodeState, STORE_KEY, UpgradeHandlers, VersionMap};

use crate::unsupported;

/// The upgrade that Gaia v29.2 has a handler for (`app/upgrades`).
const HANDLED: &str = "v29.1.0";

/// The consensus versions of Gaia v29.2's modules.
const VERSIONS: [(&str, u64); 26] = [
    ("07-tendermint", 0),
    ("08-wasm", 2),
    ("auth", 5),
    ("authz", 2),
    ("bank", 4),
    ("consensus", 1),
    ("distribution", 3),
    ("evidence", 1),
    ("feegrant", 2),
    ("feemarket", 1),
    ("genutil", 1),
    ("gov", 5),
    ("ibc", 8),
    ("interchainaccounts", 3),
    ("liquid", 1),
    ("metaprotocols", 1),
    ("mint", 2),
    ("packetfowardmiddleware", 3),
    ("ratelimit", 2),
    ("slashing", 4),
    ("staking", 5),
    ("tokenfactory", 2),
    ("transfer", 6),
    ("upgrade", 2),
    ("vesting", 1),
    ("wasm", 4),
];

/// Key of the number of upgrades so far (`ProtocolVersionByte`), which
/// Celestia does not store.
const PROTOCOL_VERSION_KEY: &[u8] = &[3];

/// Those above version 1 for which Gaia registers no migrations: its own
/// `x/bank/module.go` leaves them out, and x/mint of cosmos-sdk v0.53 has none.
const WITHOUT_MIGRATIONS: [&str; 2] = ["bank", "mint"];

struct Handlers;

impl UpgradeHandlers for Handlers {
    fn has_handler(&self, name: &str) -> bool {
        name == HANDLED
    }

    /// `RunMigrations`, where no module has anything to migrate. This was so
    /// on the Hub. Go keeps the versions of modules that are gone.
    fn apply(&self, ctx: &mut Context<'_>, _: &Plan, from: VersionMap) -> Result<VersionMap> {
        for (module, to) in VERSIONS {
            match from.get(module) {
                None => return Err(unsupported(&format!("adding module {module}"))),
                Some(&from) if from != to && WITHOUT_MIGRATIONS.contains(&module) => {
                    let what = format!("no migrations found for module {module}");
                    let error = not_found(&what).wrap("running module migrations");
                    return Err(error);
                }
                Some(&from) if from < to && to > 1 => {
                    let what = format!("migrating {module} from version {from} to {to}");
                    return Err(unsupported(&what));
                }
                Some(_) => {}
            }
        }
        // `ApplyUpgrade` does this after the handler.
        let version = ctx.get(STORE_KEY, PROTOCOL_VERSION_KEY)?;
        let version = version
            .and_then(|v| v.try_into().ok())
            .map_or(0, u64::from_be_bytes);
        let next = version.wrapping_add(1).to_be_bytes().to_vec();
        ctx.set(STORE_KEY, PROTOCOL_VERSION_KEY.to_vec(), next)?;
        Ok(VERSIONS.map(|(name, to)| (name.to_owned(), to)).into())
    }
}

/// x/upgrade's pre-blocker.
///
/// # Errors
///
/// Fails where Gaia v29.2 stops as well: at the height of an upgrade that it has
/// no handler for, before that of one that it has a handler for, and in the
/// first block of a node if the chain's last upgrade was to another version.
pub(crate) fn pre_block(ctx: &mut Context<'_>, node: &mut NodeState) -> Result<()> {
    let mut next = node.clone();
    // The parameters of consensus are those from before, as no handler
    // changes them.
    x_upgrade::pre_block(ctx, &Handlers, &mut next)?;
    // Go exits after an error, and checks again when it is started.
    *node = next;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use celestia_proto::Any;
    use celestia_proto::cosmos::upgrade::v1beta1::{MsgCancelUpgrade, MsgSoftwareUpgrade, Plan};
    use cosmwasm_std::Binary;
    use sdk::router::MsgRouter as _;
    use sdk::store::{Kind, MultiStore};
    use sdk::{ExecMode, Header};

    use super::*;
    use crate::router::Router;
    use crate::wasm::Contracts;

    const GOVERNANCE: &str = "cosmos10d07y265gmmuvt4z0w9aw880jnsr700j6zn9kn";

    /// The first block after a start.
    fn begin_block(ctx: &mut Context<'_>) -> Result<()> {
        pre_block(ctx, &mut NodeState::default())
    }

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
    fn upgrades_as_gaia_does() {
        crate::go_cases::repeat(include_str!("../testdata/upgrades.json"), 1_700_000_000);
    }

    #[derive(serde::Deserialize)]
    struct MainnetUpgrade {
        before: Vec<(Binary, Binary)>,
        after: Vec<(Binary, Binary)>,
    }

    /// What x/upgrade stored on mainnet after blocks 33935299 and 33935300.
    #[test]
    fn repeats_the_last_upgrade_of_mainnet() {
        let json = include_str!("../testdata/mainnet_upgrade.json");
        let mainnet: MainnetUpgrade = serde_json::from_str(json).unwrap();
        run(|ctx, _| {
            for (key, value) in &mainnet.before {
                ctx.set(STORE_KEY, key.to_vec(), value.to_vec()).unwrap();
            }
            ctx.header.height = 33_935_300;
            begin_block(ctx).unwrap();
            let stored = ctx.iterator(STORE_KEY, None, None).unwrap().into_items();
            let expected = mainnet.after.into_iter();
            let expected: Vec<_> = expected.map(|(k, v)| (k.to_vec(), v.to_vec())).collect();
            assert_eq!(stored.unwrap(), expected);
        });
    }

    #[test]
    fn stops_at_migrations() {
        for (version, problem) in [
            (None, "adding module staking"),
            (Some(4), "migrating staking from version 4 to 5"),
        ] {
            run(|ctx, router| {
                let others = VERSIONS.into_iter().filter(|(name, _)| *name != "staking");
                let staking = version.map(|version| ("staking", version));
                x_upgrade::set_module_version_map(ctx, others.chain(staking)).unwrap();
                router.handle(ctx, &schedule(HANDLED, 5)).unwrap();
                begin_block(ctx).unwrap_err();
                assert_eq!(crate::UNSUPPORTED.take().unwrap(), problem);
            });
        }
    }
}
