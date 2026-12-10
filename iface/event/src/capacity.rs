//! Wait relationships consulted only when a publishing activity runs out of wake credit.
use alloc::collections::BTreeMap;
use iface_object::ObjectId;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WaitTarget {
    /// The caller can be registering its publication before parking its carrier.
    Runnable,
    Activity(ObjectId),
    Reply {
        request: ObjectId,
        target: Option<ObjectId>,
    },
    External,
}

pub trait WaitTargets: Send + Sync {
    fn busy_root(&self, recipient: &ObjectId) -> Option<ObjectId>;
    fn waiting_on(&self, activity: &ObjectId) -> WaitTarget;
}

#[derive(Clone, Default, Debug, Eq, PartialEq)]
pub struct CycleCounts {
    pub admitted_publications: u64,
    pub max_excess: BTreeMap<ObjectId, usize>,
    /// Number of checks that visited this many activities.
    pub check_steps: BTreeMap<usize, u64>,
}
