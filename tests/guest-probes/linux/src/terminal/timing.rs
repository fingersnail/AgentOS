//! Each lane drains the scheduler's stamped ready and binding waits. Executor
//! spans include children. Union overlapping spans before charging wall latency.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    Stream,
    Linux,
    Missing,
    Ready,
}

#[derive(Clone, Copy)]
struct Span {
    start: u64,
    end: u64,
    phase: Phase,
}

#[derive(Default)]
pub(super) struct Lane {
    activities: BTreeMap<u128, u128>,
    claims: Vec<(ObjectId, u64)>,
    attribution: BTreeMap<(ObjectId, u64), (u128, Option<Phase>)>,
    departures: Vec<(u128, u64, u64)>,
    spans: BTreeMap<u128, Vec<Span>>,
    syscalls: BTreeMap<String, u64>,
    headers: BTreeMap<u128, (u64, u64)>,
    lost: u64,
    dispatched: u64,
}

impl Lane {
    fn attribute(&mut self, id: ObjectId, start: u64, kind: &str, environment: ObjectId) {
        let phase = match kind {
            "stream" => Some(Phase::Stream),
            "linux" => Some(Phase::Linux),
            "system" => None,
            _ => panic!("unknown claim category {kind} for {id:?} at {start}"),
        };
        let slot = self.attribution.entry((id, start));
        match slot {
            alloc::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert((environment.random, phase));
            }
            alloc::collections::btree_map::Entry::Occupied(entry) => {
                panic!("duplicate claim attribution for {:?}", entry.key());
            }
        }
    }

    pub(super) fn report_activity(&self, scene: &Scene<'_>, cpu: u32) {
        for (activity, spans) in &self.spans {
            if spans.iter().any(|s| s.phase != Phase::Missing) {
                let times = |phase| {
                    spans
                        .iter()
                        .filter(|s| s.phase == phase)
                        .map(|s| [s.start, s.end])
                        .collect::<Vec<_>>()
                };
                let record = json!({"cpu":cpu, "activity":format!("{activity:x}"),
                    "ready":times(Phase::Ready), "linux":times(Phase::Linux), "stream":times(Phase::Stream)});
                scene.line(&format!("cpu-activity {record}"));
            }
        }
    }

    pub(super) fn drain(&mut self, measure: &dyn Measurements, cpu: u32) {
        loop {
            let batch = measure.drain(cpu, 256);
            self.lost += batch.lost;
            let n = batch.records.len();
            for r in batch.records {
                if let Some(kind) = r.kind.strip_prefix("activity.claim.") {
                    self.attribute(
                        r.activity.expect("claim without activity ID"),
                        r.time_ns,
                        kind,
                        r.object.expect("claim without environment"),
                    );
                    continue;
                }
                if r.kind == "linux.exec.pack_header.ns" {
                    let h = self.headers.entry(r.object.unwrap().random).or_default();
                    h.0 += 1;
                    h.1 += r.value;
                    continue;
                }
                if let Some(name) = r
                    .kind
                    .strip_prefix("linux.syscall.")
                    .and_then(|s| s.strip_suffix(".ns"))
                {
                    *self.syscalls.entry(name.into()).or_default() += r.value;
                    continue;
                }
                let phase = match r.kind {
                    "activity.state.running" => {
                        self.claims
                            .push((r.activity.as_ref().unwrap().clone(), r.time_ns));
                        Phase::Ready
                    }
                    "activity.wait.binding" => Phase::Missing,
                    "activity.state.waiting"
                    | "activity.state.ready"
                    | "activity.state.completed"
                    | "activity.state.failed"
                    | "activity.state.cancelled" => {
                        let id = r.activity.unwrap().random;
                        self.departures
                            .push((id, r.time_ns.saturating_sub(r.value), r.time_ns));
                        continue;
                    }
                    _ => continue,
                };
                self.spans
                    .entry(r.activity.unwrap().random)
                    .or_default()
                    .push(Span {
                        start: r.time_ns.saturating_sub(r.value),
                        end: r.time_ns,
                        phase,
                    });
            }
            if n < 256 {
                break;
            }
        }
    }
}

