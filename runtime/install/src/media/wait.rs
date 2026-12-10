use agent_base::sync::ThreadLock;
use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering, fence};
use iface_platform::Locked;

#[derive(PartialEq, Eq)]
enum Condition {
    Changed(u64),
    Turn(u64),
}
impl Condition {
    fn ready(&self, current: u64) -> bool {
        match self {
            Self::Changed(observed) => current != *observed,
            Self::Turn(ticket) => current == *ticket,
        }
    }
}

struct Request {
    condition: Condition,
    #[cfg(target_os = "none")]
    event: agent_base::carriers::Event,
    #[cfg(not(target_os = "none"))]
    event: core::sync::atomic::AtomicBool,
}

impl Request {
    fn new(condition: Condition) -> Self {
        Self {
            condition,
            #[cfg(target_os = "none")]
            event: agent_base::carriers::Event::new(),
            #[cfg(not(target_os = "none"))]
            event: false.into(),
        }
    }

    fn park(&self) -> bool {
        #[cfg(target_os = "none")]
        {
            self.event.wait(0);
            self.event.generation() != 0
        }
        #[cfg(not(target_os = "none"))]
        {
            while !self.event.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
            true
        }
    }

    fn signal(&self) {
        #[cfg(target_os = "none")]
        self.event.signal();
        #[cfg(not(target_os = "none"))]
        self.event.store(true, Ordering::Release);
    }
}

struct Group {
    request: Arc<Request>,
    members: usize,
}

pub(crate) struct StorageWait {
    count: AtomicUsize,
    pending: ThreadLock<BTreeMap<usize, Vec<Group>>>,
}

impl Default for StorageWait {
    fn default() -> Self {
        Self {
            count: 0.into(),
            pending: ThreadLock::new(BTreeMap::new()),
        }
    }
}
impl StorageWait {
    fn register(&self, generation: &AtomicU64, condition: Condition) {
        if condition.ready(generation.load(Ordering::Acquire)) {
            return;
        }
        let key = core::ptr::from_ref(generation).addr();
        let registered = self.pending.with(|pending| {
            self.count.fetch_add(1, Ordering::SeqCst);
            // Pair with the notifier's fence. Either it observes this waiter or
            // this check sees the increment that made the request ready.
            fence(Ordering::SeqCst);
            if condition.ready(generation.load(Ordering::Acquire)) {
                self.count.fetch_sub(1, Ordering::Release);
                return None;
            }
            // All followers of one physical submission wait for the same edge.
            // Separate FIFO tickets and unrelated counters keep their own events.
            let groups = pending.entry(key).or_default();
            if let Some(group) = groups.iter_mut().find(|g| g.request.condition == condition) {
                group.members += 1;
                return Some(group.request.clone());
            }
            let request = Arc::new(Request::new(condition));
            groups.push(Group {
                request: request.clone(),
                members: 1,
            });
            Some(request)
        });
        if let Some(request) = registered {
            if !request.park() {
                // A caller unable to park, or an interrupted boot thread, can
                // return before the notifier detaches the group.
                self.pending.with(|pending| {
                    if let Some(groups) = pending.get_mut(&key)
                        && let Some(i) = groups
                            .iter()
                            .position(|g| Arc::ptr_eq(&g.request, &request))
                    {
                        groups[i].members -= 1;
                        if groups[i].members == 0 {
                            groups.swap_remove(i);
                        }
                        if groups.is_empty() {
                            pending.remove(&key);
                        }
                    }
                });
            }
            self.count.fetch_sub(1, Ordering::Release);
        }
    }

    fn wake(&self, generation: Option<&AtomicU64>) {
        fence(Ordering::SeqCst);
        if self.count.load(Ordering::Acquire) == 0 {
            return;
        }
        let ready: Vec<_> = self.pending.with(|pending| {
            let Some(counter) = generation else {
                return core::mem::take(pending).into_values().flatten().collect();
            };
            let key = core::ptr::from_ref(counter).addr();
            let Some(groups) = pending.get_mut(&key) else {
                return Vec::new();
            };
            let current = counter.load(Ordering::Acquire);
            let ready = groups
                .extract_if(.., |g| g.request.condition.ready(current))
                .collect();
            if groups.is_empty() {
                pending.remove(&key);
            }
            ready
        });
        for group in ready {
            group.request.signal();
        }
    }
}

impl iface_object::CompletionWait for StorageWait {
    #[cfg(all(debug_assertions, target_os = "none"))]
    #[track_caller]
    fn assert_can_wait(&self) {
        assert!(
            agent_base::carriers::Event::new().wait(u64::MAX),
            "storage submission requires interrupts enabled and spinlocks released"
        );
    }

    fn wait(&self, generation: &AtomicU64, observed: u64) {
        self.register(generation, Condition::Changed(observed));
    }

    fn wait_turn(&self, generation: &AtomicU64, _: u64, ticket: u64) {
        self.register(generation, Condition::Turn(ticket));
    }

    fn notify_generation(&self, generation: &AtomicU64) {
        self.wake(Some(generation));
    }
    fn notify(&self) {
        self.wake(None);
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use iface_object::CompletionWait;
    #[test]
    fn followers_of_one_submission_share_a_single_wakeup() {
        let waits = StorageWait::default();
        let generation = AtomicU64::new(1);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| waits.wait(&generation, 1));
            }
            while waits.count.load(Ordering::Acquire) != 4 {
                std::thread::yield_now();
            }
            waits.pending.with(|pending| {
                let groups = &pending[&core::ptr::from_ref(&generation).addr()];
                assert_eq!(groups.len(), 1);
                assert_eq!(groups[0].members, 4);
            });
            generation.store(2, Ordering::Release);
            waits.notify_generation(&generation);
        });
        assert!(waits.pending.with(|pending| pending.is_empty()));
    }

    #[test]
    fn advancing_one_fifo_wakes_only_its_serving_ticket() {
        let waits = StorageWait::default();
        let first = AtomicU64::new(0);
        let other = AtomicU64::new(0);
        std::thread::scope(|scope| {
            let a = scope.spawn(|| waits.wait_turn(&first, 0, 1));
            let b = scope.spawn(|| waits.wait_turn(&first, 0, 2));
            let c = scope.spawn(|| waits.wait(&other, 0));
            while waits
                .pending
                .with(|p| p.values().map(Vec::len).sum::<usize>())
                != 3
            {
                std::thread::yield_now();
            }
            first.store(1, Ordering::Release);
            waits.notify_generation(&first);
            a.join().unwrap();
            assert!(!b.is_finished() && !c.is_finished());
            first.store(2, Ordering::Release);
            waits.notify_generation(&first);
            other.store(1, Ordering::Release);
            waits.notify_generation(&other);
            b.join().unwrap();
            c.join().unwrap();
        });
        assert_eq!(waits.count.load(Ordering::Acquire), 0);
    }
}
