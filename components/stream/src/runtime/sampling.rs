//! Scalar transfer sampling. The driver borrows one CPU's preallocated storage
//! exclusively. Rich diagnostic records are constructed only for their own sink.
use super::*;
use core::cell::Cell;
use iface_measure::{AllocationCounter, FixedRecord, Record, TraceId, sampler_locks};

pub(super) fn record_diagnostic(
    sink: &dyn Measurements,
    time_ns: u64,
    cpu: u32,
    kind: &'static str,
    object: Option<&ObjectId>,
    activity: Option<&ObjectId>,
    value: u64,
) {
    let fixed_object = object.and_then(TraceId::registered);
    let fixed_activity = activity.and_then(TraceId::registered);
    // Keep unregistered external identities intact without interning a
    // name while recording. Provider and activity kinds are registered.
    if (object.is_some() && fixed_object.is_none())
        || (activity.is_some() && fixed_activity.is_none())
    {
        sink.record(Record {
            time_ns,
            cpu,
            kind,
            object: object.cloned(),
            activity: activity.cloned(),
            cause: None,
            value,
        });
    } else {
        sink.record_fixed(FixedRecord {
            time_ns,
            cpu,
            kind,
            object: fixed_object,
            activity: fixed_activity,
            cause: None,
            value,
        });
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SamplingMode {
    Off,
    Timed,
    MissingClock,
}

#[derive(Default, Clone, Copy, Debug)]
pub struct SamplingCost {
    pub allocations: u64,
    pub locks: u64,
}

pub struct SamplingAudit<'a> {
    cpu: u32,
    allocator: &'a AllocationCounter,
    lock_base: u64,
    spent: Cell<u64>,
    start: Cell<Option<u64>>,
}

impl<'a> SamplingAudit<'a> {
    pub fn new(cpu: u32, allocator: &'a AllocationCounter) -> Self {
        Self {
            cpu,
            allocator,
            lock_base: sampler_locks::count(cpu),
            spent: Cell::new(0),
            start: Cell::new(None),
        }
    }

    pub(super) fn allocations(&self) -> u64 {
        self.allocator.read().allocations
    }

    pub fn cpu(&self) -> u32 {
        self.cpu
    }

    /// Allocation windows cover calibration and all sample
    /// replay. Native entries keep separate gross counts for comparison with the
    /// same plain entry. Lock windows also span plan lookup and page admission.
    pub fn cost(&self) -> SamplingCost {
        let ongoing = self
            .start
            .get()
            .map_or(0, |s| self.allocator.read().allocations - s);
        SamplingCost {
            allocations: self.spent.get() + ongoing,
            locks: sampler_locks::count(self.cpu) - self.lock_base,
        }
    }

    pub(super) fn driver(&self) -> sampler_locks::Window {
        sampler_locks::Window::open(self.cpu)
    }

    pub(super) fn enter(&self) -> AuditSection<'_> {
        debug_assert!(self.start.get().is_none());
        let window = sampler_locks::Window::open(self.cpu);
        self.start.set(Some(self.allocator.read().allocations));
        AuditSection {
            audit: self,
            _window: window,
        }
    }
}

pub(super) struct AuditSection<'a> {
    audit: &'a SamplingAudit<'a>,
    _window: sampler_locks::Window,
}

impl Drop for AuditSection<'_> {
    fn drop(&mut self) {
        self.audit.spent.set(self.audit.cost().allocations);
        self.audit.start.set(None);
    }
}

#[derive(Clone, Copy)]
pub struct PathSample {
    pub word: bool,
    pub native: bool,
    pub region: bool,
    pub ns: Option<u64>,
    pub lost: u64,
    pub cost: SamplingCost,
}

/// Heap activity over one complete native entry, including ordinary page-view construction.
/// The same immutable plan and region shape can be matched across clock modes.
#[derive(Clone, Copy)]
pub struct NativeEntryCost {
    pub fragment: ContentHash,
    pub blocks: usize,
    pub regions: usize,
    pub bytes: usize,
    pub allocations: u64,
    pub after_paths: usize,
}

