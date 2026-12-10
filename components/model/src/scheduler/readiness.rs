//! Device callbacks never take the model queue lock. A registration can fire
//! synchronously, so publish its parked job before making the wake visible.
use agent_base::sync::ThreadLock;
use alloc::{collections::VecDeque, sync::Arc};
use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use iface_object::ObjectId;
use iface_platform::Locked;

pub(super) struct Ready {
    ids: ThreadLock<VecDeque<ObjectId>>,
    count: AtomicUsize,
}
impl Ready {
    pub fn new() -> Self {
        Self {
            ids: ThreadLock::new(VecDeque::new()),
            count: 0.into(),
        }
    }
    pub fn len(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }
    pub fn push(&self, id: ObjectId) {
        self.ids.with(|ids| {
            ids.push_back(id);
            self.count.store(ids.len(), Ordering::Release);
        });
    }
    pub fn pop(&self) -> Option<ObjectId> {
        if self.len() == 0 {
            return None;
        }
        self.ids.with(|ids| {
            let id = ids.pop_front();
            self.count.store(ids.len(), Ordering::Release);
            id
        })
    }
}

pub(super) struct Ticket {
    id: ObjectId,
    queue: Arc<Ready>,
    notify: Option<fn()>,
    flags: AtomicU8,
}
impl Ticket {
    pub fn new(id: ObjectId, queue: Arc<Ready>, notify: Option<fn()>) -> Self {
        Self {
            id,
            queue,
            notify,
            flags: 0.into(),
        }
    }
    fn set(&self, bit: u8) {
        let other = 3 ^ bit;
        if self.flags.fetch_or(bit, Ordering::AcqRel) == other {
            self.queue.push(self.id.clone());
            if let Some(notify) = self.notify {
                notify();
            }
        }
    }
    pub fn fired(&self) {
        self.set(1);
    }
    pub fn published(&self) {
        self.set(2);
    }
}
