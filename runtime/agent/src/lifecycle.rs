use crate::{AGENT_KIND, AgentSpec, Runtime, RuntimeError};
use alloc::{collections::BinaryHeap, format, string::String, sync::Arc, vec::Vec};
use core::{cmp::Reverse, ops::Bound, sync::atomic::Ordering};
use iface_context::Contexts;
use iface_environment::{Environments, ForkMode};
use iface_measure::Measurements;
use iface_object::{AgentImage, AgentPaging, ObjectData, ObjectError, ObjectId};
use iface_platform::{CpuId, Locked, MemoryAccounting};

fn diagnose_not_found(
    error: ObjectError,
    callsite: &'static str,
    object: &ObjectId,
) -> RuntimeError {
    if error == ObjectError::NotFound {
        RuntimeError::ObjectAt {
            error,
            callsite,
            object: object.clone(),
        }
    } else {
        error.into()
    }
}

// Keep timer-driven pressure work short so it can be interleaved with incoming
// wakeups. A single image page-out may exceed this slice; the next candidate is
// left for a later maintenance tick.
const PRESSURE_RECLAIM_SLICE_NS: u64 = 1_000_000;
// Bound each contiguous swap write. A single image may exceed this target, but
// small images are combined into several-KiB requests instead of one I/O each.
const PRESSURE_RECLAIM_BATCH_IMAGES: usize = 16;
const PRESSURE_RECLAIM_BATCH_BYTES: usize = 8 * 1024;
const MEMORY_PRESSURE_HIGH_PERCENT: u64 = 90;
const MEMORY_PRESSURE_LOW_PERCENT: u64 = 85;

fn pressure_slice_expired(started: u64, now: u64, limit: u64) -> bool {
    now.saturating_sub(started) >= limit
}

fn memory_pressure_high(used: u64, capacity: u64) -> bool {
    capacity != 0
        && used >= ((capacity as u128) * (MEMORY_PRESSURE_HIGH_PERCENT as u128) / 100) as u64
}

fn memory_pressure_reclaim_bytes(used: u64, capacity: u64) -> usize {
    let low_watermark = ((capacity as u128) * (MEMORY_PRESSURE_LOW_PERCENT as u128) / 100) as u64;
    usize::try_from(used.saturating_sub(low_watermark)).unwrap_or(usize::MAX)
}

fn memory_used_bytes(lifecycle: &Lifecycle) -> u64 {
    lifecycle
        .memory
        .as_ref()
        .map_or(0, |memory| memory.snapshot().used_bytes)
}

pub struct Lifecycle {
    pub contexts: Arc<dyn Contexts>,
    pub pager: Arc<dyn AgentPaging>,
    pub measurements: Arc<dyn Measurements>,
    pub memory: Option<Arc<dyn MemoryAccounting>>,
    pub current_cpu: fn() -> CpuId,
    pub idle_ns: u64,
    pub image_budget_bytes: usize,
}

pub use iface_object::Eviction;

impl iface_object::AgentWorkingSet for Runtime {
    fn context(&self, owner: &ObjectId) -> Result<ObjectId, String> {
        self.description(owner)
            .map(|spec| spec.context)
            .map_err(|e| format!("{e:?}"))
    }

    fn idle(&self, owner: &ObjectId) -> bool {
        self.active_count(owner) == 0
    }

    fn image(&self, owner: &ObjectId) -> Result<Arc<AgentImage>, String> {
        Runtime::image(self, owner).map_err(|e| format!("{e:?}"))
    }

    fn hibernate(&self, owner: &ObjectId) -> Result<Option<Eviction>, String> {
        Runtime::hibernate(self, owner).map_err(|e| format!("{e:?}"))
    }

    fn reclaim(&self, idle_ns: u64, bytes_needed: usize) -> Result<Vec<Eviction>, String> {
        Runtime::reclaim(self, idle_ns, bytes_needed).map_err(|e| format!("{e:?}"))
    }
}

