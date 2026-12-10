use super::*;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
use iface_event::direct::{
    DIRECT_REASONS, DirectAgentCalls, DirectCompletion, DirectFallback, SynchronousEntry,
};
use iface_kernel::CallContext;

#[derive(Clone)]
pub(super) struct Binding {
    environment: ObjectId,
    entry: Arc<dyn SynchronousEntry>,
    cpu: Option<u32>,
}

#[derive(Default)]
pub(super) struct Counts {
    hits: AtomicU64,
    fallback: [AtomicU64; DIRECT_REASONS.len()],
}

impl DirectAgentCalls for Runtime {
    fn bind(
        &self,
        owner: &ObjectId,
        environment: &ObjectId,
        entry: Arc<dyn SynchronousEntry>,
    ) -> Result<(), DirectFallback> {
        use DirectFallback::*;
        let record = self
            .services
            .objects
            .read(owner, None)
            .map_err(|_| Missing)?;
        let spec = AgentSpec::decode(&record.data).map_err(|_| Missing)?;
        if spec.environment != *environment {
            return Err(Missing);
        }
        self.host.owner(owner).with(|s| {
            if !s.live.contains(owner) {
                return Err(Missing);
            }
            s.direct.insert(
                owner.clone(),
                Arc::new(Binding {
                    environment: environment.clone(),
                    entry: entry.clone(),
                    cpu: None,
                }),
            );
            Ok(())
        })?;
        // An Agent update invalidates the binding under the same owner lock.
        // Cover an update between reading the description and installation.
        if !self
            .services
            .objects
            .read(owner, None)
            .is_ok_and(|r| r.revision == record.revision)
        {
            self.host.owner(owner).with(|s| {
                if s.direct
                    .get(owner)
                    .is_some_and(|b| Arc::ptr_eq(&b.entry, &entry))
                {
                    s.direct.remove(owner);
                }
            });
            return Err(Missing);
        }
        Ok(())
    }

    fn place(&self, owner: &ObjectId, cpu: Option<u32>) -> Result<(), DirectFallback> {
        self.host.owner(owner).with(|s| {
            let binding = s.direct
                .get_mut(owner)
                .ok_or(DirectFallback::Unregistered)?;
            Arc::make_mut(binding).cpu = cpu;
            Ok(())
        })
    }

    fn try_call(
        &self,
        caller: &CallContext,
        owner: &ObjectId,
        event: &Arc<Event>,
        first: &mut dyn FnMut() -> bool,
    ) -> Option<DirectCompletion> {
        use DirectFallback::*;
        let mut attempt = || {
            let cpu = self.lifecycle.as_ref().map_or(0, |l| (l.current_cpu)());
            let binding = self
                .host
                .owner(owner)
                .try_with(|s| {
                    let binding = s.direct.get(owner).ok_or(Unregistered)?;
                    if binding.cpu.is_some_and(|placed| placed != cpu) {
                        return Err(Placement);
                    }
                    Ok(binding.clone())
                })
                .ok_or(WouldWait)??;
            if caller.agent == *owner {
                return Err(Busy);
            }
            if !first() {
                return Err(Queued);
            }
            // This is the normal wake receiver's per-owner exclusion. Messages
            // arriving during preparation remain queued, and releasing it on a
            // decline notifies the normal receiver if one arrived meanwhile.
            let mut permit = self.services.events.reserve_direct(owner)?;
            let callee = CallContext {
                agent: owner.clone(),
                activity: caller.activity.clone(),
            };
            let leaf = binding
                .entry
                .prepare(&callee, &binding.environment, event)?;
            if !self
                .services
                .activities
                .owner_idle(owner)
                .ok_or(WouldWait)?
            {
                return Err(Busy);
            }
            self.host
                .owner(owner)
                .try_with(|s| {
                    if s.turns.for_owner(owner).frames != 0 || s.parked_wakes.contains_key(owner)
                    {
                        return Err(Busy);
                    }
                    let current = s.direct.get(owner).ok_or(Missing)?;
                    if !Arc::ptr_eq(&binding.entry, &current.entry) {
                        return Err(Missing);
                    }
                    if current.cpu.is_some_and(|placed| placed != cpu) {
                        return Err(Placement);
                    }
                    Ok(())
                })
                .ok_or(WouldWait)??;
            if !first() {
                return Err(Queued);
            }
            self.services
                .events
                .deliver_direct(owner, event, &mut permit)?;
            // Past this point the envelope belongs to this invocation. An error
            // from the synchronous body completes the request exactly once.
            let result = leaf();
            Ok(DirectCompletion { result, permit })
        };
        match attempt() {
            Ok(result) => {
                self.direct_counts.hits.fetch_add(1, Relaxed);
                Some(result)
            }
            Err(reason) => {
                self.direct_counts.fallback[reason as usize].fetch_add(1, Relaxed);
                None
            }
        }
    }
    fn counts(&self) -> (u64, [u64; DIRECT_REASONS.len()]) {
        (
            self.direct_counts.hits.load(Relaxed),
            self.direct_counts
                .fallback
                .each_ref()
                .map(|n| n.load(Relaxed)),
        )
    }
}
