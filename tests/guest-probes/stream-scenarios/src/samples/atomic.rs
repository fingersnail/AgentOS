//! Independent clocks bracket the RMW work. Snapshot inspection occurs while
//! every lane is at its step boundary and again after all steps have published.
use super::*;
use agent_assembly::RunUntilIdle;
use alloc::{boxed::Box, vec};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use iface_activity::Activities;
use iface_environment::{AtomicAdmission, PinRequest, Region, RegionPins, Target, TargetKind};
use iface_object::{ObjectData, ObjectId, Objects};
use iface_platform::{Carriers, Clock};
use iface_stream::{Edit, Exit, ProgramStreams};

use stream::Progress;

const LANES: usize = 8;
const INCREMENTS: usize = 10_000;
const WORDS_PER_LINE: usize = 8;

#[derive(Clone, Copy, Default)]
struct Row {
    ns: u64,
    sum: u64,
    min: u64,
    max: u64,
    cpu_mask: u64,
    early: u64,
    versions: u64,
}

#[derive(Default)]
#[repr(align(64))]
struct Timing {
    before: AtomicU64,
    after: AtomicU64,
    cpu: AtomicU64,
}

// After the last arrival releases a wave, lanes only read a generation.
// Contending on a mutex to leave the start line would skew the elapsed time.
struct Barrier {
    lanes: usize,
    arrived: AtomicUsize,
    generation: AtomicU64,
}

impl Barrier {
    fn new(lanes: usize) -> Self {
        Self {
            lanes,
            arrived: AtomicUsize::new(0),
            generation: AtomicU64::new(0),
        }
    }
    fn wait(&self) {
        if self.lanes == 1 {
            return;
        }
        let generation = self.generation.load(Ordering::Acquire);
        if self.arrived.fetch_add(1, Ordering::AcqRel) + 1 == self.lanes {
            self.arrived.store(0, Ordering::Relaxed);
            self.generation
                .store(generation.wrapping_add(1), Ordering::Release);
        } else {
            while self.generation.load(Ordering::Acquire) == generation {
                core::hint::spin_loop();
            }
        }
    }
}

struct Phase {
    stream: Arc<InstalledStreamRuntime>,
    activities: Arc<dyn Activities>,
    objects: Arc<dyn Objects>,
    clock: Arc<dyn Clock>,
    current_cpu: fn() -> u32,
    region: ObjectId,
    lanes: usize,
    gate: Barrier,
    timings: [Timing; LANES],
    before_publish: AtomicU64,
}

impl Phase {
    fn execute(&self, lane: usize, activity: &ObjectId) {
        let mut entered = false;
        let mut finished = false;
        loop {
            let progress = self
                .stream
                .step_observing_atomics(activity, &mut |begin| {
                    let timing = &self.timings[lane];
                    let cpu = (self.current_cpu)();
                    assert_eq!(cpu as usize, lane);
                    if begin {
                        assert!(!entered);
                        entered = true;
                        self.gate.wait();
                        timing.cpu.store(u64::from(cpu), Ordering::Relaxed);
                        timing.before.store(self.clock.now_ns(), Ordering::Release);
                    } else {
                        timing.after.store(self.clock.now_ns(), Ordering::Release);
                        assert!(entered && !finished);
                        finished = true;
                        self.gate.wait();
                        if lane == 0 {
                            let version = self
                                .objects
                                .read(&self.region, None)
                                .unwrap()
                                .revision
                                .version;
                            self.before_publish.store(version, Ordering::Release);
                        }
                        self.gate.wait();
                    }
                })
                .unwrap();
            match progress {
                Progress::Boundary(_) => break,
                Progress::Continue => continue,
                Progress::Yielded => {
                    let running = self
                        .activities
                        .next_shared(lane as u32)
                        .expect("yielded activity");
                    assert_eq!(running.id, *activity);
                }
                other => panic!("region activity {activity:?} on cpu {lane} stopped at {other:?}"),
            }
        }
        assert!(
            entered && finished,
            "activity did not use shared atomic storage"
        );
        self.gate.wait();
    }

    fn collect(&self, stride: usize, previous: &mut [u64; LANES], version: &mut u64) -> Row {
        let next = self.objects.read(&self.region, None).unwrap();
        let mut row = Row {
            min: u64::MAX,
            early: self
                .before_publish
                .load(Ordering::Acquire)
                .abs_diff(*version),
            versions: next.revision.version - *version,
            ..Row::default()
        };
        *version = next.revision.version;
        let start = self.timings[..self.lanes]
            .iter()
            .map(|t| t.before.load(Ordering::Acquire))
            .min()
            .unwrap();
        let end = self.timings[..self.lanes]
            .iter()
            .map(|t| t.after.load(Ordering::Acquire))
            .max()
            .unwrap();
        row.ns = end.checked_sub(start).expect("ordered guest clocks");
        assert!(row.ns > 0);
        for timing in &self.timings[..self.lanes] {
            row.cpu_mask |= 1 << timing.cpu.load(Ordering::Acquire);
        }
        for (lane, old) in
            previous
                .iter_mut()
                .enumerate()
                .take(if stride == 0 { 1 } else { self.lanes })
        {
            let offset = lane * stride * 8;
            let value = u64::from_le_bytes(next.data.bytes[offset..offset + 8].try_into().unwrap());
            let delta = value.checked_sub(*old).expect("region counter decreased");
            *old = value;
            row.sum += delta;
            row.min = row.min.min(delta);
            row.max = row.max.max(delta);
        }
        row
    }
}