impl Runtime {
    /// Payload owned by a sleeping Agent: identity, subscription entries,
    /// warm-cache metadata and resident images. Shared store/index structures
    /// and allocator node slack do not have a unique owner.
    pub fn resident_bytes(&self, owner: &ObjectId) -> usize {
        let ids = self.host.owner(owner).with(|s| {
            let identity = usize::from(s.live.contains(owner)) * size_of::<u128>();
            let warm = s.warm.get_key_value(owner).map_or(0, |(key, row)| {
                size_of::<(ObjectId, crate::WarmImage)>()
                    + size_of::<(u64, u128)>()
                    + key.kind.capacity()
                    + row.context.kind.capacity()
            });
            let prepared = s
                .prepared
                .as_ref()
                .filter(|slot| slot.owner == *owner)
                .map_or(0, |slot| slot.bytes());
            identity + warm + prepared
        });
        ids + self.services.events.subscription_bytes(owner)
            + self.lifecycle.as_ref().map_or(0, |l| {
                l.pager.resident_bytes(owner) + l.pager.cold_metadata_bytes(owner)
            })
    }
    /// Component ownership alongside the Agent's exclusive resident payload.
    /// Each shared physical counter describes the host and is read once when
    /// reporting totals across Agents. Logical charges may overlap.
    pub fn resource_usage(&self, owner: &ObjectId) -> iface_object::AgentResourceUsage {
        let counters = self.host.state.with(|state| state.resource_counters.clone());
        let mut usage = iface_object::AgentResourceUsage::default();
        for counter in counters.iter() {
            let component = counter(owner);
            usage.logical_bytes = usage.logical_bytes.saturating_add(component.logical_bytes);
            usage.shared_resident_bytes = usage.shared_resident_bytes.saturating_add(component.shared_resident_bytes);
            usage.unknown_resident_blocks = usage.unknown_resident_blocks.saturating_add(component.unknown_resident_blocks);
        }
        usage
    }

    /// The environment keeps a kernel call handle. Its installer owns the
    /// strong service reference so tearing down a host releases both sides.
    pub fn attach_environments(&self, environments: &Arc<dyn Environments>) {
        self.environments
            .with(|s| *s = Some(Arc::downgrade(environments)));
    }
    pub fn environments(&self) -> Option<Arc<dyn Environments>> {
        self.environments.with(|s| s.as_ref()?.upgrade())
    }
    pub fn description(&self, owner: &ObjectId) -> Result<AgentSpec, RuntimeError> {
        if owner.kind != AGENT_KIND {
            return Err(ObjectError::UnknownType.into());
        }
        let record = self
            .services
            .objects
            .read(owner, None)
            .map_err(|error| diagnose_not_found(error, "Runtime::description", owner))?;
        Ok(AgentSpec::decode(&record.data)?)
    }
    pub fn fork(&self, parent: &ObjectId) -> Result<ObjectId, RuntimeError> {
        self.reap_deleted()?;
        let lifecycle = self.lifecycle.as_ref().ok_or(ObjectError::Unsupported)?;
        let env = self.environments().ok_or(ObjectError::Unsupported)?;
        let spec = self.description(parent)?;
        let context = lifecycle.contexts.fork(&spec.context)?;
        let mut cleanup = alloc::vec![context.clone()];
        let result = (|| {
            let environment = env
                .fork(&spec.environment, ForkMode::Shared)
                .map_err(RuntimeError::Environment)?;
            cleanup.push(environment.clone());
            let child = AgentSpec {
                program: spec.program,
                context,
                environment,
                private: Vec::new(),
            };
            Ok(self
                .services
                .objects
                .create(AGENT_KIND, child.encode_fork())?
                .id)
        })();
        if result.is_err() {
            self.host
                .defer(|s| s.cleanup.extend(cleanup.into_iter().rev()));
            self.reap_deleted()?;
        }
        result
    }

