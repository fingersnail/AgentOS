//! Locks shared by runtime assembly and the native wake path.
use agent_base::sync::ThreadLock;
use iface_platform::Locked;

#[cfg(feature = "instrumentation")]
mod metrics;
#[cfg(feature = "instrumentation")]
pub use metrics::LockMetrics;
#[cfg(feature = "instrumentation")]
pub(crate) use metrics::execution;

#[cfg(not(feature = "instrumentation"))]
#[inline]
pub(crate) fn execution<T>(_cpu: u32, op: impl FnOnce() -> T) -> T {
    op()
}

#[derive(Clone, Copy)]
#[repr(usize)]
pub enum Layer {
    Events,
    Activities,
    Objects,
    Images,
    Admission,
    Frames,
    ActivityRows,
    ActivityNotices,
    Ready,
    WaitIndex,
    Inbox,
    HostState,
    Store,
}

pub struct Profiled<T> {
    lock: ThreadLock<T>,
    #[cfg(feature = "instrumentation")]
    counters: metrics::LockCounters,
}

impl<T> Profiled<T> {
    pub fn new(layer: Layer, state: T) -> Self {
        #[cfg(not(feature = "instrumentation"))]
        let _ = layer;
        Self {
            lock: ThreadLock::new(state),
            #[cfg(feature = "instrumentation")]
            counters: metrics::LockCounters::new(layer),
        }
    }
}

impl<T> Locked<T> for Profiled<T> {
    #[inline]
    #[track_caller]
    fn try_with<R>(&self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        self.lock.try_with(f)
    }

    #[inline]
    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        #[cfg(feature = "instrumentation")]
        { self.counters.with(&self.lock, f) }
        #[cfg(not(feature = "instrumentation"))]
        { self.lock.with(f) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_shot_distinguishes_lock_failure_from_a_closure_returning_none() {
        let lock = Profiled::new(Layer::Admission, 0u8);
        let result = lock.try_with(|v| {
            assert!(lock.try_with(|_| panic!("unexpected reentry")).is_none());
            *v = 7;
            None::<u8>
        });
        assert_eq!(result, Some(None));
        assert_eq!(lock.with(|v| *v), 7);
        assert_eq!(lock.try_with(|v| *v), Some(7));
    }

    #[cfg(not(feature = "instrumentation"))]
    #[test]
    fn ordinary_runtime_locks_only_store_the_thread_lock() {
        assert_eq!(size_of::<Profiled<u8>>(), size_of::<ThreadLock<u8>>());
    }
}
