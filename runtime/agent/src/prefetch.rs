//! A delivery starts one read for each cold image. A carrier that catches up
//! to the read can help the batch without submitting duplicate device I/O.
use super::{ObjectId, Runtime};
use agent_base::sync::ThreadLock;
use alloc::{
    boxed::Box,
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicU8, Ordering};
use iface_platform::{Carriers, Locked};
#[cfg(not(target_os = "none"))]
extern crate std;

#[derive(Default)]
struct Queue {
    batches: VecDeque<Arc<Batch>>,
    pending: BTreeMap<ObjectId, Arc<Batch>>,
    scheduled: bool,
}

struct Batch {
    owners: Vec<ObjectId>,
    state: AtomicU8,
    ready: AtomicU8,
    #[cfg(target_os = "none")]
    changed: agent_base::carriers::Event,
    #[cfg(not(target_os = "none"))]
    changed: (std::sync::Mutex<()>, std::sync::Condvar),
}

impl Batch {
    fn new(owners: Vec<ObjectId>) -> Self {
        Self {
            owners,
            state: AtomicU8::new(0),
            ready: AtomicU8::new(0),
            #[cfg(target_os = "none")]
            changed: agent_base::carriers::Event::new(),
            #[cfg(not(target_os = "none"))]
            changed: Default::default(),
        }
    }

    fn mark_ready(&self, index: usize) {
        self.ready.fetch_or(1 << index, Ordering::Release);
        self.notify();
    }

    fn finish(&self) {
        self.state.store(2, Ordering::Release);
        self.notify();
    }

    fn notify(&self) {
        #[cfg(target_os = "none")]
        self.changed.signal();
        #[cfg(not(target_os = "none"))]
        {
            let _guard = self.changed.0.lock().unwrap();
            self.changed.1.notify_all();
        }
    }

    fn wait_for(&self, index: usize) {
        let pending = || {
            self.ready.load(Ordering::Acquire) & (1 << index) == 0
                && self.state.load(Ordering::Acquire) != 2
        };
        #[cfg(target_os = "none")]
        loop {
            // Sample before rechecking both publications so a completion
            // racing waiter registration also makes the park return.
            let observed = self.changed.generation();
            if !pending() {
                break;
            }
            self.changed.wait(observed);
        }
        #[cfg(not(target_os = "none"))]
        {
            let guard = self.changed.0.lock().unwrap();
            drop(self.changed.1.wait_while(guard, |_| pending()).unwrap());
        }
    }
}

pub(super) struct Reader {
    queue: ThreadLock<Queue>,
    runtime: Weak<Runtime>,
    carriers: Arc<dyn Carriers>,
    cpus: u32,
}

impl Reader {
    fn accept(self: &Arc<Self>, owners: Vec<ObjectId>) {
        let Some(runtime) = self.runtime.upgrade() else {
            return;
        };
        if owners.is_empty() {
            return;
        }
        let launch = self.queue.with(|q| {
            for group in owners.chunks(8) {
                let owners: Vec<_> = group
                    .iter()
                    .filter(|id| !q.pending.contains_key(*id))
                    .cloned()
                    .collect();
                if owners.is_empty() {
                    continue;
                }
                let batch = Arc::new(Batch::new(owners));
                for id in &batch.owners {
                    q.pending.insert(id.clone(), batch.clone());
                }
                q.batches.push_back(batch);
            }
            runtime
                .reads_pending
                .store(!q.pending.is_empty(), Ordering::Release);
            !q.batches.is_empty() && !core::mem::replace(&mut q.scheduled, true)
        });
        if launch {
            let cpu = runtime.lifecycle.as_ref().map_or(0, |l| (l.current_cpu)());
            let reader = self.clone();
            let host = runtime.clone();
            if self
                .carriers
                .dispatch((cpu + 1) % self.cpus, Box::new(move || reader.drain(&host)))
                .is_err()
            {
                // An activating recipient can claim its own batch. A later
                // delivery retries scheduling anything that is still queued.
                self.queue.with(|q| q.scheduled = false);
            }
        }
    }