    /// Hold this handle for the duration of an activation. A cold Agent needs
    /// only its identity and subscription until the first read discovers its context.
    pub fn image(&self, owner: &ObjectId) -> Result<Arc<AgentImage>, RuntimeError> {
        let lifecycle = self.lifecycle.as_ref().ok_or(ObjectError::Unsupported)?;
        if self.reads_pending.load(Ordering::Acquire)
            && let Some(reader) = self.reader.with(|r| r.clone())
            && let Some(image) = reader.help(self, owner)
        {
            return self.register_image(lifecycle, owner, image, None);
        }
        let cpu = (lifecycle.current_cpu)();
        if let Some(image) = lifecycle
            .pager
            .page_in_cached(owner, cpu, &AgentSpec::context)
        {
            return self.register_image(lifecycle, owner, image, None);
        }
        let resolve = |data: &ObjectData| AgentSpec::context(data).cloned();
        let (image, actual) = match lifecycle
            .pager
            .page_in_resolved(owner, cpu, &resolve)
            .map_err(|error| diagnose_not_found(error, "AgentPaging::page_in_resolved", owner))
        {
            Ok(image) => (image, None),
            Err(RuntimeError::Object(ObjectError::Unsupported)) => {
                let known = self
                    .host
                    .owner(owner)
                    .with(|s| s.warm.get(owner).map(|row| row.context.clone()));
                let context = match known {
                    Some(id) => id,
                    None => self.description(owner)?.context,
                };
                let image = lifecycle
                    .pager
                    .page_in(owner, &context, cpu)
                    .map_err(|error| diagnose_not_found(error, "AgentPaging::page_in", owner))?;
                let actual = resolve(&image.agent.data)?;
                (image, Some(actual))
            }
            Err(error) => return Err(error),
        };
        self.register_image(lifecycle, owner, image, actual.as_ref())
    }

    pub(super) fn register_image(
        &self,
        lifecycle: &Lifecycle,
        owner: &ObjectId,
        image: Arc<AgentImage>,
        expected: Option<&ObjectId>,
    ) -> Result<Arc<AgentImage>, RuntimeError> {
        let context = expected.unwrap_or(&image.context.revision.id);
        let registration =
            iface_object::CommitSpan::new(lifecycle.pager.paging_probe(), "runtime_register", 1);
        let live = self.host.owner(owner).with(|s| {
            if !s.live.contains(owner) {
                return false;
            }
            s.insert_warm(owner, context, self.services.clock.now_ns());
            true
        });
        drop(registration);
        if !live {
            drop(image);
            if lifecycle
                .pager
                .discard(owner, (lifecycle.current_cpu)())
                .is_err()
            {
                self.host.defer(|s| s.deleted_images.insert(owner.clone()));
            }
            return Err(diagnose_not_found(
                ObjectError::NotFound,
                "Runtime::register_image owner no longer live",
                owner,
            ));
        }
        if context != &image.context.revision.id {
            return Err(ObjectError::Conflict.into());
        }
        Ok(image)
    }

    pub fn under_image_pressure(&self) -> bool {
        if !self.host.swap_enabled.load(Ordering::Relaxed) {
            return false;
        }
        self.lifecycle.as_ref().is_some_and(|lifecycle| {
            lifecycle
                .memory
                .as_ref()
                .and_then(|memory| memory.capacity_bytes())
                .filter(|capacity| *capacity != 0)
                .map(|capacity| memory_pressure_high(memory_used_bytes(lifecycle), capacity))
                .unwrap_or_else(|| {
                    lifecycle.pager.total_resident_bytes() > lifecycle.image_budget_bytes
                })
        })
    }

    /// Called on the maintenance carrier after crossing the high watermark.
    pub fn reclaim_pressure(&self) -> Result<Vec<Eviction>, RuntimeError> {
        let lifecycle = self.lifecycle.as_ref().ok_or(ObjectError::Unsupported)?;
        if !self.host.swap_enabled.load(Ordering::Relaxed) {
            return Ok(Vec::new());
        }
        let bytes_needed = lifecycle
            .memory
            .as_ref()
            .and_then(|memory| memory.capacity_bytes())
            .filter(|capacity| *capacity != 0)
            .map(|capacity| memory_pressure_reclaim_bytes(memory_used_bytes(lifecycle), capacity))
            .unwrap_or_else(|| {
                let budget = lifecycle.image_budget_bytes;
                lifecycle
                    .pager
                    .total_resident_bytes()
                    .saturating_sub(budget)
                    .saturating_add((budget / 16).min(65536))
            });
        if bytes_needed == 0 {
            return Ok(Vec::new());
        }
        self.evict_oldest(
            lifecycle.idle_ns,
            bytes_needed,
            Some(PRESSURE_RECLAIM_SLICE_NS),
        )
    }

