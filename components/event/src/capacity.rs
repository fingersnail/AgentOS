//! Only a refused activity publication enters this registry. The lock
//! serializes registration, reachability and admission across source partitions.
//! Delivery callbacks run after the registry and the event locks are released.
use super::*;
use core::cell::RefCell;
use iface_event::capacity::{CycleCounts, WaitTarget, WaitTargets};

pub(super) struct Check<'a> {
    allowed: &'a BTreeSet<ObjectId>,
    watch: &'a CapacityNotice,
    full: RefCell<BTreeMap<ObjectId, usize>>,
}

impl Check<'_> {
    #[cold]
    #[inline(never)]
    pub fn admit(
        &self,
        queue: &mut DeliveryPartition,
        owner: &ObjectId,
        group: Option<&Pending>,
        reserved: usize,
        slots: usize,
        limit: usize,
    ) -> bool {
        let excess = queue.excess(owner, group, reserved, slots, limit);
        if excess == 0 {
            return true;
        }
        self.full.borrow_mut().insert(owner.clone(), excess);
        if self.allowed.contains(owner) {
            return true;
        }
        queue.admits(owner, group, reserved, slots, limit, Some(self.watch))
    }
}

struct Blocked {
    recipients: Vec<ObjectId>,
    watch: Weak<dyn Fn() + Send + Sync>,
}

#[derive(Default)]
struct Registry {
    targets: Option<Weak<dyn WaitTargets>>,
    waiting: BTreeMap<ObjectId, BTreeMap<ObjectId, Blocked>>,
    published: BTreeMap<ObjectId, Weak<dyn Fn() + Send + Sync>>,
    counts: CycleCounts,
}

pub(super) trait WaitService: Send + Sync {
    fn install(&self, targets: Weak<dyn WaitTargets>);
    fn recheck_join(&self, child: &ObjectId);
    fn counts(&self) -> CycleCounts;
    fn retry(
        &self,
        bus: &dyn RetryBus,
        turns: Option<&dyn iface_object::TurnProbe>,
        event: &Arc<Event>,
        activity: &ObjectId,
        request: &ObjectId,
        watch: &CapacityNotice,
    ) -> Result<ActivityPublication, EventError>;
}

struct Waits(ThreadLock<Registry>);

#[cold]
#[inline(never)]
pub(super) fn service() -> alloc::boxed::Box<dyn WaitService> {
    alloc::boxed::Box::new(Waits(ThreadLock::new(Registry::default())))
}

impl WaitService for Waits {
    #[cold]
    #[inline(never)]
    fn install(&self, targets: Weak<dyn WaitTargets>) {
        self.0.with(|registry| registry.targets = Some(targets));
    }

    #[cold]
    #[inline(never)]
    fn recheck_join(&self, child: &ObjectId) {
        let notices = self.0.with(|registry| {
            let requests = registry.waiting.get(child)?;
            let target = registry.targets.as_ref()?.upgrade()?.waiting_on(child);
            Some(requests.iter().filter_map(|(request, blocked)| {
                match &target {
                    WaitTarget::Runnable => blocked.watch.upgrade(),
                    WaitTarget::Reply { request: current, .. } if current == request => {
                        blocked.watch.upgrade()
                    }
                    _ => None,
                }
            }).collect::<Vec<_>>())
        });
        // The request's normal retry revalidates all recipients atomically.
        // It reenters this registry, so release the lock before notifying it.
        for notify in notices.into_iter().flatten() {
            notify();
        }
    }

    #[cold]
    #[inline(never)]
    fn counts(&self) -> CycleCounts {
        self.0.with(|registry| registry.counts.clone())
    }

    #[cold]
    #[inline(never)]
    fn retry(
        &self,
        bus: &dyn RetryBus,
        turns: Option<&dyn iface_object::TurnProbe>,
        event: &Arc<Event>,
        activity: &ObjectId,
        request: &ObjectId,
        watch: &CapacityNotice,
    ) -> Result<ActivityPublication, EventError> {
        let mut notices = Vec::new();
        let result = self.0.with(|registry| {
            registry.retry(activity, request, watch, &mut |check| {
                EventTrace::admit_names(event);
                let begin = turns.map(|probe| probe.now_ns());
                let ((result, wake), effects) = bus.commit(event, check);
                let begin =
                    begin.filter(|_| matches!(result, Ok(ActivityPublication::Published(_))));
                if !effects.is_empty() || wake.is_some() || begin.is_some() {
                    notices.push((effects, wake, begin));
                }
                result
            })
        });
        for (effects, wake, begin) in notices {
            bus.finish(effects);
            if let Some((notify, matched)) = wake {
                for wait in &matched {
                    notify(wait);
                }
            }
            if let (Some(probe), Some(begin)) = (turns, begin) {
                let parent = event.cause.as_ref().map(|cause| match cause {
                    Cause::Activity(id) | Cause::Event(id) => id,
                });
                probe.span(
                    "publish",
                    &event.id,
                    parent,
                    begin,
                    probe.now_ns(),
                    event.time_ns,
                );
            }
        }
        result
    }
}

