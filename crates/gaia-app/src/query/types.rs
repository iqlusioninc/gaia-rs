//! What the modules' queries have in common.

use grpc_query::{QResult, decode_request};
use prost::{Message, Name};
use sdk::Context;

/// The messages of a module's queries, in a protobuf package.
macro_rules! types {
    ($package:literal $($name:ident { $($field:ident: $type:ty = ($($kind:tt)+),)* })*) => {
        $(
            #[derive(Clone, PartialEq, prost::Message)]
            pub(crate) struct $name {
                $(#[prost($($kind)+)] $field: $type,)*
            }

            impl prost::Name for $name {
                const PACKAGE: &'static str = $package;
                const NAME: &'static str = stringify!($name);
            }
        )*
    };
}
pub(crate) use types;

pub(crate) fn run<Request: Message + Name + Default, Response: Message>(
    ctx: &mut Context<'_>,
    request: &[u8],
    query: impl FnOnce(&mut Context<'_>, Request) -> QResult<Response>,
) -> QResult<Vec<u8>> {
    let request = decode_request(request)?;
    Ok(query(ctx, request)?.encode_to_vec())
}