    fn drain(&self, runtime: &Runtime) {
        while let Some(batch) = self.queue.with(|q| {
            let next = q.batches.pop_front();
            if next.is_none() {
                q.scheduled = false;
            }
            next
        }) {
            self.read(runtime, &batch);
        }
    }

    fn read(&self, runtime: &Runtime, batch: &Arc<Batch>) {
        if batch
            .state
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        if runtime.host.swap_enabled.load(Ordering::Relaxed)
            && let Some(lifecycle) = &runtime.lifecycle
        {
            let owners: Vec<_> = batch
                .owners
                .iter()
                .filter(|id| {
                    runtime
                        .host
                        .owner(id)
                        .with(|s| s.live.contains(*id) && !s.warm.contains_key(*id))
                })
                .cloned()
                .collect();
            let cpu = (lifecycle.current_cpu)();
            let mut cold = Vec::new();
            for owner in owners {
                if let Some(image) =
                    lifecycle
                        .pager
                        .page_in_cached(&owner, cpu, &super::AgentSpec::context)
                {
                    let _ = runtime.register_image(lifecycle, &owner, image, None);
                    let index = batch.owners.iter().position(|id| id == &owner).unwrap();
                    batch.mark_ready(index);
                } else {
                    cold.push(owner);
                }
            }
            let _ = lifecycle.pager.page_in_batch(
                &cold,
                (lifecycle.current_cpu)(),
                &|data| super::AgentSpec::context(data).cloned(),
                &mut |owner, image| {
                    let _ = runtime.register_image(lifecycle, owner, image, None);
                    if let Some(index) = batch.owners.iter().position(|id| id == owner) {
                        batch.mark_ready(index);
                    }
                },
            );
        }
        self.queue.with(|q| {
            if !q.scheduled {
                q.batches.retain(|queued| !Arc::ptr_eq(queued, batch));
            }
            for id in &batch.owners {
                q.pending.remove(id);
            }
            runtime
                .reads_pending
                .store(!q.pending.is_empty(), Ordering::Release);
        });
        batch.finish();
    }

    pub(super) fn help(
        &self,
        runtime: &Runtime,
        id: &ObjectId,
    ) -> Option<Arc<iface_object::AgentImage>> {
        let batch = self.queue.with(|q| q.pending.get(id).cloned())?;
        // Verified in-memory rows can be installed by their own consuming CPU.
        // Only device misses wait behind the other owners in this read batch.
        if let Some(lifecycle) = &runtime.lifecycle
            && let Some(image) = lifecycle.pager.page_in_cached(
                id,
                (lifecycle.current_cpu)(),
                &super::AgentSpec::context,
            )
        {
            return Some(image);
        }
        self.read(runtime, &batch);
        let index = batch
            .owners
            .iter()
            .position(|owner| owner == id)
            .expect("pending batch member");
        batch.wait_for(index);
        None
    }
}

impl Runtime {
    pub fn enable_delivery_reads(
        self: &Arc<Self>,
        carriers: Arc<dyn Carriers>,
        cpus: u32,
        _yield_carrier: fn(),
    ) {
        let reader = Arc::new(Reader {
            queue: ThreadLock::new(Queue::default()),
            runtime: Arc::downgrade(self),
            carriers,
            cpus: cpus.max(1),
        });
        self.reader.with(|r| *r = Some(reader.clone()));
        self.services
            .events
            .set_delivery_listener(Arc::new(move |owners| reader.accept(owners)));
        self.delivery_reads.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread, time::Duration};

    #[test]
    fn object_ready_and_batch_end_release_their_waiters() {
        let owners = (0..2)
            .map(|random| ObjectId {
                kind: "agent".into(),
                random,
            })
            .collect();
        let batch = Batch::new(owners);
        let (tx, rx) = mpsc::channel();
        thread::scope(|scope| {
            for index in 0..2 {
                let batch = &batch;
                let tx = tx.clone();
                scope.spawn(move || {
                    batch.wait_for(index);
                    tx.send(index).unwrap();
                });
            }
            batch.mark_ready(0);
            let first = rx.recv_timeout(Duration::from_secs(2));
            batch.finish();
            assert_eq!(first, Ok(0));
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Ok(1));
        });
        batch.wait_for(1);
    }
}
