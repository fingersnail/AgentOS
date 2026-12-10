#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;

use agent_assembly::Registry;
use alloc::{collections::BTreeMap, format, string::String, sync::Arc, vec};
use core::{fmt::Write, ops::Range};
use iface_context::{CONTEXT_GROWTH, Contexts, OpenSegment, Part, Segment, SegmentKind, Snapshot};
use iface_event::{
    Delivery, Events, Filter, ObjectScope, PeriodicEvents, Subscription, TIMER_EXPIRED,
};
use iface_harness::HarnessHost;
use iface_harness::{Continuation, Harness, Input, Step};
use iface_kernel::Value;
use iface_object::{
    CompletionWait, ContentHash, ObjectData, ObjectError, ObjectId, Objects, Reference,
    ReferenceKind,
};
use iface_platform::Locked;
use iface_system_agent::{SharedState, SystemServices};
use iface_system_agent::{TextJob, TextModel, TraceSink, error, step};
use operation_order::OperationQueue;

#[derive(Clone, Copy)]
pub struct Policy {
    pub segments: usize,
    pub bytes: usize,
    pub cached_prefix: usize,
    pub period_ns: u64,
}
#[derive(Clone, Copy)]
struct Review {
    version: u64,
    cached_prefix: usize,
    input: ContentHash,
}

struct Watch {
    last_review: Option<Review>,
    completed: u64,
    submissions: u64,
    policy: Policy,
    busy: bool,
}
struct Work {
    job: alloc::boxed::Box<dyn TextJob>,
    target: ObjectId,
    before: Snapshot,
    range: Range<usize>,
    started: u64,
    review: Review,
}
#[derive(Default)]
struct State {
    enrollments: BTreeMap<ObjectId, Arc<OperationQueue>>,
    watches: BTreeMap<ObjectId, Watch>,
    work: BTreeMap<ObjectId, Work>,
}
struct Organizer {
    contexts: Arc<dyn Contexts>,
    model: Arc<dyn TextModel>,
    trace: Arc<dyn TraceSink>,
    state: SharedState<State>,
}
pub struct Organization {
    owner: ObjectId,
    runtime: Arc<dyn HarnessHost>,
    events: Arc<dyn Events>,
    periodic: Arc<dyn PeriodicEvents>,
    entropy: Arc<dyn iface_platform::Entropy>,
    objects: Arc<dyn Objects>,
    waiter: Option<Arc<dyn CompletionWait>>,
    harness: Arc<Organizer>,
}

impl Organization {
    /// Return the watch's completed review turns and successful model submissions, in order.
    /// An unwatched context returns `None`.
    pub fn watch_progress(&self, context: &ObjectId) -> Option<(u64, u64)> {
        self.harness
            .state
            .with(|s| s.watches.get(context).map(|w| (w.completed, w.submissions)))
    }

    /// Enroll a live context. Growth and timer subscriptions wake the organizer for individual turns.
    pub fn watch(self: &Arc<Self>, context: &ObjectId, policy: Policy) -> Result<(), String> {
        if policy.period_ns == 0 {
            return Err("organizer period must be positive".into());
        }
        // Only queue membership is protected by the state lock. A registration
        // keeps its FIFO turn while the policy and subscription are published.
        let queue = self
            .harness
            .state
            .with(|s| s.enrollments.entry(context.clone()).or_default().clone());
        let result = {
            let _turn = queue.enter(self.waiter.as_deref());
            self.save_policy(context, policy)
        };
        self.harness.state.with(|s| {
            if Arc::strong_count(&queue) == 2 {
                s.enrollments.remove(context);
            }
        });
        result
    }