impl Registry {
    fn remove(&mut self, activity: &ObjectId, request: &ObjectId) {
        if let Some(requests) = self.waiting.get_mut(activity) {
            requests.remove(request);
            if requests.is_empty() {
                self.waiting.remove(activity);
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn closes_cycle(
        &self,
        targets: &dyn WaitTargets,
        owner: &ObjectId,
        publisher: &ObjectId,
        steps: &mut usize,
    ) -> bool {
        let mut stack: Vec<_> = targets.busy_root(owner).into_iter().collect();
        let mut seen = BTreeSet::new();
        while let Some(activity) = stack.pop() {
            if !seen.insert(activity.clone()) {
                continue;
            }
            *steps += 1;
            if &activity == publisher {
                return true;
            }
            let next = targets.waiting_on(&activity);
            let requests = self.waiting.get(&activity);
            let blocked = match &next {
                WaitTarget::Runnable => requests,
                WaitTarget::Reply { .. } => requests,
                _ => None,
            };
            let mut at_capacity = false;
            if let Some(blocked) = blocked {
                for (id, wait) in blocked {
                    if matches!(&next, WaitTarget::Reply { request, .. } if request != id)
                        || wait.watch.strong_count() == 0
                    {
                        continue;
                    }
                    at_capacity = true;
                    stack.extend(wait.recipients.iter().filter_map(|r| targets.busy_root(r)));
                }
            }
            if !at_capacity {
                match next {
                    WaitTarget::Activity(target)
                    | WaitTarget::Reply {
                        target: Some(target),
                        ..
                    } => stack.push(target),
                    _ => {}
                }
            }
        }
        false
    }

    #[cold]
    #[inline(never)]
    fn retry(
        &mut self,
        activity: &ObjectId,
        request: &ObjectId,
        watch: &CapacityNotice,
        publish: &mut dyn FnMut(&Check<'_>) -> Result<ActivityPublication, EventError>,
    ) -> Result<ActivityPublication, EventError> {
        // Requests own their notices. Dropping a cancelled request invalidates
        // its graph edge even if its destination never dequeues another wake.
        self.waiting.retain(|_, requests| {
            requests.retain(|_, r| r.watch.strong_count() != 0);
            !requests.is_empty()
        });
        self.published.retain(|_, w| w.strong_count() != 0);
        if self.published.contains_key(request) {
            return Ok(ActivityPublication::Published(Vec::new()));
        }
        let mut allowed = BTreeSet::new();
        loop {
            let check = Check {
                allowed: &allowed,
                watch,
                full: RefCell::default(),
            };
            let result = publish(&check);
            let full = check.full.into_inner();
            if !matches!(result, Ok(ActivityPublication::AtCapacity)) {
                self.remove(activity, request);
                if result.is_ok() {
                    self.published
                        .insert(request.clone(), Arc::downgrade(watch));
                    if !full.is_empty() {
                        self.counts.admitted_publications += 1;
                        for (owner, depth) in full {
                            let high = self.counts.max_excess.entry(owner).or_default();
                            *high = (*high).max(depth);
                        }
                    }
                }
                return result;
            }
            self.waiting.entry(activity.clone()).or_default().insert(
                request.clone(),
                Blocked {
                    recipients: full.keys().cloned().collect(),
                    watch: Arc::downgrade(watch),
                },
            );
            let Some(targets) = self.targets.as_ref().and_then(Weak::upgrade) else {
                return result;
            };
            let mut steps = 0;
            let cyclic: BTreeSet<_> = full
                .keys()
                .filter(|r| self.closes_cycle(targets.as_ref(), r, activity, &mut steps))
                .cloned()
                .collect();
            *self.counts.check_steps.entry(steps).or_default() += 1;
            // A full bystander still has its capacity watch. Retry only when
            // every currently full recipient is on a path back to the caller.
            if cyclic.len() != full.len() || cyclic == allowed {
                return result;
            }
            allowed = cyclic;
        }
    }
}

impl Pending {
    fn match_route(&mut self, sub: &member::Route, check_semantics: bool) {
        if sub.filter.semantic.is_some() && check_semantics {
            self.undecided += 1;
        } else {
            let decision = if sub.filter.semantic.is_some() {
                Decision::Unchecked
            } else {
                Decision::Match
            };
            self.accept(&sub.id, sub.coalesce, decision);
        }
    }
}

impl EventState {
    fn recursive_semantic_event(&self, event: &Event) -> bool {
        self.matcher_scratch == Some(event.source.kind.as_str())
            || (event.source.kind == "subscription"
                && event
                    .related
                    .iter()
                    .any(|r| self.matcher_scratch == Some(r.kind.as_str())))
            || self.matcher.as_ref().is_some_and(|owner| {
                (event.kind == "activity.state" || event.kind.starts_with("model."))
                    && event.related.contains(owner)
            })
    }

    /// Called only after this exact activity publication was refused. The event-state
    /// lock excludes new admissions, and the recipient partition lock observes any
    /// insertion already authorized before we acquired the state. Consumers may
    /// release credit while we inspect other recipients, but cannot consume credit.
    #[cold]
    #[inline(never)]
    fn capacity_retry(
        &mut self,
        event: &Arc<Event>,
        check: &Check<'_>,
    ) -> (
        Result<ActivityPublication, EventError>,
        Option<publication::SourceNotice>,
    ) {
        let attempt = self.publish_and_wake(
            Envelope::Shared(event),
            Publisher::Activity(Some(check.watch)),
            None,
        );
        if !matches!(attempt.0, Ok(ActivityPublication::AtCapacity)) {
            return attempt;
        }

        // Project just the wake credits, including the semantic matcher's extra
        // slot. Shared broadcast readers are inbox-only and consume no wake credit.
        let index = self.index.clone();
        let linear = self.linear.clone();
        let matched = index::matching(index.as_deref(), &linear, &mut self.counts, event, None);
        let recursive = self.recursive_semantic_event(event);
        let check_semantics = !recursive && !(self.automatic && self.matcher.is_none());
        let matcher = self
            .matcher
            .clone()
            .filter(|_| !recursive && matched.iter().any(|route| route.filter.semantic.is_some()));
        let mut recipients = BTreeMap::<Arc<ObjectId>, Option<Pending>>::new();
        if let Some(owner) = &matcher {
            recipients.insert(Arc::new(owner.clone()), None);
        }
        for route in matched
            .iter()
            .filter(|route| route.delivery == Delivery::Wake)
        {
            recipients
                .entry(route.owner.clone())
                .or_default()
                .get_or_insert_with(|| Pending::new(event.clone()))
                .match_route(route, check_semantics);
        }

        let mut admitted = true;
        for (owner, group) in &recipients {
            let destination = Destination {
                owner: owner.clone(),
                mode: Delivery::Wake,
            };
            let (reserved, same_source) = Self::destination_waits(&self.waiting, &destination)
                .fold((0, false), |(n, same), (lane, pending)| {
                    (n + pending.len(), same || lane.source == event.source)
                });
            let slots = usize::from(group.is_some())
                + usize::from(matcher.as_ref() == Some(owner.as_ref()));
            self.wakes
                .with(iface_event::wake_partition(owner), |queue| {
                    // Visit even after a refusal: every full recipient is an edge,
                    // and each unrelated blocker must retain its capacity watch.
                    admitted &= check.admit(
                        queue,
                        owner,
                        group.as_ref().filter(|_| self.coalescing && !same_source),
                        reserved,
                        slots,
                        self.inbox_limit.max(1),
                    );
                });
        }
        if !admitted {
            return attempt;
        }

        // Every required credit was available or was authorized for this cycle.
        // Commit under the same state and source locks. The trusted publisher
        // skips the redundant credit check and retains the usual ordered delivery.
        self.publish_and_wake(Envelope::Shared(event), Publisher::Kernel, None)
    }
}

/// The graph and its retry loop are shared by all event-state lock implementations.
/// Only the source transaction and its post-commit listener need the concrete bus.
pub(super) trait RetryBus {
    fn commit(
        &self,
        event: &Arc<Event>,
        check: &Check<'_>,
    ) -> (
        (
            Result<ActivityPublication, EventError>,
            Option<publication::SourceNotice>,
        ),
        PostCommit,
    );
    fn finish(&self, effects: PostCommit);
}

impl<L: Locked<EventState>> RetryBus for EventBus<L> {
    #[cold]
    #[inline(never)]
    fn commit(
        &self,
        event: &Arc<Event>,
        check: &Check<'_>,
    ) -> (
        (
            Result<ActivityPublication, EventError>,
            Option<publication::SourceNotice>,
        ),
        PostCommit,
    ) {
        let commit = || self.commit_update(|s| s.capacity_retry(event, check));
        match &self.publication {
            Some(sources) => sources.with_source(&event.source, commit),
            None => commit(),
        }
    }

    #[cold]
    #[inline(never)]
    fn finish(&self, effects: PostCommit) {
        self.finish_update(effects);
    }
}

#[cfg(test)]
mod tests;