fn phase(r: &Registry, count: usize, lanes: usize, stride: usize, owner: &ObjectId) -> Vec<Row> {
    let clock = service::<dyn Clock>(r).clone();
    let objects = service::<dyn Objects>(r).clone();
    let envs = service::<dyn Environments>(r);
    let env = envs.create().unwrap();
    let bytes = LANES * WORDS_PER_LINE * 8;
    let initial = objects
        .create(
            "environment-region",
            ObjectData {
                bytes: vec![0; bytes],
                references: vec![],
            },
        )
        .unwrap();
    let history = objects.retain_version(&initial).unwrap();
    let region = initial.id.clone();
    let slot = envs
        .declare(&env, "counter", TargetKind::Region, None)
        .unwrap();
    envs.bind(
        &env,
        slot,
        Target::Region(Region {
            object: region.clone(),
            offset: 0,
            length: bytes as u64,
        }),
    )
    .unwrap();
    let pins = service::<dyn RegionPins>(r);
    let request = PinRequest {
        object: region.clone(),
        write: true,
    };
    match pins.begin_atomic_step(&env, &[request], None).unwrap() {
        AtomicAdmission::Granted(_) => {}
        _ => panic!("installed object provider has no shared atomic region for {region:?}"),
    }
    let group = Arc::new(Phase {
        stream: service::<InstalledStreamRuntime>(r).clone(),
        activities: service::<dyn Activities>(r).clone(),
        objects,
        clock,
        current_cpu: *r.require::<fn() -> u32>(),
        region,
        lanes,
        gate: Barrier::new(lanes),
        timings: core::array::from_fn(|_| Timing::default()),
        before_publish: AtomicU64::new(0),
    });
    let mut ids = Vec::with_capacity(lanes);
    for lane in 0..lanes {
        let source = format!(
            ".entry start\n.exit next\nstart:\nmov r8,{}\nmov r10,0\nagain:\nmov r9,1\nxadd [counter+r8],r9\nadd r10,1\ncmp r10,{}\njb again\nexit next",
            lane * stride * 8,
            INCREMENTS / lanes
        );
        let batch = group.stream.open_submission_batch().unwrap();
        let hash = group.stream.submit_scoped(&batch, &source, &env).unwrap().hash;
        let flow = group.stream.create(hash, &env).unwrap();
        group
            .stream
            .edit(
                &flow,
                Edit::Append {
                    edge: Exit {
                        fragment: hash,
                        number: 0,
                    },
                    fragment: hash,
                },
            )
            .unwrap();
        let id = group.stream.start(&flow, &env, owner, None).unwrap();
        group
            .activities
            .hint(iface_activity::ScheduleHint {
                activity: id.clone(),
                priority: 0,
                cpu: Some(lane as u32),
            })
            .unwrap();
        assert_eq!(group.activities.next_shared(lane as u32).unwrap().id, id);
        ids.push(id);
    }
    let carriers = service::<dyn Carriers>(r);
    for (lane, id) in ids.iter().enumerate().skip(1) {
        let group = group.clone();
        let id = id.clone();
        carriers
            .dispatch(
                lane as u32,
                Box::new(move || {
                    for _ in 0..count {
                        group.execute(lane, &id);
                        group.gate.wait();
                    }
                }),
            )
            .unwrap();
    }
    let mut previous = [0; LANES];
    let mut version = initial.version;
    let mut rows = Vec::with_capacity(count);
    for _ in 0..count {
        group.execute(0, &ids[0]);
        rows.push(group.collect(stride, &mut previous, &mut version));
        group.gate.wait();
    }
    (r.require::<RunUntilIdle>().0)();
    assert!(history.read().unwrap().data.bytes.iter().all(|b| *b == 0));
    for id in ids {
        group.stream.end(&id).unwrap();
    }
    rows
}

pub(super) fn run(r: &Registry) {
    let m = Measurement::new(r);
    let owner = ObjectId {
        kind: "m8".into(),
        random: u128::from_le_bytes(m.nonce),
    };
    let activities = service::<dyn Activities>(r);
    let manual = activities.set_manual_claims(true);
    let shared = phase(r, m.count, LANES, 0, &owner);
    let disjoint = phase(r, m.count, LANES, WORDS_PER_LINE, &owner);
    let single = phase(r, m.count, 1, 0, &owner);
    activities.set_manual_claims(manual);
    let mut samples = Samples::new(0, m.count * 11);
    for ((a, b), c) in shared.into_iter().zip(disjoint).zip(single) {
        let wrong = a.versions.abs_diff(LANES as u64)
            + b.versions.abs_diff(LANES as u64)
            + c.versions.abs_diff(1)
            + u64::from(c.sum != INCREMENTS as u64);
        let per_step = (a.versions + b.versions + c.versions) / (2 * LANES as u64 + 1);
        for (field, value) in [
            a.sum,
            b.sum,
            a.cpu_mask & b.cpu_mask,
            b.ns,
            c.ns,
            a.early + b.early + c.early,
            wrong,
            per_step,
            b.min,
            b.max,
            a.ns,
        ]
        .into_iter()
        .enumerate()
        {
            samples.record(field as u32, value);
        }
    }
    m.finish("m8-region-atomic", 11, &[samples]);
}
