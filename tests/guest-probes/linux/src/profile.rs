//! Reconstruct additive per-carrier service costs from named timing intervals.
use super::*;
use agent_base::timing::{self, Sample};
use alloc::collections::BTreeSet;
use core::cmp::Reverse;
use iface_measure::linux::{DISPATCH, OUTER_SCOPE, PIPE_WAIT, ServiceClock, ServiceIntervals};
use serde::Serialize;

pub(super) fn clock(s: &Services) -> ServiceClock {
    ServiceClock { now: timing::now, emit: timing::at, cpu: s.cpu }
}

pub(super) struct Capture(ServiceIntervals);
impl Capture {
    pub(super) fn start() -> Self {
        timing::start(1 << 19);
        Self(ServiceIntervals::subscribe())
    }
    pub(super) fn finish(self, wall: u64) -> Json {
        drop(self.0);
        let (events, lost) = timing::finish();
        assert_eq!(lost, 0, "Linux service timing capture overflow");
        report(events, wall)
    }
}
#[derive(Default, Serialize)]
struct Metric { count: u64, inclusive_ns: u64, exclusive_ns: u64 }
struct Span {
    name: &'static str,
    begin: u64,
    end: u64,
    enter: u64,
    leave: u64,
    children_ns: u64,
}
fn report(events: Vec<Sample>, wall: u64) -> Json {
    let mut pending: BTreeMap<u64, Vec<(&str, u64, u64)>> = BTreeMap::new();
    let mut lanes: BTreeMap<u64, Vec<Span>> = BTreeMap::new();
    let mut carriers = BTreeSet::new();
    let (mut last_cpu, mut pipe) = (BTreeMap::new(), BTreeMap::new());
    let (mut migrations, mut resumes, mut pipe_ns, mut max_runners) = (0u64, 0u64, 0u64, 0u64);
    for event in events {
        match event.name {
            OUTER_SCOPE => {
                let (name, begin, end) = pending.get_mut(&event.b).and_then(|p| p.pop()).expect("missing service interval");
                assert!(event.a <= begin && end <= event.ns);
                lanes.entry(event.b).or_default().push(Span {
                    name, begin, end, enter: event.a, leave: event.ns, children_ns: 0,
                });
            }
            DISPATCH => {
                carriers.insert(event.b);
                if last_cpu.insert(event.a, event.b).is_some_and(|previous| previous != event.b) { migrations += 1; }
                if let Some(start) = pipe.remove(&event.a) { pipe_ns += event.ns - start; resumes += 1; }
            }
            PIPE_WAIT => { pipe.insert(event.a, event.ns); }
            "domain.enter" => max_runners = max_runners.max(event.b),
            name if name.starts_with("linux.profile.phase.") || name.starts_with("linux.profile.syscall.") => {
                pending.entry(event.b).or_default().push((name, event.a, event.ns));
            }
            _ => (),
        }
    }
    assert!(pending.values().all(Vec::is_empty));
    let (mut phases, mut syscalls): (BTreeMap<&str, Metric>, BTreeMap<&str, Metric>) = Default::default();
    let (mut overhead, mut service) = (0u64, 0u64);
    let mut outer = Vec::new();
    for lane in lanes.values_mut() {
        lane.sort_by_key(|s| (s.enter, Reverse(s.leave)));
        let mut parents: Vec<usize> = Vec::new();
        for i in 0..lane.len() {
            let s = &lane[i];
            let (start, stop) = (s.enter, s.leave);
            while parents.last().is_some_and(|&p| lane[p].leave <= start) { parents.pop(); }
            if let Some(&p) = parents.last() {
                assert!(stop <= lane[p].leave, "overlapping scopes on one carrier");
                lane[p].children_ns += stop-start;
            } else {
                outer.push((start, stop));
            }
            parents.push(i);
        }
        for s in lane.drain(..) {
            let inclusive = s.end-s.begin;
            let exclusive = inclusive.saturating_sub(s.children_ns);
            let metric = if let Some(name) = s.name.strip_prefix("linux.profile.phase.") {
                phases.entry(name).or_default()
            } else {
                syscalls.entry(s.name.strip_prefix("linux.profile.syscall.").unwrap()).or_default()
            };
            metric.count += 1;
            metric.inclusive_ns += inclusive;
            metric.exclusive_ns += exclusive;
            service += exclusive;
            overhead += (s.begin-s.enter) + (s.leave-s.end);
        }
    }
    outer.sort_unstable();
    let (mut covered, mut overlap) = (0u64, 0u64);
    for (start, end) in outer {
        overlap += end.min(covered).saturating_sub(start);
        covered = covered.max(end);
    }
    json!({"phases":phases,"syscalls":syscalls,"instrumentation_ns":overhead,"parallel_overlap_ns":overlap,
        "residual_ns":i128::from(wall)+i128::from(overlap)-i128::from(service)-i128::from(overhead),
        "cpus":carriers,"migrations":migrations,"pipe_resumes":resumes,"pipe_off_cpu_ns":pipe_ns,
        "storage":{"max_mm_runners":max_runners}})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_work_and_clock_cost_partition_a_carrier_interval() {
        let event = |ns, name, a| Sample {ns, name, a, b:0};
        let result = report(vec![
            event(15, "linux.profile.phase.inner", 11), event(16, OUTER_SCOPE, 10),
            event(22, "linux.profile.phase.outer", 6), event(23, OUTER_SCOPE, 5),
        ], 20);
        assert_eq!(result["phases"]["outer"]["inclusive_ns"], 16);
        assert_eq!(result["phases"]["outer"]["exclusive_ns"], 10);
        assert_eq!(result["phases"]["inner"]["exclusive_ns"], 4);
        assert_eq!(result["instrumentation_ns"], 4);
        assert_eq!(result["residual_ns"], 2);
    }
}
