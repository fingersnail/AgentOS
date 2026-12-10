//! Volatile object versions and the reclaimable working-set swap device.
use agent_base::sync::ThreadLock;
use alloc::sync::Arc;
use iface_block::BlockDevice;
use iface_object::{CommitProbe, ObjectError};
use objstore::{MemoryStore, SwapArea};

#[cfg(test)]
#[path = "../test_support/ram.rs"]
mod ram;
#[cfg(test)]
pub(super) use ram::Ram;

mod wait;
pub(crate) use wait::StorageWait;

pub(super) fn open(
    swap: Option<&Arc<Area>>,
    probe: Option<Arc<dyn CommitProbe>>,
    gc_enabled: bool,
) -> Arc<MemoryStore<ThreadLock<objstore::MemoryState>>> {
    let store = MemoryStore::partitioned(ThreadLock::new);
    let store = store.with_gc_enabled(gc_enabled);
    let store = match swap {
        Some(swap) => store.with_native_swap(swap.clone()),
        None => store,
    };
    let store = match probe {
        Some(probe) => store.with_commit_probe(probe),
        None => store,
    };
    Arc::new(store)
}

pub(super) type Area = SwapArea<ThreadLock<objstore::SwapAllocator>>;

pub(super) fn swap(device: &Arc<dyn BlockDevice>) -> Result<Arc<Area>, ObjectError> {
    let area = SwapArea::new(device.clone(), ThreadLock::new)?;
    Ok(Arc::new(area))
}
