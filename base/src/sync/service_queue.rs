use super::ThreadLock;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use iface_platform::Locked;

struct Client<S> {
    data: *mut (),
    step: unsafe fn(*mut (), &mut S, bool) -> bool,
}
// Registration requires a Send callback. The queue lock serializes *all*
// uses and deregistration before its borrow expires.
unsafe impl<S> Send for Client<S> {}

struct Inner<S> {
    state: S,
    clients: Vec<Client<S>>,
}

impl<S> Inner<S> {
    fn service(&mut self, owner: *mut ()) {
        self.clients
            .retain(|c| !unsafe { (c.step)(c.data, &mut self.state, c.data != owner) });
    }
}

/// Any caller may advance every registered operation, including one whose
/// carrier was preempted on this CPU. Callbacks execute under the queue lock.
pub struct ServiceQueue<S>(ThreadLock<Inner<S>>);

struct Registration<'a, S>(&'a ServiceQueue<S>, *mut ());
impl<S> Drop for Registration<'_, S> {
    fn drop(&mut self) {
        self.0
            .0
            .with(|inner| inner.clients.retain(|c| c.data != self.1));
    }
}

impl<S> ServiceQueue<S> {
    pub fn new(state: S) -> Self {
        Self(ThreadLock::new(Inner {
            state,
            clients: Vec::new(),
        }))
    }

    /// Commit work prepared by a caller outside the queue. Registered clients
    /// next observe the updated state in their normal service pass.
    pub fn with_state<R>(&self, update: impl FnOnce(&mut S) -> R) -> R {
        self.0.with(|inner| update(&mut inner.state))
    }

    /// A device completion carrier advances outstanding requests once. Each
    /// completed request signals its own waiter before its borrow is released.
    pub fn service(&self) {
        self.0.with(|inner| inner.service(core::ptr::null_mut()));
    }

    /// Register a borrowed operation until it returns a result. observe() is
    /// sampled before checking the hardware, for generation-based IRQ waits.
    pub fn run<R: Send, G>(
        &self,
        step: impl FnMut(&mut S) -> Option<R> + Send,
        observe: impl Fn() -> G,
        may_sleep: impl Fn(&S) -> bool,
        wait: impl FnMut(G, bool),
    ) -> R {
        self.run_inner(step, observe, may_sleep, wait, None::<fn()>)
    }

    /// A completing helper signals only the registration whose result it filled.
    pub fn run_with_wake<R: Send, G>(
        &self,
        step: impl FnMut(&mut S) -> Option<R> + Send,
        observe: impl Fn() -> G,
        may_sleep: impl Fn(&S) -> bool,
        wait: impl FnMut(G, bool),
        wake: impl Fn() + Sync,
    ) -> R {
        self.run_inner(step, observe, may_sleep, wait, Some(wake))
    }

    fn run_inner<R: Send, G>(
        &self,
        mut step: impl FnMut(&mut S) -> Option<R> + Send,
        observe: impl Fn() -> G,
        may_sleep: impl Fn(&S) -> bool,
        mut wait: impl FnMut(G, bool),
        wake: Option<impl Fn() + Sync>,
    ) -> R {
        unsafe fn call<S, F: FnMut(&mut S, bool) -> bool>(
            ptr: *mut (),
            s: &mut S,
            other: bool,
        ) -> bool {
            // The registration guard owns the borrow for the duration of run().
            unsafe { (&mut *ptr.cast::<F>())(s, other) }
        }
        fn erase<S, F: FnMut(&mut S, bool) -> bool + Send>(f: &mut F) -> Client<S> {
            Client {
                data: (f as *mut F).cast(),
                step: call::<S, F>,
            }
        }
        let finished = AtomicBool::new(false);
        let mut output = None;
        let mut callback = |s: &mut S, other: bool| {
            if let Some(result) = step(s) {
                output = Some(result);
                finished.store(true, Ordering::Release);
                if other && let Some(wake) = &wake {
                    wake();
                }
                true
            } else {
                false
            }
        };
        let entry = erase(&mut callback);
        let guard = Registration(self, entry.data);
        let mut register = Some(entry);
        loop {
            let generation = observe();
            let (done, sleep) = self.0.with(|inner| {
                if let Some(entry) = register.take() {
                    inner.clients.push(entry);
                }
                if !finished.load(Ordering::Acquire) {
                    inner.service(guard.1);
                }
                let done = finished.load(Ordering::Acquire);
                (
                    done,
                    !done
                        && (wake.is_some() || inner.clients.len() == 1)
                        && may_sleep(&inner.state),
                )
            });
            if done {
                // We have also acquired the queue lock after any remote poll.
                // The completed callback was removed while holding that lock.
                core::mem::forget(guard);
                return output.unwrap();
            }
            wait(generation, sleep);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::AtomicUsize;
    extern crate std;

    #[test]
    fn completion_signals_only_the_waiter_whose_result_is_ready() {
        let queue = ServiceQueue::new(0u8);
        let rendezvous = std::sync::Barrier::new(3);
        let wakes = [const { AtomicUsize::new(0) }; 2];
        std::thread::scope(|scope| {
            for (index, count) in wakes.iter().enumerate() {
                let queue = &queue;
                let rendezvous = &rendezvous;
                scope.spawn(move || {
                    queue.run_with_wake(
                        |ready| (*ready & (1 << index) != 0).then_some(()),
                        || (),
                        |_| true,
                        |_, _| {
                            rendezvous.wait();
                            rendezvous.wait();
                        },
                        || {
                            count.fetch_add(1, Ordering::Relaxed);
                        },
                    );
                });
            }
            rendezvous.wait();
            queue.with_state(|ready| *ready = 1);
            queue.service();
            let first = wakes.each_ref().map(|count| count.load(Ordering::Relaxed));
            queue.with_state(|ready| *ready = 3);
            queue.service();
            rendezvous.wait();
            assert_eq!(first, [1, 0]);
        });
        assert_eq!(wakes.map(AtomicUsize::into_inner), [1, 1]);
    }

    #[test]
    fn second_client_can_finish_a_descheduled_borrower() {
        let q = ServiceQueue::new(0u8);
        let parked = AtomicUsize::new(0);
        let mut destination = [0u8; 4];
        std::thread::scope(|scope| {
            scope.spawn(|| {
                q.run(
                    |state| {
                        if *state == 0 {
                            return None;
                        }
                        destination.fill(*state);
                        Some(())
                    },
                    || (),
                    |_| false,
                    |_, _| {
                        parked.store(1, Ordering::Release);
                        while parked.load(Ordering::Acquire) == 1 {
                            std::thread::yield_now();
                        }
                    },
                )
            });
            while parked.load(Ordering::Acquire) == 0 {
                std::thread::yield_now();
            }
            let value = q.run(
                |state| match *state {
                    0 => {
                        *state = 7;
                        None
                    }
                    val => Some(val),
                },
                || (),
                |_| false,
                |_, _| {},
            );
            assert_eq!(value, 7);
            parked.store(2, Ordering::Release);
        });
        assert_eq!(destination, [7; 4]);
    }
}