    fn save_policy(&self, context: &ObjectId, policy: Policy) -> Result<(), String> {
        self.harness.contexts.snapshot(context).map_err(error)?;
        let data = ObjectData {
            bytes: [
                policy.segments as u64,
                policy.bytes as u64,
                policy.cached_prefix as u64,
                policy.period_ns,
            ]
            .into_iter()
            .flat_map(u64::to_le_bytes)
            .collect(),
            references: [&self.owner, context]
                .into_iter()
                .map(|id| Reference {
                    target: id.clone(),
                    kind: ReferenceKind::Ordinary,
                })
                .collect(),
        };
        for rev in self.objects.list("organizer-policy").map_err(error)? {
            let record = self.objects.read(&rev.id, None).map_err(error)?;
            if record.data.references != data.references {
                continue;
            }
            if record.data == data {
                return self.enroll(context, policy, &rev.id);
            }
            self.objects.update(&rev.id, data).map_err(error)?;
            if let Err(cause) = self.enroll(context, policy, &rev.id) {
                self.objects
                    .update(&rev.id, record.data)
                    .map_err(|e| format!("{cause}, restoring previous policy failed: {e:?}"))?;
                return Err(cause);
            }
            return Ok(());
        }
        let id = self
            .objects
            .create("organizer-policy", data)
            .map_err(error)?
            .id;
        if let Err(cause) = self.enroll(context, policy, &id) {
            self.objects
                .delete(&id)
                .map_err(|e| format!("{cause}, removing new policy failed: {e:?}"))?;
            return Err(cause);
        }
        Ok(())
    }

    fn enroll(&self, context: &ObjectId, policy: Policy, record: &ObjectId) -> Result<(), String> {
        // Reuse the policy object's unique number across reboot. The two object types have distinct IDs.
        let id = ObjectId {
            kind: "subscription".into(),
            random: record.random,
        };
        let subscribed = self
            .events
            .subscriptions(&self.owner)
            .iter()
            .any(|s| s.id == id);
        if !subscribed {
            self.events
                .subscribe(Subscription {
                    id: id.clone(),
                    owner: self.owner.clone(),
                    filter: Filter {
                        kind: Some(CONTEXT_GROWTH.into()),
                        scope: ObjectScope::Source(context.clone()),
                        attributes: vec![],
                        semantic: None,
                    },
                    delivery: Delivery::Wake,
                    coalesce: true,
                })
                .map_err(error)?;
        }
        let result = self.enroll_timer(context, policy);
        if let Err(cause) = &result
            && !subscribed
        {
            self.events
                .unsubscribe(&id)
                .map_err(|e| format!("{cause}, removing new subscription failed: {e:?}"))?;
        }
        result
    }

    fn enroll_timer(&self, context: &ObjectId, policy: Policy) -> Result<(), String> {
        let filter = Filter {
            kind: Some(TIMER_EXPIRED.into()),
            scope: ObjectScope::Source(context.clone()),
            attributes: vec![],
            semantic: None,
        };
        let existing = self
            .events
            .subscriptions(&self.owner)
            .iter()
            .any(|s| s.filter == filter && s.delivery == Delivery::Wake);
        let added = if existing {
            None
        } else {
            let id = ObjectId::generate("subscription", self.entropy.as_ref()).map_err(error)?;
            self.events
                .subscribe(Subscription {
                    id: id.clone(),
                    owner: self.owner.clone(),
                    filter,
                    delivery: Delivery::Wake,
                    coalesce: true,
                })
                .map_err(error)?;
            Some(id)
        };
        if let Err(cause) = self.start_watch(context, policy) {
            if let Some(id) = added {
                self.events
                    .unsubscribe(&id)
                    .map_err(|e| format!("{cause}, removing timer subscription failed: {e:?}"))?;
            }
            return Err(cause);
        }
        self.periodic.arm(
            context,
            policy
                .period_ns
                .try_into()
                .expect("validated positive period"),
        );
        Ok(())
    }

    fn start_watch(&self, context: &ObjectId, policy: Policy) -> Result<(), String> {
        let previous = self.harness.state.with(|s| {
            if let Some(w) = s.watches.get_mut(context) {
                Some(core::mem::replace(&mut w.policy, policy))
            } else {
                s.watches.insert(
                    context.clone(),
                    Watch {
                        policy,
                        busy: false,
                        last_review: None,
                        completed: 0,
                        submissions: 0,
                    },
                );
                None
            }
        });
        // A growth wake can run as soon as its subscription is visible. Recheck
        // after publishing the policy to cover a wake consumed before enrollment.
        let check = self
            .harness
            .contexts
            .snapshot(context)
            .map_err(error)
            .and_then(|snap| {
                if snap.segments.len() >= policy.segments || snap.bytes() >= policy.bytes {
                    self.runtime.send(context, &self.owner, None, Value::Unit)?;
                }
                Ok(())
            });
        if check.is_err() {
            self.harness.state.with(|s| {
                if let Some(old) = previous {
                    s.watches.get_mut(context).unwrap().policy = old;
                } else {
                    s.watches.remove(context);
                }
            });
        }
        check
    }
}

