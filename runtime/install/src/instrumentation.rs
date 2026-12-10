//! Optional observation bindings for a composed runtime image.
use agent_assembly::Registry;
use alloc::sync::Arc;
use iface_block::BlockDevice;
use iface_object::RegionPageAllocator;
use iface_platform::Locked;

/// Runs after the platform is available and before runtime services acquire
/// their storage and observer bindings.
pub struct Configure(pub fn(&mut Registry));
pub struct ObservedDevice(pub Arc<dyn BlockDevice>);
pub struct ObservedPages(pub Arc<dyn RegionPageAllocator>);
#[derive(Clone)]
pub struct EventLockObserver(pub Arc<dyn Fn() + Send + Sync>);

pub(super) struct ObservedLock<L> {
    inner: L,
    observer: Option<EventLockObserver>,
}
impl<L> ObservedLock<L> {
    pub(super) fn new(inner: L, observer: Option<EventLockObserver>) -> Self {
        Self { inner, observer }
    }
}
impl<T, L: Locked<T>> Locked<T> for ObservedLock<L> {
    #[track_caller]
    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        self.inner.with(|value| {
            if let Some(observer) = &self.observer {
                (observer.0)();
            }
            f(value)
        })
    }

    #[track_caller]
    fn try_with<R>(&self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        self.inner.try_with(|value| {
            if let Some(observer) = &self.observer {
                (observer.0)();
            }
            f(value)
        })
    }
}
