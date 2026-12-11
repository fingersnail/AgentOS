use super::{member, parallel};
use agent_assembly::Registry;
use agent_base::machine::print;
use alloc::{format, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering};
use iface_activity::Activities;
use iface_environment::{Environments, Region, Slot, Target, TargetKind};
use iface_object::{ObjectData, ObjectId, ObjectStore, Objects};
use iface_platform::{BootFiles, Clock};
use iface_stream::ProgramStreams;
use stream::{InstalledStreamRuntime as Streams, Progress};

const WORDS: usize = 17;
const BYTES: usize = WORDS * 8;
const PROGRAM: &str = include_str!("session.stream");

struct Session {
    environment: ObjectId,
    flow: ObjectId,
    slot: Slot,
}

fn sample(r: &Registry, session: &Session, index: usize, step: usize, frame: Option<u64>) {
    let env = r.require::<Arc<dyn Environments>>();
    let store = r.require::<Arc<dyn ObjectStore>>();
    let Target::Region(region) = env
        .resolve(&session.environment, session.slot)
        .unwrap()
        .target
    else {
        panic!("session {index}: values is not a region");
    };
    let version = store.latest_version(&region.object).unwrap();
    let mut bytes = [0; BYTES];
    env.read_region(&session.environment, session.slot, 0, &mut bytes)
        .unwrap();
    assert_eq!(
        store
            .read(&region.object, Some(version))
            .unwrap()
            .data
            .bytes,
        bytes,
        "session {index}: binding differs from immutable revision {version}"
    );
    let words = core::array::from_fn::<_, WORDS, _>(|i| {
        u64::from_le_bytes(bytes[i * 8..(i + 1) * 8].try_into().unwrap())
    });
    print(format_args!(
        "region {index} {step} {} {} {} {version} {} {words:?}\n",
        session.environment,
        session.flow,
        region.object,
        frame.map_or_else(|| "-".into(), |v| format!("{v}"))
    ));
}

fn prepare(r: &Registry, count: usize) -> Vec<Session> {
    let env = r.require::<Arc<dyn Environments>>();
    let streams = r.require::<Arc<Streams>>();
    let batch = streams.open_submission_batch().unwrap();
    let mut sessions = Vec::with_capacity(count);
    for i in 0..count {
        let environment = env.create().unwrap();
        let slot = env
            .declare(&environment, "values", TargetKind::Region, None)
            .unwrap();
        let mut bytes = Vec::with_capacity(BYTES);
        for j in 0..16 {
            bytes.extend_from_slice(&((1000 * i + j) as u64).to_le_bytes());
        }
        bytes.extend_from_slice(&0u64.to_le_bytes());
        let region = r
            .require::<Arc<dyn Objects>>()
            .create(
                "environment-region",
                ObjectData {
                    bytes,
                    references: vec![],
                },
            )
            .unwrap();
        env.bind(
            &environment,
            slot,
            Target::Region(Region {
                object: region.id,
                offset: 0,
                length: BYTES as u64,
            }),
        )
        .unwrap();
        env.save(&environment).unwrap();
        let entry = streams.submit_scoped(&batch, PROGRAM, &environment).unwrap().hash;
        let flow = streams.create(entry, &environment).unwrap();
        let slot = env.find(&environment, "values").unwrap();
        sessions.push(Session {
            environment,
            flow,
            slot,
        });
    }
    sessions
}

pub fn run(r: &Registry) {
    let _claims = crate::manual_fixture(r);
    let files = r.require::<Arc<dyn BootFiles>>();
    let count: usize = core::str::from_utf8(files.get("test-sessions").unwrap())
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(matches!(count, 32 | 64));
    let streams = r.require::<Arc<Streams>>();
    let owner = member(r, "test-session-controller");
    let clock = r.require::<Arc<dyn Clock>>();
    let started = clock.now_ns();
    let sessions = prepare(r, count);
    for (i, session) in sessions.iter().enumerate() {
        sample(r, session, i, 0, None);
    }
    for step in 1..=3 {
        // Queue every flow before any carrier starts executing this step.
        let ids: Vec<_> = sessions
            .iter()
            .map(|s| {
                streams
                    .start(&s.flow, &s.environment, &owner, None)
                    .unwrap()
            })
            .collect();
        let done = Arc::new(AtomicUsize::new(0));
        let complete = done.clone();
        let streams_for_cpu = streams.clone();
        let activities = r.require::<Arc<dyn Activities>>().clone();
        parallel(r, move |cpu| {
            while complete.load(Ordering::Acquire) < count {
                let Some(task) = activities.next(cpu as u32) else {
                    core::hint::spin_loop();
                    continue;
                };
                loop {
                    match streams_for_cpu.step(&task.id).unwrap() {
                        Progress::Ended => {
                            complete.fetch_add(1, Ordering::Release);
                            break;
                        }
                        Progress::Yielded => break,
                        Progress::Continue | Progress::Boundary(_) => continue,
                        Progress::Waiting => {
                            panic!("step {step} unexpectedly suspended: {:?}", task.id)
                        }
                    }
                }
            }
        });
        assert_eq!(done.load(Ordering::Acquire), count);
        for (i, (session, activity)) in sessions.iter().zip(&ids).enumerate() {
            sample(
                r,
                session,
                i,
                step,
                Some(streams.read_frame(activity).unwrap().registers[0]),
            );
        }
    }
    print(format_args!(
        "regions-end {} {}\n",
        count,
        clock.now_ns() - started
    ));
}
