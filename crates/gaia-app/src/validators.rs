//! Messages of validators. The shared x/staking limits their commission, as
//! Celestia does; the Cosmos Hub does not.

use celestia_proto::cosmos::staking::v1beta1::{
    MsgCreateValidator, MsgCreateValidatorResponse, MsgEditValidator, MsgEditValidatorResponse,
};
use math::LegacyDec;
use sdk::{Context, Result};
use x_staking::msgs::{max_commission_rate_for, wire_dec};

use crate::unsupported;

/// Stops at a valid commission that the shared module would reject.
fn check_commission(ctx: &Context<'_>, rate: &str) -> Result<()> {
    if let Ok(rate) = wire_dec(rate)
        && rate > max_commission_rate_for(ctx.release())
        && rate <= LegacyDec::one()
    {
        return Err(unsupported("a high validator commission"));
    }
    Ok(())
}

pub(crate) fn create(
    ctx: &mut Context<'_>,
    msg: &MsgCreateValidator,
) -> Result<MsgCreateValidatorResponse> {
    if let Some(commission) = &msg.commission {
        check_commission(ctx, &commission.rate)?;
    }
    x_staking::handle_create_validator(ctx, msg)
}

pub(crate) fn edit(
    ctx: &mut Context<'_>,
    msg: &MsgEditValidator,
) -> Result<MsgEditValidatorResponse> {
    if !msg.commission_rate.is_empty() {
        check_commission(ctx, &msg.commission_rate)?;
    }
    x_staking::handle_edit_validator(ctx, msg)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use sdk::store::MultiStore;
    use sdk::{ExecMode, Header};

    use super::*;

    #[test]
    fn stops_at_a_commission_that_celestia_does_not_allow() {
        sdk::version::set_app_version(12);
        let mut stores = MultiStore::new();
        let ctx = &Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        // Rates have 18 decimals and no point.
        let rate = |percent: u64| format!("{}", percent * 10_000_000_000_000_000);
        for allowed in [0, 5, 60, 101] {
            check_commission(ctx, &rate(allowed)).unwrap();
        }
        for stops in [61, 100] {
            assert!(check_commission(ctx, &rate(stops)).is_err());
        }
        crate::UNSUPPORTED.take();
    }
}