// Choose the oldest eligible run after the caller's cache boundary. The open tail
// stays available for new messages; a lone long tail can itself be summarized.
fn select(s: &Snapshot, prefix: usize) -> Option<Range<usize>> {
    let tail = s.segments.len().checked_sub(1)?;
    let start =
        (prefix.min(tail)..tail).find(|&i| !s.segments[i].protected && s.segments[i].bytes > 0);
    if let Some(first) = start {
        let end = (first + 1..tail)
            .find(|&i| s.segments[i].protected)
            .unwrap_or(tail);
        return Some(first..end);
    }
    (!s.segments[tail].protected && s.segments[tail].bytes > 0).then_some(tail..tail + 1)
}

impl Organizer {
    fn begin(
        &self,
        input: &Input,
        target: &ObjectId,
        policy: Policy,
        periodic: bool,
        previous: Option<Review>,
    ) -> Result<Option<Work>, String> {
        let before = self.contexts.snapshot(target).map_err(error)?;
        let previous = previous.filter(|p| p.cached_prefix == policy.cached_prefix);
        if previous.is_some_and(|p| p.version == before.version) {
            return Ok(None);
        }
        if !periodic && before.segments.len() < policy.segments && before.bytes() < policy.bytes {
            return Ok(None);
        }
        let Some(range) = select(&before, policy.cached_prefix) else {
            return Ok(None);
        };
        let mut prompt = String::new();
        for i in range.clone() {
            let body = match &before.segments[i].segment {
                Segment::Sealed { hash, .. } => self.contexts.resolve(*hash).map_err(error)?,
                Segment::Open(body) => body.clone(),
            };
            writeln!(prompt, "Segment {i} ({:?})", body.kind).unwrap();
            for part in body.parts {
                match part {
                    Part::Text(t) => {
                        writeln!(prompt, "{t}").unwrap();
                    }
                    Part::Bytes(b) => match core::str::from_utf8(&b) {
                        Ok(t) => {
                            writeln!(prompt, "{t}").unwrap();
                        }
                        Err(_) => {
                            writeln!(prompt, "{b:02x?}").unwrap();
                        }
                    },
                    Part::Object(_) => return Err("protected range".into()),
                }
            }
        }
        // An unrelated tail edit can advance the revision while leaving the
        // eligible interval identical. Remember only a digest of the model input.
        let review = Review {
            version: before.version,
            cached_prefix: policy.cached_prefix,
            input: ContentHash::of(prompt.as_bytes()),
        };
        if previous.is_some_and(|p| p.input == review.input) {
            return Ok(None);
        }
        let started = self.trace.now_ns();
        let job = self.model.clone().submit(&input.caller,
            "Summarize the supplied history concisely. Preserve names, identifiers, numerical results, decisions, constraints and unresolved questions. Return only the summary.",
            prompt, 10_000_000_000)?;
        Ok(Some(Work {
            job,
            target: target.clone(),
            before,
            range,
            started,
            review,
        }))
    }

    fn finish(&self, input: &Input, w: &Work, summary: String) -> Result<Review, String> {
        let old_bytes: usize = w.before.segments[w.range.clone()]
            .iter()
            .map(|s| s.bytes)
            .sum();
        let size = summary.len();
        if summary.trim().is_empty() || size >= old_bytes {
            return Ok(w.review);
        }
        let replacement = OpenSegment {
            kind: SegmentKind::Model,
            parts: vec![Part::Text(summary)],
        };
        match self.contexts.compress_at_version(
            &w.target,
            w.before.version,
            w.range.start,
            w.range.len(),
            replacement,
        ) {
            Ok(()) => {}
            Err(ObjectError::Conflict) => return Ok(w.review), // periodic recheck uses the latest manifest
            Err(e) => return Err(error(e)),
        }
        let n = w.before.segments.len();
        let bytes = w.before.bytes();
        for (kind, value) in [
            ("organizer.segments.before", n as u64),
            ("organizer.segments.after", (n - w.range.len() + 1) as u64),
            ("organizer.bytes.before", bytes as u64),
            ("organizer.bytes.after", (bytes - old_bytes + size) as u64),
            (
                "organizer.elapsed_ns",
                self.trace.now_ns().saturating_sub(w.started),
            ),
        ] {
            self.trace.record(kind, &input.caller, &w.target, value);
        }
        // The conditional edit committed the next revision. Growth racing the
        // reply has a later revision and is eligible for the following review.
        Ok(Review {
            version: w.before.version + 1,
            ..w.review
        })
    }
}

