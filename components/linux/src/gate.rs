#[cfg(all(feature = "observations", target_os = "none"))]
pub(super) mod counts;
use agent_base::{sync::ThreadLock, timing};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use iface_platform::Locked;

#[cfg(not(target_os = "none"))]
extern crate std;
#[cfg(not(target_os = "none"))]
use std::sync::{Condvar, Mutex};

struct Changed {
    waiting: AtomicUsize,
    #[cfg(target_os = "none")]
    event: agent_base::carriers::Event,
    #[cfg(not(target_os = "none"))]
    host: (Mutex<()>, Condvar),
}
impl Default for Changed {
    fn default() -> Self {
        Self {
            waiting: AtomicUsize::new(0),
            #[cfg(target_os = "none")]
            event: agent_base::carriers::Event::new(),
            #[cfg(not(target_os = "none"))]
            host: Default::default(),
        }
    }
}
impl Changed {
    fn until<T>(&self, label: &'static str, mut take: impl FnMut() -> Option<T>) -> T {
        if let Some(value) = take() {
            return value;
        }
        let start = timing::now();
        #[cfg(all(feature = "observations", target_os = "none"))]
        let gate_wait = counts::wait_start(label);
        self.waiting.fetch_add(1, SeqCst);
        #[cfg(target_os = "none")]
        let result = loop {
            let generation = self.event.generation();
            if let Some(value) = take() {
                break value;
            }
            self.event.wait(generation);
        };
        #[cfg(not(target_os = "none"))]
        let result = {
            let (lock, cv) = &self.host;
            let mut guard = lock.lock().unwrap();
            loop {
                if let Some(value) = take() {
                    break value;
                }
                guard = cv.wait(guard).unwrap();
            }
        };
        #[cfg(all(feature = "observations", target_os = "none"))]
        if let Some(start) = gate_wait {
            counts::wait_end(start);
        }
        self.waiting.fetch_sub(1, SeqCst);
        if start != 0 {
            let end = timing::now();
            timing::at(end, label, end.saturating_sub(start), 0);
        }
        result
    }
    fn notify(&self) {
        if self.waiting.load(SeqCst) == 0 {
            return;
        }
        #[cfg(target_os = "none")]
        self.event.signal();
        #[cfg(not(target_os = "none"))]
        {
            let _guard = self.host.0.lock().unwrap();
            self.host.1.notify_all();
        }
    }
}

/// The checkout can wait for I/O. Only access to the slot uses a short lock.
pub(super) struct ServiceState<T> {
    slot: ThreadLock<Option<T>>,
    available: Changed,
}

struct Checkout<'a, T> {
    state: &'a ServiceState<T>,
    value: Option<T>,
}
impl<T> Drop for Checkout<'_, T> {
    fn drop(&mut self) {
        self.state.slot.with(|slot| *slot = self.value.take());
        self.state.available.notify();
    }
}
impl<T> ServiceState<T> {
    pub fn new(value: T) -> Self {
        Self {
            slot: ThreadLock::new(Some(value)),
            available: Changed::default(),
        }
    }
}
impl<T> Locked<T> for ServiceState<T> {
    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        let value = self
            .available
            .until("linux.service.wait", || self.slot.with(Option::take));
        let mut owned = Checkout {
            state: self,
            value: Some(value),
        };
        f(owned.value.as_mut().unwrap())
    }
}

/// Admission for running an execution or copying through its page table.
/// Only operations that freeze live page contents close admission.
pub(super) struct Gate {
    #[cfg(all(feature = "observations", target_os = "none"))]
    edit: core::sync::atomic::AtomicU8,
    pub has_leases: core::sync::atomic::AtomicBool,
    #[cfg(not(target_os = "none"))]
    users: AtomicUsize,
    pauses: AtomicUsize,
    admission: Changed,
    drained: Changed,
    #[cfg(target_os = "none")]
    active: [LocalUsers; agent_base::smp::MAX_CPUS],
}
#[cfg(target_os = "none")]
#[repr(align(64))]
struct LocalUsers(AtomicUsize);

pub(super) struct User<'a> {
    gate: &'a Gate,
    #[cfg(target_os = "none")]
    cpu: usize,
}
pub(super) struct Pause<'a> {
    gate: &'a Gate,
    #[cfg(all(feature = "observations", target_os = "none"))]
    sample: Option<(usize, u64)>,
}