pub struct TransferProfile {
    pub(super) cpu: u32,
    pub(super) mode: SamplingMode,
    paths: Vec<PathSample>,
    native_entries: Vec<NativeEntryCost>,
    metrics: Vec<(&'static str, u64, u64)>,
    lost_stamps: u64,
    dropped: u64,
}

impl TransferProfile {
    pub fn new(cpu: u32, mode: SamplingMode, transfers: usize, metrics: usize) -> Self {
        Self {
            cpu,
            mode,
            paths: Vec::with_capacity(transfers),
            native_entries: Vec::with_capacity(transfers.saturating_add(8)),
            metrics: Vec::with_capacity(metrics),
            lost_stamps: 0,
            dropped: 0,
        }
    }

    pub fn paths(&self) -> &[PathSample] {
        &self.paths
    }
    pub fn native_entries(&self) -> &[NativeEntryCost] {
        &self.native_entries
    }

    pub(super) fn native_entry(
        &mut self,
        fragment: ContentHash,
        blocks: usize,
        regions: &[crate::direct::RegionPages],
        allocations: u64,
    ) {
        if self.native_entries.len() == self.native_entries.capacity() {
            self.dropped += 1;
            return;
        }
        self.native_entries.push(NativeEntryCost {
            fragment,
            blocks,
            regions: regions.len(),
            bytes: regions.iter().map(|r| r.len()).sum(),
            allocations,
            after_paths: self.paths.len(),
        });
    }

    pub fn metrics(&self) -> &[(&'static str, u64, u64)] {
        &self.metrics
    }
    pub fn lost_stamps(&self) -> u64 {
        self.lost_stamps
    }
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    fn metric(&mut self, kind: &'static str, stamp: Option<u64>, value: u64) {
        if self.mode == SamplingMode::Off {
            return;
        }
        if let Some(stamp) = stamp {
            if self.metrics.len() < self.metrics.capacity() {
                self.metrics.push((kind, stamp, value));
            } else {
                self.dropped += 1;
            }
        } else {
            self.lost_stamps += 1;
        }
    }
}

#[derive(Default)]
pub(super) struct TransferObserver<'a> {
    pub callback: Option<&'a mut dyn FnMut(TransferSample<'_>)>,
    pub profile: Option<&'a mut TransferProfile>,
    pub audit: Option<&'a SamplingAudit<'a>>,
}

