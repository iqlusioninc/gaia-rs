//! cosmos-sdk v0.53.9 `x/authz`: deleting expired grants.

use sdk::{Context, Result};

/// `BeginBlocker`. Celestia's fork deletes at most 200 in a block.
pub(crate) fn begin_block(ctx: &mut Context<'_>) -> Result<()> {
    x_authz::dequeue_and_delete_expired_grants(ctx, usize::MAX)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use celestia_proto::cosmos::authz::v1beta1::GenericAuthorization;
    use protobuf_wkt::Timestamp;
    use sdk::store::{Kind, MultiStore};
    use sdk::{ExecMode, Header};
    use x_authz::{Authorization, STORE_KEY};

    use super::*;

    #[test]
    fn deletes_all_that_expired() {
        crate::configure_shared_crates().unwrap();
        sdk::version::set_app_version(12);
        let mut stores = MultiStore::new();
        stores.mount(STORE_KEY, Kind::Iavl).unwrap();
        let time = |seconds| Timestamp { seconds, nanos: 0 };
        let header = Header {
            time: time(1000),
            ..Header::default()
        };
        let ctx = &mut Context::new(&mut stores, header, ExecMode::Finalize);
        let grant = Authorization::Generic(GenericAuthorization {
            msg: "/cosmos.bank.v1beta1.MsgSend".into(),
        });
        // Each has its own entry in the queue. The last one is still valid.
        for i in 0..=250_u8 {
            let expires = time(if i == 250 { 5000 } else { 1001 + i64::from(i) });
            x_authz::save_grant(ctx, &[i; 20], &[1; 20], &grant, Some(&expires), None).unwrap();
        }
        ctx.header.time = time(2000);
        begin_block(ctx).unwrap();
        let left = ctx.iterator(STORE_KEY, None, None).unwrap().into_items();
        // The grant and its entry in the queue.
        assert_eq!(left.unwrap().len(), 2);
    }
}