    pub fn reclaim_idle(&self) -> Result<Vec<Eviction>, RuntimeError> {
        self.services.activities.reclaim_reply_receivers();
        let lifecycle = self.lifecycle.as_ref().ok_or(ObjectError::Unsupported)?;
        if !self.host.swap_enabled.load(Ordering::Relaxed) {
            return Ok(Vec::new());
        }
        self.reap_deleted()?;
        self.evict_oldest(lifecycle.idle_ns, 0, Some(PRESSURE_RECLAIM_SLICE_NS))
    }

    /// Evict idle images, oldest first. A positive byte target also permits
    /// reclaiming younger unpinned images under pressure.
    pub fn reclaim(
        &self,
        idle_ns: u64,
        bytes_needed: usize,
    ) -> Result<Vec<Eviction>, RuntimeError> {
        self.lifecycle.as_ref().ok_or(ObjectError::Unsupported)?;
        if !self
            .host
            .swap_enabled
            .load(core::sync::atomic::Ordering::Relaxed)
        {
            return Ok(Vec::new());
        }
        self.reap_deleted()?;
        self.evict_oldest(idle_ns, bytes_needed, None)
    }

    fn evict_oldest(
        &self,
        idle_ns: u64,
        bytes_needed: usize,
        max_elapsed_ns: Option<u64>,
    ) -> Result<Vec<Eviction>, RuntimeError> {
        let lifecycle = self.lifecycle.as_ref().ok_or(ObjectError::Unsupported)?;
        let started = self.services.clock.now_ns();
        let now = started;
        let mut heads = BinaryHeap::new();
        for (i, shard) in self.host.owners.iter().enumerate() {
            if let Some(key) = shard.with(|s| s.by_last_use.first().cloned()) {
                heads.push(Reverse((key, i)));
            }
        }
        let mut released = 0usize;
        let mut evictions = Vec::new();
        let mut pending = Vec::with_capacity(PRESSURE_RECLAIM_BATCH_IMAGES);
        let mut pending_bytes = 0usize;
        let slice_expired = || max_elapsed_ns.is_some_and(|limit| {
            pressure_slice_expired(started, self.services.clock.now_ns(), limit)
        });
        while let Some(Reverse((key, i))) = heads.pop() {
            if slice_expired() {
                break;
            }
            let (last, random) = key;
            if last > now {
                break;
            }
            let young = now - last < idle_ns;
            if young && released.saturating_add(pending_bytes) >= bytes_needed {
                // Only admit another young image if the older batch actually
                // falls short. A pinned image may release fewer bytes than estimated.
                self.flush_eviction_batch(
                    &mut pending,
                    &mut pending_bytes,
                    &mut released,
                    &mut evictions,
                )?;
                if released >= bytes_needed || slice_expired() {
                    break;
                }
            }
            let agent = ObjectId {
                kind: AGENT_KIND.into(),
                random,
            };
            // Advance past pinned or refreshed candidates. A failed page-out
            // can put this key back in the index; retry it only on a later pass.
            let has_pending_delivery = self.services.events.has_pending_delivery(&agent);
            let (meta, next) = self.host.owners[i].with(|s| {
                let meta = if s.current_candidate(&agent, last) && !has_pending_delivery {
                    s.remove_warm(&agent)
                } else {
                    None
                };
                let next = s
                    .by_last_use
                    .range((Bound::Excluded(&key), Bound::Unbounded))
                    .next()
                    .cloned();
                (meta, next)
            });
            if let Some(next) = next {
                heads.push(Reverse((next, i)));
            }
            if let Some(meta) = meta {
                let image_bytes = lifecycle.pager.resident_bytes(&agent);
                if !pending.is_empty()
                    && (pending.len() >= PRESSURE_RECLAIM_BATCH_IMAGES
                        || pending_bytes.saturating_add(image_bytes) > PRESSURE_RECLAIM_BATCH_BYTES)
                {
                    if let Err(error) = self.flush_eviction_batch(
                        &mut pending,
                        &mut pending_bytes,
                        &mut released,
                        &mut evictions,
                    ) {
                        self.restore_warm(&agent, &meta);
                        return Err(error);
                    }
                    if (young && released >= bytes_needed) || slice_expired() {
                        self.restore_warm(&agent, &meta);
                        break;
                    }
                }
                pending_bytes = pending_bytes.saturating_add(image_bytes);
                pending.push((agent, meta));
                if pending.len() >= PRESSURE_RECLAIM_BATCH_IMAGES
                    || pending_bytes >= PRESSURE_RECLAIM_BATCH_BYTES
                {
                    self.flush_eviction_batch(
                        &mut pending,
                        &mut pending_bytes,
                        &mut released,
                        &mut evictions,
                    )?;
                }
            }
        }
        self.flush_eviction_batch(
            &mut pending,
            &mut pending_bytes,
            &mut released,
            &mut evictions,
        )?;
        Ok(evictions)
    }