impl TransferObserver<'_> {
    pub fn active(&self) -> bool {
        self.profile.is_some() || self.callback.is_some()
    }

    pub fn collecting(&self, diagnostics: bool) -> bool {
        self.profile
            .as_ref()
            .map_or(diagnostics, |p| p.mode != SamplingMode::Off)
    }

    fn wants_stamps(&self, diagnostics: bool) -> bool {
        self.profile
            .as_ref()
            .map_or(diagnostics || self.callback.is_some(), |p| {
                p.mode != SamplingMode::Off
            })
    }

    fn clock_available(&self) -> bool {
        self.profile
            .as_ref()
            .is_none_or(|p| p.mode != SamplingMode::MissingClock)
    }

    pub fn calibration(
        &self,
        clock: &dyn Clock,
        diagnostics: bool,
    ) -> Option<iface_platform::TscClock> {
        self.wants_stamps(diagnostics)
            .then(|| clock.tsc_parameters())
            .flatten()
            .filter(|_| self.clock_available())
    }

    fn stamp(&self, clock: &dyn Clock, diagnostics: bool) -> Option<u64> {
        (self.wants_stamps(diagnostics) && self.clock_available())
            .then(|| clock.now_ns())
            .filter(|s| *s != 0)
    }

    pub fn start(&self, clock: &dyn Clock, diagnostics: bool) -> Option<u64> {
        let _sampling = self.audit.map(SamplingAudit::enter);
        self.stamp(clock, diagnostics)
    }

    pub fn instant<L: Locked<StreamState> + Send + Sync>(
        &mut self,
        stream: &StreamRuntime<L>,
        kind: &'static str,
        cpu: u32,
        object: &ObjectId,
        activity: &ObjectId,
        value: u64,
    ) {
        let _sampling = self.audit.map(SamplingAudit::enter);
        if self.collecting(stream.services.measurements.enabled()) {
            let stamp = self.stamp(stream.services.clock.as_ref(), true);
            self.metric(stream, stamp, kind, cpu, object, activity, value);
        }
    }

    pub fn transfer(&mut self, sample: TransferSample, region: bool) {
        if let Some(p) = self.profile.as_mut() {
            if p.mode != SamplingMode::Off && sample.ns.is_none() {
                p.lost_stamps += 1;
            }
            if p.paths.len() < p.paths.capacity() {
                p.paths.push(PathSample {
                    word: sample.interface.is_some(),
                    native: sample.native,
                    region,
                    ns: sample.ns,
                    lost: p.lost_stamps,
                    cost: self
                        .audit
                        .map_or_else(Default::default, SamplingAudit::cost),
                });
            } else {
                p.dropped += 1;
            }
        }
        if let Some(record) = self.callback.as_mut() {
            record(sample);
        }
    }

    pub fn metric<L: Locked<StreamState> + Send + Sync>(
        &mut self,
        stream: &StreamRuntime<L>,
        stamp: Option<u64>,
        kind: &'static str,
        cpu: u32,
        object: &ObjectId,
        activity: &ObjectId,
        value: u64,
    ) {
        if let Some(p) = self.profile.as_mut() {
            p.metric(kind, stamp, value);
        } else if let Some(ns) = stamp {
            stream.measure_at(ns, kind, cpu, Some(object), Some(activity), value);
        }
    }

    pub fn kernel_call<L: Locked<StreamState> + Send + Sync>(
        &mut self,
        stream: &StreamRuntime<L>,
        end: Option<u64>,
        elapsed: Option<u64>,
        cpu: u32,
        caller: &CallContext,
        name: &str,
    ) {
        if let Some(p) = self.profile.as_mut() {
            p.metric(
                "kernel.call",
                end.filter(|_| elapsed.is_some()),
                elapsed.unwrap_or_default(),
            );
        } else if let (Some(end), Some(ns)) = (end, elapsed) {
            stream.measure_at(
                end,
                iface_measure::names::register(&format!("kernel.call.{name}")),
                cpu,
                Some(&caller.agent),
                Some(&caller.activity),
                ns,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_records_preserve_registered_external_and_absent_ids() {
        use std::sync::Mutex;

        #[derive(Default)]
        struct Sink(Mutex<Vec<(bool, Record)>>);

        impl Measurements for Sink {
            fn enable(&self, _: bool) {}
            fn record(&self, row: Record) {
                self.0.lock().unwrap().push((false, row));
            }
            fn record_fixed(&self, row: FixedRecord) {
                self.0.lock().unwrap().push((true, row.into()));
            }
            fn drain(&self, _: u32, _: usize) -> iface_measure::Batch {
                unreachable!()
            }
        }

        let sink = Sink::default();
        let agent = ObjectId { kind: "agent".into(), random: 7 };
        let activity = ObjectId { kind: "activity".into(), random: 9 };
        let external = ObjectId { kind: "unregistered-stream-test-id".into(), random: 7 };
        for (object, caller, fixed) in [
            (Some(&agent), Some(&activity), true),
            (Some(&external), Some(&activity), false),
            (Some(&agent), Some(&external), false),
            (None, Some(&activity), true),
            (None, None, true),
        ] {
            record_diagnostic(&sink, 17, 3, "stream.boundary", object, caller, 5);
            let (used_fixed, row) = sink.0.lock().unwrap().pop().unwrap();
            assert_eq!(used_fixed, fixed);
            assert_eq!(row, Record {
                time_ns: 17, cpu: 3, kind: "stream.boundary", object: object.cloned(),
                activity: caller.cloned(), cause: None, value: 5,
            });
        }
        assert!(TraceId::registered(&external).is_none());
    }

    #[test]
    fn audit_catches_provider_locks_throughout_driver_and_heap_in_every_sampling_section() {
        let heap = AllocationCounter::new();
        let cpu = 30;
        let audit = SamplingAudit::new(cpu, &heap);
        sampler_locks::acquiring(cpu);
        let _driver = audit.driver();
        sampler_locks::acquiring(cpu);
        for _ in 0..3 {
            let _section = audit.enter();
            heap.record_allocation();
            sampler_locks::acquiring(cpu);
        }
        assert_eq!(audit.cost().allocations, 3);
        assert_eq!(audit.cost().locks, 4);
    }

    #[test]
    fn bounded_metrics_keep_missing_timestamps_and_overflow_distinct() {
        let mut profile = TransferProfile::new(0, SamplingMode::Timed, 1, 1);
        profile.metric("edge", None, 7);
        profile.metric("edge", Some(41), 8);
        profile.metric("edge", Some(42), 9);
        assert_eq!(profile.metrics(), &[("edge", 41, 8)]);
        assert_eq!(profile.lost_stamps(), 1);
        assert_eq!(profile.dropped(), 1);
    }
}