impl Gate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            has_leases: core::sync::atomic::AtomicBool::new(false),
            #[cfg(not(target_os = "none"))]
            users: AtomicUsize::new(0),
            #[cfg(all(feature = "observations", target_os = "none"))]
            edit: core::sync::atomic::AtomicU8::new(0),
            pauses: AtomicUsize::new(0),
            admission: Changed::default(),
            drained: Changed::default(),
            #[cfg(target_os = "none")]
            active: core::array::from_fn(|_| LocalUsers(AtomicUsize::new(0))),
        })
    }
    pub fn user(&self) -> User<'_> {
        loop {
            self.admission.until("linux.gate.admit", || {
                (self.pauses.load(SeqCst) == 0).then_some(())
            });
            #[cfg(target_os = "none")]
            let cpu = agent_base::smp::current() as usize;
            #[cfg(target_os = "none")]
            self.active[cpu].0.fetch_add(1, SeqCst);
            #[cfg(not(target_os = "none"))]
            self.users.fetch_add(1, SeqCst);
            let user = User {
                gate: self,
                #[cfg(target_os = "none")]
                cpu,
            };
            if self.pauses.load(SeqCst) == 0 {
                return user;
            }
        }
    }
    // All file/anonymous VMA edits are serialized by the Regions checkout.
    pub fn edit<T>(&self, _syscall: u8, run: impl FnOnce() -> T) -> T {
        #[cfg(all(feature = "observations", target_os = "none"))]
        if counts::active() {
            self.edit.store(_syscall, SeqCst);
            let result = run();
            self.edit.store(0, SeqCst);
            return result;
        }
        run()
    }

    fn drained(&self) -> bool {
        #[cfg(target_os = "none")]
        {
            self.active
                .iter()
                .take(agent_base::smp::count() as usize)
                .all(|n| n.0.load(SeqCst) == 0)
        }
        #[cfg(not(target_os = "none"))]
        {
            self.users.load(SeqCst) == 0
        }
    }

    #[cfg(test)]
    pub(super) fn waiting_for_drain(&self) -> bool {
        self.drained.waiting.load(SeqCst) != 0
    }

    pub fn pause(&self) -> Pause<'_> {
        #[cfg(all(feature = "observations", target_os = "none"))]
        let sample = counts::pause_start(self.edit.load(SeqCst));
        let first = self.pauses.fetch_add(1, SeqCst) == 0;
        if first && !self.drained() {
            #[cfg(target_os = "none")]
            {
                for (cpu, count) in self
                    .active
                    .iter()
                    .enumerate()
                    .take(agent_base::smp::count() as usize)
                {
                    if count.0.load(SeqCst) != 0 {
                        // An entry racing this pause consumes the same request before
                        // returning to user mode, even when all carrier slots are full.
                        agent_base::wake::preempt(cpu as u32);
                    }
                }
            }
        }
        self.drained
            .until("linux.gate.pause", || self.drained().then_some(()));
        Pause {
            gate: self,
            #[cfg(all(feature = "observations", target_os = "none"))]
            sample: sample.filter(|_| first),
        }
    }
}
impl Drop for User<'_> {
    fn drop(&mut self) {
        #[cfg(target_os = "none")]
        let last = self.gate.active[self.cpu].0.fetch_sub(1, SeqCst) == 1;
        #[cfg(not(target_os = "none"))]
        let last = self.gate.users.fetch_sub(1, SeqCst) == 1;
        if last && self.gate.pauses.load(SeqCst) != 0 {
            self.gate.drained.notify();
        }
    }
}
impl Drop for Pause<'_> {
    fn drop(&mut self) {
        #[cfg(all(feature = "observations", target_os = "none"))]
        if let Some((kind, start)) = self.sample {
            counts::pause_end(kind, start);
        }
        if self.gate.pauses.fetch_sub(1, SeqCst) == 1 {
            self.gate.admission.notify();
        }
    }
}
#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn both_user_executions_and_copies_can_enter() {
        let gate = Gate::new();
        let _already_running = gate.user();
        let _also_running = gate.user();
        assert_eq!(gate.users.load(SeqCst), 2);
    }

    #[test]
    fn a_mapping_change_waits_for_both_users_and_precedes_new_users() {
        let gate = Gate::new();
        let first = gate.user();
        let second = gate.user();
        let (send, recv) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _exclusive = gate.pause();
                assert_eq!(gate.users.load(SeqCst), 0);
                send.send(1).unwrap();
            });
            while gate.pauses.load(SeqCst) == 0 {
                std::thread::yield_now();
            }
            scope.spawn(|| {
                let _next = gate.user();
                send.send(2).unwrap();
            });
            drop(first);
            assert!(recv.try_recv().is_err());
            drop(second);
            assert_eq!(recv.recv().unwrap(), 1);
            assert_eq!(recv.recv().unwrap(), 2);
        });
    }
}