    fn flush_eviction_batch(
        &self,
        pending: &mut Vec<(ObjectId, (ObjectId, u64))>,
        pending_bytes: &mut usize,
        released: &mut usize,
        evictions: &mut Vec<Eviction>,
    ) -> Result<(), RuntimeError> {
        if pending.is_empty() {
            return Ok(());
        }
        for eviction in self.evict_batch(pending)? {
            *released = released.saturating_add(eviction.bytes);
            evictions.push(eviction);
        }
        pending.clear();
        *pending_bytes = 0;
        Ok(())
    }

    fn evict_batch(
        &self,
        pending: &[(ObjectId, (ObjectId, u64))],
    ) -> Result<Vec<Eviction>, RuntimeError> {
        let lifecycle = self.lifecycle.as_ref().ok_or(ObjectError::Unsupported)?;
        let owners: Vec<ObjectId> = pending.iter().map(|(owner, _)| owner.clone()).collect();
        let started = self.services.clock.now_ns();
        let outcomes = lifecycle
            .pager
            .page_out_batch(&owners, (lifecycle.current_cpu)());
        let duration_ns = self.services.clock.now_ns().saturating_sub(started);
        if outcomes.len() != pending.len() {
            for (agent, meta) in pending {
                self.restore_warm(agent, meta);
            }
            return Err(ObjectError::InvalidData.into());
        }

        let mut evictions = Vec::new();
        let mut first_error = None;
        for ((agent, meta), outcome) in pending.iter().zip(outcomes) {
            match outcome {
                Ok(0) => {}
                Ok(bytes) => {
                    if self.delivery_reads.load(Ordering::Acquire) {
                        self.services.events.watch_next_delivery(agent);
                        if !self.host.owner(agent).with(|s| s.live.contains(agent)) {
                            self.services.events.cancel_delivery_watch(agent);
                        }
                    } else {
                        self.services.events.park_wake_owner(agent);
                    }
                    evictions.push(Eviction {
                        agent: agent.clone(),
                        bytes,
                        duration_ns,
                    });
                }
                Err(error) => {
                    self.restore_warm(agent, meta);
                    if error != ObjectError::Conflict && first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }
        if let Some(error) = first_error {
            Err(error.into())
        } else {
            Ok(evictions)
        }
    }

    fn restore_warm(&self, agent: &ObjectId, meta: &(ObjectId, u64)) {
        self.host.owner(agent).with(|s| {
            if s.live.contains(agent) && !s.warm.contains_key(agent) {
                s.insert_warm(agent, &meta.0, meta.1);
            }
        });
    }

    pub fn enable_swap(&self, enabled: bool) {
        self.host
            .swap_enabled
            .store(enabled, core::sync::atomic::Ordering::Relaxed);
    }

    /// Hibernation may race a newer activation. Only evict the selected warm revision.
    pub fn hibernate(&self, owner: &ObjectId) -> Result<Option<Eviction>, RuntimeError> {
        if !self
            .host
            .swap_enabled
            .load(core::sync::atomic::Ordering::Relaxed)
        {
            return Ok(None);
        }
        let meta = self.host.owner(owner).with(|s| s.remove_warm(owner));
        match meta {
            Some(meta) => self.evict(owner, &meta),
            None => {
                let Some(pager) = &self.host.idle_pager else {
                    return Ok(None);
                };
                if !self.host.owner(owner).with(|s| s.live.contains(owner))
                    || self.active_count(owner) != 0
                {
                    return Ok(None);
                }
                let start = self.services.clock.now_ns();
                let bytes = pager.park_identity(owner)?;
                if bytes != 0 {
                    self.services.events.park_wake_owner(owner);
                }
                Ok((bytes != 0).then(|| Eviction {
                    agent: owner.clone(),
                    bytes,
                    duration_ns: self.services.clock.now_ns().saturating_sub(start),
                }))
            }
        }
    }

    fn evict(
        &self,
        agent: &ObjectId,
        meta: &(ObjectId, u64),
    ) -> Result<Option<Eviction>, RuntimeError> {
        let lifecycle = self.lifecycle.as_ref().ok_or(ObjectError::Unsupported)?;
        let start = self.services.clock.now_ns();
        match lifecycle
            .pager
            .page_out_bytes(agent, (lifecycle.current_cpu)())
        {
            Ok(0) => Ok(None),
            Ok(bytes) => {
                let duration_ns = self.services.clock.now_ns().saturating_sub(start);
                if self
                    .delivery_reads
                    .load(core::sync::atomic::Ordering::Acquire)
                {
                    self.services.events.watch_next_delivery(agent);
                    // Retirement can finish between page-out and watch registration.
                    if !self.host.owner(agent).with(|s| s.live.contains(agent)) {
                        self.services.events.cancel_delivery_watch(agent);
                    }
                } else {
                    self.services.events.park_wake_owner(agent);
                }
                Ok(Some(Eviction {
                    agent: agent.clone(),
                    bytes,
                    duration_ns,
                }))
            }
            Err(e) => {
                self.host.owner(agent).with(|s| {
                    if !s.live.contains(agent) {
                        return;
                    }
                    if !s.warm.contains_key(agent) {
                        s.insert_warm(agent, &meta.0, meta.1);
                    }
                });
                if e == ObjectError::Conflict {
                    Ok(None)
                } else {
                    Err(e.into())
                }
            }
        }
    }
}

#[cfg(test)]
mod pressure_slice_tests {
    use super::{
        MEMORY_PRESSURE_HIGH_PERCENT, MEMORY_PRESSURE_LOW_PERCENT, PRESSURE_RECLAIM_SLICE_NS,
        memory_pressure_high, memory_pressure_reclaim_bytes, pressure_slice_expired,
    };

    #[test]
    fn pressure_uses_system_memory_high_and_low_watermarks() {
        let capacity = 768 * 1024 * 1024;
        let high = capacity * MEMORY_PRESSURE_HIGH_PERCENT / 100;
        let low = capacity * MEMORY_PRESSURE_LOW_PERCENT / 100;

        assert!(!memory_pressure_high(high - 1, capacity));
        assert!(memory_pressure_high(high, capacity));
        assert!(!memory_pressure_high(capacity, 0));
        assert_eq!(
            memory_pressure_reclaim_bytes(high, capacity),
            (high - low) as usize
        );
        assert_eq!(memory_pressure_reclaim_bytes(low, capacity), 0);
        assert_eq!(memory_pressure_reclaim_bytes(0, capacity), 0);
    }

    #[test]
    fn pressure_slice_stops_between_page_outs_at_its_deadline() {
        let start = 7_000_000_000;
        assert!(!pressure_slice_expired(
            start,
            start + PRESSURE_RECLAIM_SLICE_NS - 1,
            PRESSURE_RECLAIM_SLICE_NS
        ));
        assert!(pressure_slice_expired(
            start,
            start + PRESSURE_RECLAIM_SLICE_NS,
            PRESSURE_RECLAIM_SLICE_NS
        ));
        assert!(!pressure_slice_expired(
            start,
            start - 1,
            PRESSURE_RECLAIM_SLICE_NS
        ));
    }
}