pub(super) fn drain(lanes: &mut [Lane], measure: &dyn Measurements) {
    for (cpu, lane) in lanes.iter_mut().enumerate() {
        lane.drain(measure, cpu as u32);
    }
}

/// State changes can be published on a different CPU from the running claim.
/// The previous state's entry timestamp identifies exactly which claim ended.
/// The scheduler records the owner on the claiming CPU with that same timestamp.
pub(super) fn resolve_runs(lanes: &mut [Lane]) {
    let mut ends = BTreeMap::new();
    for lane in &mut *lanes {
        for (id, start, end) in lane.departures.drain(..) {
            let previous = ends.entry((id, start)).or_insert(end);
            *previous = (*previous).max(end);
        }
    }
    for (cpu, lane) in lanes.iter_mut().enumerate() {
        for key in lane.claims.drain(..) {
            let (env, phase) = lane
                .attribution
                .remove(&key)
                .unwrap_or_else(|| panic!("missing claim attribution on CPU {cpu} for {key:?}"));
            let (id, start) = key;
            if let Some(phase) = phase {
                let end = ends
                    .remove(&(id.random, start))
                    .expect("missing departure from running");
                lane.dispatched += 1;
                lane.activities.insert(id.random, env);
                lane.spans
                    .entry(id.random)
                    .or_default()
                    .push(Span { start, end, phase });
            }
        }
        if let Some((key, _)) = lane.attribution.first_key_value() {
            panic!("attribution without a running claim on CPU {cpu} for {key:?}");
        }
    }
}

pub(super) struct Timing {
    spans: BTreeMap<u128, Vec<Span>>,
    headers: BTreeMap<u128, (u64, u64)>,
    pub(super) syscalls: BTreeMap<String, u64>,
    pub(super) dispatches: Vec<u64>,
}

impl Timing {
    pub(super) fn merge(lanes: Vec<Lane>) -> Self {
        let mut activities = BTreeMap::new();
        let mut result = Self {
            spans: BTreeMap::new(),
            headers: BTreeMap::new(),
            syscalls: BTreeMap::new(),
            dispatches: Vec::new(),
        };
        for lane in &lanes {
            assert_eq!(lane.lost, 0, "incomplete scheduling measurements");
            activities.extend(lane.activities.iter().map(|(&id, &env)| (id, env)));
        }
        for lane in lanes {
            result.dispatches.push(lane.dispatched);
            for (id, spans) in lane.spans {
                if let Some(&env) = activities.get(&id) {
                    result.spans.entry(env).or_default().extend(spans);
                }
            }
            for (env, (count, ns)) in lane.headers {
                let total = result.headers.entry(env).or_default();
                total.0 += count;
                total.1 += ns;
            }
            for (name, ns) in lane.syscalls {
                *result.syscalls.entry(name).or_default() += ns;
            }
        }
        result
    }

    pub(super) fn breakdown(&mut self, j: &Job, begin: u64) -> Json {
        let spans = self
            .spans
            .remove(&j.env.random)
            .expect("task had no dispatches");
        let (count, read_ns) = self.headers.remove(&j.env.random).unwrap_or_default();
        // Pre-launch setup is accounted independently. The scheduler's initial
        // ready transition can occur inside start(), so clip it at launch return.
        let (wall, total) = partition(&spans, j.launched, j.completed);
        let launch = j.launched - j.bound;
        let stream_launch = if j.recipe.scanner.is_empty() {
            0
        } else {
            launch
        };
        json!({"admission_ns":j.submitted-begin,"bind_ns":j.bound-j.submitted,
            "stream_ns":wall[0]+stream_launch,"linux_ns":wall[1]+launch-stream_launch,
            "missing_ns":wall[2],"ready_ns":wall[3],"other_ns":wall[4],
            "worker_stream_ns":total[0]+stream_launch,"worker_linux_ns":total[1]+launch-stream_launch,
            "binding_wait_sum_ns":total[2],"ready_wait_sum_ns":total[3],
            "pack_header_reads":count,"pack_header_ns":read_ns})
    }
}

