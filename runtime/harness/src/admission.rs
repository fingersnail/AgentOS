//! Writer claims and recovery of abandoned model calls are ordered per context.
//! The registry lock only protects queue membership.
use agent_base::sync::ThreadLock;
use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
};
#[cfg(target_os = "none")]
use iface_object::CompletionWait;
use iface_object::ObjectId;
use iface_platform::Locked;
use operation_order::OperationQueue;

static QUEUES: ThreadLock<BTreeMap<ObjectId, Weak<OperationQueue>>> =
    ThreadLock::new(BTreeMap::new());

pub(super) fn with<T>(context: &ObjectId, operation: impl FnOnce() -> T) -> T {
    let queue = QUEUES.with(|queues| {
        let slot = queues.entry(context.clone()).or_default();
        slot.upgrade().unwrap_or_else(|| {
            let queue = Arc::new(OperationQueue::default());
            *slot = Arc::downgrade(&queue);
            queue
        })
    });
    #[cfg(target_os = "none")]
    let wake = waiter(context);
    #[cfg(target_os = "none")]
    let turn = queue.enter(Some(&wake));
    #[cfg(not(target_os = "none"))]
    let turn = queue.enter(None);
    let result = operation();
    drop(turn);
    QUEUES.with(|queues| {
        if Arc::into_inner(queue).is_some() {
            queues.remove(context);
        }
    });
    result
}

#[cfg(target_os = "none")]
struct Wake(&'static agent_base::carriers::Event);

#[cfg(target_os = "none")]
impl CompletionWait for Wake {
    fn wait(&self, generation: &core::sync::atomic::AtomicU64, observed: u64) {
        let ticket = self.0.generation();
        if generation.load(core::sync::atomic::Ordering::Acquire) == observed
            && !self.0.wait(ticket)
        {
            core::hint::spin_loop();
        }
    }
    fn notify(&self) {
        self.0.signal();
    }
}

#[cfg(target_os = "none")]
fn waiter(context: &ObjectId) -> Wake {
    use agent_base::carriers::Event;
    static EVENTS: [Event; 64] = [const { Event::new() }; 64];
    // Colliding contexts share a notification, never a ticket or an I/O lock.
    Wake(&EVENTS[context.random as usize % EVENTS.len()])
}
