#![forbid(unsafe_code)]

//! Black-box M1 checks. The caller supplies fresh protocol implementations.

pub mod activity;
#[path = "../../manual_claims.rs"]
mod claims;
pub mod context;
pub mod environment;
pub mod event;
pub mod object;
pub mod smp;

use iface_object::ObjectId;

fn id(kind: &str, n: u128) -> ObjectId {
    ObjectId {
        kind: kind.into(),
        random: n,
    }
}
