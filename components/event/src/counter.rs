use alloc::boxed::Box;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[repr(align(64))]
struct Count(AtomicU64);
pub(super) struct Counter {
    observed: AtomicBool,
    trace: Option<Arc<super::EventTrace>>,
    counts: Counts,
    drop_cleanup: Option<alloc::boxed::Box<dyn Fn() + Send + Sync>>,
}

enum Counts {
    Partitioned(Box<[Count; iface_event::WAKE_PARTITIONS]>),
    // Source counters are numerous; an atomic retains exact totals without a cache-line array.
    Source(AtomicU64),
}

impl Counts {
    fn add(&self, cpu: usize, n: u64) {
        match self {
            Self::Partitioned(counts) => {
                counts[cpu % counts.len()].0.fetch_add(n, Ordering::Relaxed)
            }
            Self::Source(count) => count.fetch_add(n, Ordering::Relaxed),
        };
    }

    fn total(&self) -> u64 {
        match self {
            Self::Partitioned(counts) => counts
                .iter()
                .map(|count| count.0.load(Ordering::Relaxed))
                .sum(),
            Self::Source(count) => count.load(Ordering::Relaxed),
        }
    }
}

impl Counter {
    pub fn new(observed: bool, trace: Option<Arc<super::EventTrace>>) -> Self {
        Self {
            observed: AtomicBool::new(observed),
            trace,
            counts: Counts::Partitioned(Box::new(
                [const { Count(AtomicU64::new(0)) }; iface_event::WAKE_PARTITIONS],
            )),
            drop_cleanup: None,
        }
    }

    pub fn new_source(
        observed: bool,
        trace: Option<Arc<super::EventTrace>>,
        drop_cleanup: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            observed: AtomicBool::new(observed),
            trace,
            counts: Counts::Source(AtomicU64::new(0)),
            drop_cleanup: Some(alloc::boxed::Box::new(drop_cleanup)),
        }
    }

    pub fn update(&self, observed: bool) {
        if self.observed.load(Ordering::Relaxed) != observed {
            self.observed.store(observed, Ordering::Release);
        }
    }
    pub fn total(&self) -> u64 {
        self.counts.total()
    }
}
impl Drop for Counter {
    fn drop(&mut self) {
        if let Some(cleanup) = self.drop_cleanup.take() {
            cleanup();
        }
    }
}

impl Counter {
    fn count_at(&self, current: Option<u32>, n: usize) -> bool {
        if self.observed.load(Ordering::Acquire) {
            return false;
        }
        if n == 0 {
            return true;
        }
        let mut cpu = 0;
        if let Some(trace) = &self.trace {
            if matches!(self.counts, Counts::Partitioned(_)) {
                cpu = current.unwrap_or_else(|| (trace.current_cpu)()) as usize;
            }
        }
        self.counts.add(cpu, n as u64);
        true
    }
}

impl iface_event::UnobservedPublications for Counter {
    fn is_unobserved(&self) -> bool {
        !self.observed.load(Ordering::Acquire)
    }

    fn count_activity_notices_on(&self, cpu: u32, n: usize) -> bool {
        self.count_at(Some(cpu), n)
    }
    fn traces_activity_events(&self) -> bool {
        self.trace.as_ref().is_some_and(|t| t.sink.enabled())
    }

    fn trace_activity_event(
        &self,
        number: u128,
        activity: &iface_object::ObjectId,
        cause: Option<&iface_object::ObjectId>,
    ) {
        if let Some(t) = self.trace.as_ref().filter(|t| t.sink.enabled()) {
            t.sink.record_fixed(iface_measure::FixedRecord {
                time_ns: t.clock.now_ns(),
                cpu: (t.current_cpu)(),
                kind: "event.produced",
                object: Some(iface_measure::TraceId {
                    kind: "event",
                    random: number,
                }),
                activity: Some(iface_measure::TraceId::from_object(activity)),
                cause: cause.map(iface_measure::TraceId::from_object),
                value: 0,
            });
        }
    }
    fn count_object_event(
        &self,
        source: &iface_object::ObjectId,
        number: &mut dyn FnMut() -> u128,
    ) -> bool {
        if !self.count_at(None, 1) {
            return false;
        }
        if let Some(trace) = self.trace.as_ref().filter(|t| t.sink.enabled()) {
            let random = number();
            trace.sink.record_fixed(iface_measure::FixedRecord {
                time_ns: trace.clock.now_ns(),
                cpu: (trace.current_cpu)(),
                kind: "event.produced",
                object: Some(iface_measure::TraceId {
                    kind: "event",
                    random,
                }),
                activity: (source.kind == "activity")
                    .then(|| iface_measure::TraceId::from_object(source)),
                cause: None,
                value: 0,
            });
        }
        true
    }
    fn count_events(
        &self,
        count: usize,
        activity: &iface_object::ObjectId,
        events: &mut dyn Iterator<Item = u128>,
    ) -> bool {
        if !self.count_at(None, count) {
            return false;
        }
        if let Some(trace) = self.trace.as_ref().filter(|t| t.sink.enabled()) {
            let activity = Some(iface_measure::TraceId::from_object(activity));
            for random in events.take(count) {
                trace.sink.record_fixed(iface_measure::FixedRecord {
                    time_ns: trace.clock.now_ns(),
                    cpu: (trace.current_cpu)(),
                    kind: "event.produced",
                    object: Some(iface_measure::TraceId {
                        kind: "event",
                        random,
                    }),
                    activity,
                    cause: activity,
                    value: 0,
                });
            }
        }
        true
    }
}