fn partition(spans: &[Span], begin: u64, end: u64) -> ([u64; 5], [u64; 4]) {
    let mut events = Vec::with_capacity(spans.len() * 2);
    let mut total = [0; 4];
    for s in spans {
        let a = s.start.max(begin);
        let b = s.end.min(end);
        if a < b {
            total[s.phase as usize] += b - a;
            events.push((a, s.phase, 1i32));
            events.push((b, s.phase, -1));
        }
    }
    events.sort_unstable();
    let mut live = [0; 4];
    let mut wall = [0; 5];
    let mut prev = begin;
    for (t, phase, delta) in events {
        let bucket = live.iter().position(|&n| n > 0).unwrap_or(4);
        wall[bucket] += t - prev;
        prev = t;
        live[phase as usize] += delta;
    }
    wall[4] += end - prev;
    (wall, total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(kind: &str, random: u128) -> ObjectId {
        ObjectId {
            kind: kind.into(),
            random,
        }
    }

    #[test]
    fn claims_keep_their_owners_after_reclamation_and_across_cpu_migration() {
        let mut lanes = [Lane::default(), Lane::default()];
        for (cpu, activity, start, kind, env) in [
            (0, 1, 10, "linux", 7),
            (1, 1, 30, "linux", 7),
            (0, 2, 32, "stream", 8),
            (1, 3, 34, "system", 9),
        ] {
            let owner = id("activity", activity);
            lanes[cpu].claims.push((owner.clone(), start));
            lanes[cpu].attribute(owner, start, kind, id("environment", env));
            lanes[1 - cpu].departures.push((activity, start, start + 4));
        }
        resolve_runs(&mut lanes);
        let timing = Timing::merge(lanes.into());
        assert_eq!(timing.dispatches, [2, 1]);
        assert_eq!(partition(&timing.spans[&7], 10, 34).1, [0, 8, 0, 0]);
        assert_eq!(partition(&timing.spans[&8], 32, 36).1, [4, 0, 0, 0]);
        assert!(!timing.spans.contains_key(&9));
    }

    #[test]
    #[should_panic(expected = "missing claim attribution")]
    fn a_claim_cannot_use_another_cpus_attribution() {
        let mut lanes = [Lane::default(), Lane::default()];
        lanes[0].claims.push((id("activity", 1), 10));
        lanes[1].attribute(id("activity", 1), 10, "linux", id("environment", 7));
        resolve_runs(&mut lanes);
    }

    #[test]
    #[should_panic(expected = "attribution without a running claim")]
    fn attribution_requires_its_running_claim() {
        let mut lane = Lane::default();
        lane.attribute(id("activity", 1), 10, "system", id("environment", 7));
        resolve_runs(core::slice::from_mut(&mut lane));
    }

    #[test]
    #[should_panic(expected = "duplicate claim attribution")]
    fn duplicate_attribution_fails_even_when_the_owners_agree() {
        let mut lane = Lane::default();
        for _ in 0..2 {
            lane.attribute(id("activity", 1), 10, "linux", id("environment", 7));
        }
    }

    #[test]
    #[should_panic(expected = "unknown claim category")]
    fn unknown_category_is_an_error() {
        Lane::default().attribute(id("activity", 1), 10, "other", id("environment", 7));
    }

    #[test]
    fn elapsed_categories_cover_wall_once_even_when_children_overlap() {
        let spans = [
            (0, 7, Phase::Ready),
            (4, 10, Phase::Linux),
            (6, 12, Phase::Linux),
            (10, 15, Phase::Missing),
        ]
        .map(|(start, end, phase)| Span { start, end, phase });
        let (wall, sum) = partition(&spans, 2, 16);
        assert_eq!(wall, [0, 8, 3, 2, 1]);
        assert_eq!(sum, [0, 12, 5, 5]);
    }
}