impl Harness for Organizer {
    fn step(&self, input: Input) -> Result<Step, String> {
        let activity = &input.caller.activity;
        let pending = self.state.with(|s| s.work.remove(activity));
        let work = if let Some(mut w) = pending {
            match w.job.poll() {
                Ok(None) => Some(w),
                result => {
                    let applied = match result {
                        Ok(Some(text)) => self.finish(&input, &w, text).map(Some),
                        _ => Ok(None),
                    };
                    self.state.with(|s| {
                        if let Some(watch) = s.watches.get_mut(&w.target) {
                            watch.busy = false;
                            watch.completed += 1;
                            if let Ok(Some(review)) = applied.as_ref() {
                                watch.last_review = Some(*review);
                            }
                        }
                    });
                    applied?;
                    None
                }
            }
        } else {
            let event = input.events.first().ok_or("missing organizer event")?;
            let target = event.source.clone();
            let periodic = event.kind == TIMER_EXPIRED;
            let policy = self.state.with(|s| {
                let watch = s.watches.get_mut(&target)?;
                if watch.busy {
                    return None;
                }
                watch.busy = true;
                Some((watch.policy, watch.last_review))
            });
            let Some((policy, previous)) = policy else {
                return Ok(step(Continuation::Finished));
            };
            match self.begin(&input, &target, policy, periodic, previous) {
                Ok(Some(w)) => {
                    self.state
                        .with(|s| s.watches.get_mut(&target).unwrap().submissions += 1);
                    Some(w)
                }
                _ => {
                    self.state.with(|s| {
                        if let Some(watch) = s.watches.get_mut(&target) {
                            watch.busy = false;
                            watch.completed += 1;
                        }
                    });
                    None
                }
            }
        };
        if let Some(w) = work {
            let wait = w.job.wait();
            self.state.with(|s| s.work.insert(activity.clone(), w));
            Ok(wait)
        } else {
            Ok(step(Continuation::Finished))
        }
    }
}

pub fn install(r: &mut Registry) {
    let services = r.require::<SystemServices>();
    if let Some(model) = services.model(r.get(), "mock") {
        let harness = Arc::new(Organizer {
            contexts: Arc::clone(r.require()),
            model,
            trace: services.trace.clone(),
            state: services.state(State::default()),
        });
        let owner = services
            .host
            .mount("system.organizer", harness.clone())
            .expect("mount context organizer");
        let service = Arc::new(Organization {
            events: Arc::clone(r.require()),
            periodic: Arc::clone(r.require()),
            entropy: Arc::clone(r.require()),
            objects: Arc::clone(r.require()),
            waiter: r.get::<Arc<dyn CompletionWait>>().cloned(),
            owner,
            runtime: Arc::clone(r.require()),
            harness,
        });
        r.provide(service);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iface_context::SegmentInfo;
    use iface_object::ContentHash;

    #[test]
    fn interval_ends_at_protected_segment_and_preserves_cache_boundary() {
        let row = |protected| SegmentInfo {
            segment: Segment::Sealed {
                kind: SegmentKind::Model,
                hash: ContentHash([0; 32]),
            },
            bytes: 5,
            protected,
        };
        let mut snapshot = Snapshot {
            version: 1,
            segments: vec![row(false), row(false), row(false), row(true), row(false)],
        };
        assert_eq!(select(&snapshot, 1), Some(1..3));
        assert_eq!(select(&snapshot, 4), Some(4..5));
        snapshot.segments.last_mut().unwrap().protected = true;
        assert_eq!(select(&snapshot, 4), None);
    }
}
