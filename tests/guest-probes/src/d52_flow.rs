use agent_assembly::Registry;
use agent_base::{machine::print, timing};
use alloc::{boxed::Box, format, string::String, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};
use iface_activity::{Activities, State};
use iface_environment::{
    Environments, Implementor, Interface, PinRequest, Region, RegionPins, Signature, Target,
    TargetKind,
};
use iface_measure::Measurements;
use iface_object::{ObjectData, ObjectId, ObjectStore, Objects};
use iface_platform::{BootFiles, Carriers, Clock, Interrupts, TimerMode};
use iface_stream::{Edit, Exit, ProgramStreams};
use stream::{InstalledStreamRuntime as Streams, Progress};

#[path = "d53_stream.rs"]
mod d53_stream;

pub(super) fn d53_stream(r: &Registry, mode: &str) {
    d53_stream::run(r, mode);
}

const PAGE: usize = 4096;
const PAGES: usize = 8;

pub(super) fn sample(name: &str, value: u64) {
    print(format_args!("d52 value {name} {value}\n"));
}

pub(super) fn finish_capture() {
    let (events, lost) = timing::finish();
    assert_eq!(lost, 0, "incomplete component counter capture");
    for e in events {
        if e.name == iface_measure::tracepoint::sched::HALT_PPM {
            sample(&format!("halt_ppm_cpu{}", e.b), e.a);
        } else if let Some(name) = crate::trace_fields::d52(e.name) {
            sample(name, e.a);
        }
    }
}

struct Setup<'a> {
    batch: iface_stream::SubmissionBatch,
    r: &'a Registry,
    env: ObjectId,
    region: ObjectId,
    owner: ObjectId,
    streams: Arc<Streams>,
    acts: Arc<dyn Activities>,
    store: Arc<dyn ObjectStore>,
}

fn original(seed: u64) -> Vec<u8> {
    (0..PAGE * PAGES)
        .map(|i| (i.wrapping_mul(37) ^ (i >> 8) ^ seed as usize) as u8)
        .collect()
}

impl<'a> Setup<'a> {
    fn new(r: &'a Registry, seed: u64) -> Self {
        Self::with_owner(r, seed, "d52-controller")
    }

    fn with_owner(r: &'a Registry, seed: u64, name: &str) -> Self {
        let envs = r.require::<Arc<dyn Environments>>();
        let env = envs.create().unwrap();
        let slot = envs
            .declare(&env, "data", TargetKind::Region, None)
            .unwrap();
        let region = r
            .require::<Arc<dyn Objects>>()
            .create(
                "environment-region",
                ObjectData {
                    bytes: original(seed),
                    references: vec![],
                },
            )
            .unwrap()
            .id;
        envs.bind(
            &env,
            slot,
            Target::Region(Region {
                object: region.clone(),
                offset: 0,
                length: (PAGES * PAGE) as u64,
            }),
        )
        .unwrap();
        envs.save(&env).unwrap();
        Self {
            r,
            env,
            region,
            owner: super::member(r, name),
            batch: r.require::<Arc<Streams>>().open_submission_batch().unwrap(),
            streams: r.require::<Arc<Streams>>().clone(),
            acts: r.require::<Arc<dyn Activities>>().clone(),
            store: r.require::<Arc<dyn ObjectStore>>().clone(),
        }
    }

    fn program(&self, body: &str) -> ObjectId {
        let frag = self
            .streams
            .submit_scoped(&self.batch, &format!(".entry e\ne:\n{body}\nret"), &self.env)
            .unwrap();
        self.streams.create(frag.hash, &self.env).unwrap()
    }

    fn start(&self, flow: &ObjectId) -> ObjectId {
        self.streams
            .start(flow, &self.env, &self.owner, None)
            .unwrap()
    }

    fn drive(&self, id: &ObjectId) -> Progress {
        let job = self.acts.next(0).expect("runnable stream");
        assert_eq!(&job.id, id, "unexpected stream dispatch");
        self.streams.drive(id).unwrap()
    }

    fn finish(&self, id: &ObjectId) {
        loop {
            match self.drive(id) {
                Progress::Ended => return,
                Progress::Yielded => (),
                p => panic!("expected fragment completion, got {p:?}"),
            }
        }
    }

    fn bytes(&self) -> Vec<u8> {
        self.store.read(&self.region, None).unwrap().data.bytes
    }
}

fn writes(mode: &str, seed: u64, step: usize) -> (String, Vec<(usize, u64)>) {
    let value = 0xe12d0000 + seed + step as u64;
    let pages: Vec<_> = match mode {
        "same-page" => vec![0, 0, 0, 0],
        "two-pages" => vec![0, 1, 0, 1],
        "indexed" => vec![3, 0, 3, 2],
        "one" => vec![(seed as usize + step) % PAGES],
        "half" => (0..PAGES).step_by(2).collect(),
        "all" => (0..PAGES).collect(),
        "none" => vec![],
        _ => panic!("unknown pattern {mode}"),
    };
    let mut body = String::from("mov r8,0\n");
    let mut changed = Vec::new();
    for (i, page) in pages.into_iter().enumerate() {
        let offset = page * PAGE + 8 * i;
        let word = value + i as u64;
        body.push_str(&format!("mov r8,{word}\n"));
        if mode == "indexed" {
            body.push_str(&format!("mov r9,{offset}\nmov [data+r9],r8\n"));
        } else {
            body.push_str(&format!("mov [data+{offset}],r8\n"));
        }
        changed.push((offset, word));
    }
    (body, changed)
}

fn apply(bytes: &mut [u8], edits: &[(usize, u64)]) {
    for &(offset, word) in edits {
        bytes[offset..offset + 8].copy_from_slice(&word.to_le_bytes());
    }
}

fn benchmark(s: &Setup<'_>, mode: &str, seed: u64) {
    let (body, changes) = writes(mode, seed, 1);
    let id = s.start(&s.program(&body));
    let mut expected = original(seed);
    apply(&mut expected, &changes);
    let turns = s.store.commit_probe().and_then(|probe| probe.turns());
    let marker = ObjectId {
        kind: "q1.event".into(),
        random: id.random,
    };
    let window = turns.map(|recorder| {
        let begin = recorder.now_ns();
        recorder.span("publish", &marker, None, begin, begin, 0);
        begin
    });
    timing::start(32768);
    s.finish(&id);
    finish_capture();
    if let (Some(recorder), Some(begin)) = (turns, window) {
        let end = recorder.now_ns();
        recorder.span("finish", &marker, None, begin, end, 0);
        print(format_args!("d52 window {begin} {end}\n"));
    }
    assert_eq!(s.bytes(), expected, "published bytes after {mode}");
    sample(
        "verified_changed_pages",
        changes
            .iter()
            .map(|(i, _)| i / PAGE)
            .collect::<alloc::collections::BTreeSet<_>>()
            .len() as u64,
    );
}

fn boundaries(s: &Setup<'_>, call: bool) {
    let envs = s.r.require::<Arc<dyn Environments>>();
    let streams = &s.streams;
    let entry = if call {
        let child_env = envs.create().unwrap();
        let child = streams
            .submit_scoped(&s.batch, ".entry child\nchild:\nret", &child_env)
            .unwrap()
            .hash;
        let child_flow = streams.create(child, &child_env).unwrap();
        let slot = envs
            .declare(&s.env, "child", TargetKind::Interface, None)
            .unwrap();
        envs.bind(
            &s.env,
            slot,
            Target::Interface(Interface {
                signature: Signature::new(vec![], vec![]),
                implementor: Implementor::Stream {
                    flow: child_flow,
                    entry: child,
                    environment: child_env,
                },
            }),
        )
        .unwrap();
        String::from(".entry e\n.interface child () -> ()\ne:\n")
            + &"call child () -> ()\n".repeat(16)
            + "ret"
    } else {
        String::from(".entry e\n.exit next\ne:\nmov r8,1\nexit next")
    };
    let mut frag = streams.submit_scoped(&s.batch, &entry, &s.env).unwrap().hash;
    let flow = streams.create(frag, &s.env).unwrap();
    if !call {
        for i in 0..16 {
            let text = if i == 15 {
                String::from(".entry e\ne:\nret")
            } else {
                format!(".entry e\n.exit next\ne:\nmov r8,{}\nexit next", i + 2)
            };
            let next = streams.submit_scoped(&s.batch, &text, &s.env).unwrap().hash;
            streams
                .edit(
                    &flow,
                    Edit::Append {
                        edge: Exit {
                            fragment: frag,
                            number: 0,
                        },
                        fragment: next,
                    },
                )
                .unwrap();
            frag = next;
        }
    }
    let clock = s.r.require::<Arc<dyn Clock>>();
    let id = s.start(&flow);
    let measure = s.r.require::<Arc<dyn Measurements>>();
    measure.enable(true);
    let mut cursor = iface_environment::timing::cursor();
    timing::start(32768);
    let start = clock.now_ns();
    s.finish(&id);
    let elapsed = clock.now_ns() - start;
    finish_capture();
    measure.enable(false);
    for cpu in 0..agent_base::smp::count() {
        let batch = measure.drain(cpu, 8192);
        assert_eq!(batch.lost, 0);
        for row in batch.records {
            if row.activity.as_ref() == Some(&id) && row.kind == "environment.stream_call_ns" {
                sample("stream_call_ns", row.value);
            }
        }
    }
    let spans = iface_environment::timing::drain(&mut cursor);
    let returns = spans.iter().filter(|(name, _, _)| *name == "Enter").count();
    if returns > 0 {
        sample("native_returns_observed", returns as u64);
    }
    for (phase, begin, end) in spans {
        if !call && phase == "Boundary" {
            sample("boundary_ns", end - begin);
        }
    }
    sample("drive_ns_per_operation", elapsed / 16);
}

fn reader_writer(s: &Setup<'_>, seed: u64) {
    let start = original(seed);
    let initial_version = s.store.latest_version(&s.region).unwrap();
    let body = "mov r8,37\nmov [data+0],r8\nmov r9,0\nmov r10,1\nmov r11,5000000\nloop:\nadd r9,r10\ncmp r9,r11\njb loop";
    let id = s.start(&s.program(body));
    let reader = s.r.require::<Arc<dyn RegionPins>>();
    let irq = s.r.require::<Arc<dyn Interrupts>>();
    irq.arm(0, 500_000, TimerMode::Periodic).unwrap();
    let mut yields = 0;
    loop {
        let state = s.drive(&id);
        let done = matches!(state, Progress::Ended);
        assert!(
            done || matches!(state, Progress::Yielded),
            "unexpected writer state {state:?}"
        );
        if yields == 0 || done {
            let mut expected = start.clone();
            if done {
                expected[..8].copy_from_slice(&37u64.to_le_bytes());
            }
            let (reader, env, region) = (reader.clone(), s.env.clone(), s.region.clone());
            let completed = Arc::new(AtomicBool::new(false));
            let flag = completed.clone();
            s.r.require::<Arc<dyn Carriers>>()
                .dispatch(
                    1,
                    Box::new(move || {
                        let req = [PinRequest {
                            object: region,
                            write: false,
                        }];
                        reader
                            .with_fragment_pages(&env, &req, &mut |buffers, _, _| {
                                assert!(buffers[0] == expected, "reader observed unpublished bytes")
                            })
                            .unwrap();
                        flag.store(true, Ordering::Release);
                    }),
                )
                .unwrap();
            while !completed.load(Ordering::Acquire) {
                agent_base::carriers::yield_now();
            }
            assert_eq!(
                s.store.latest_version(&s.region).unwrap(),
                initial_version + u64::from(done)
            );
        }
        if done {
            break;
        }
        yields += 1;
    }
    assert!(
        yields > 0,
        "timer never yielded inside the writing fragment"
    );
    irq.disarm(0).unwrap();
    sample("writer_timer_yields", yields);
}

fn shared(s: &Setup<'_>) {
    let pins = s.r.require::<Arc<dyn RegionPins>>().clone();
    let env = s.env.clone();
    let object = s.region.clone();
    let store = s.store.clone();
    let version = store.latest_version(&object).unwrap();
    let expected = s.bytes();
    let complete = Arc::new(AtomicBool::new(false));
    let done = complete.clone();
    let first = [PinRequest {
        object: object.clone(),
        write: false,
    }];
    let peer = pins.clone();
    pins.with_fragment_pages(&s.env, &first, &mut |_, _, _| {
        let (env, object, expected, store, done, peer) = (
            env.clone(),
            object.clone(),
            expected.clone(),
            store.clone(),
            done.clone(),
            peer.clone(),
        );
        s.r.require::<Arc<dyn Carriers>>()
            .dispatch(
                1,
                Box::new(move || {
                    let other = [PinRequest {
                        object: object.clone(),
                        write: false,
                    }];
                    let result = peer.with_fragment_pages(&env, &other, &mut |buffers, _, _| {
                        assert_eq!(buffers[0], expected);
                        assert_eq!(store.latest_version(&object).unwrap(), version);
                    });
                    print(format_args!("d52 shared second={result:?}\n"));
                    done.store(result.is_ok(), Ordering::Release);
                    assert!(
                        result.is_ok(),
                        "overlapping read-only pin returned {result:?}"
                    );
                }),
            )
            .unwrap();
        let clock = s.r.require::<Arc<dyn Clock>>();
        let start = clock.now_ns();
        while !complete.load(Ordering::Acquire) && clock.now_ns() - start < 500_000_000 {
            agent_base::carriers::yield_now();
        }
        assert!(
            complete.load(Ordering::Acquire),
            "second reader failed to enter while first held the pin"
        );
    })
    .unwrap();
}

fn conflict(s: &Setup<'_>) {
    let original = s.bytes();
    let initial = u64::from_le_bytes(original[..8].try_into().unwrap());
    let mut writers = Vec::new();
    for tag in [1, 2] {
        writers.push(s.start(&s.program(&format!(
            "mov r8,[data+0]\nadd r8,r8\nmov r9,{tag}\nadd r8,r9\nmov [data+0],r8"
        ))));
    }
    let req = [PinRequest {
        object: s.region.clone(),
        write: true,
    }];
    s.r.require::<Arc<dyn RegionPins>>()
        .with_fragment_pages(&s.env, &req, &mut |_, _, _| {
            for id in &writers {
                let progress = s.drive(id);
                let state = s.acts.get(id).unwrap().state;
                print(format_args!("d52 conflict {progress:?} {state:?}\n"));
                assert!(
                    matches!(state, State::Waiting(_)),
                    "contending writer did not relinquish its carrier: {state:?}"
                );
                assert!(!s.acts.ready_queue().contains(id));
            }
        })
        .unwrap();
    for id in &writers {
        s.finish(id);
    }
    let mut expected = original;
    expected[..8].copy_from_slice(&initial.wrapping_mul(4).wrapping_add(4).to_le_bytes());
    assert_eq!(
        s.bytes(),
        expected,
        "writers lost an update or committed out of FIFO order"
    );
}

pub fn run(r: &Registry) {
    let spec = r.require::<Arc<dyn BootFiles>>().get("test-d52").unwrap();
    let mut words = core::str::from_utf8(spec).unwrap().split_whitespace();
    let mode = words.next().unwrap();
    let seed: u64 = words.next().unwrap().parse().unwrap();
    let activities = r.require::<Arc<dyn Activities>>();
    let previous = super::ready::manual_claims(activities.as_ref(), true);
    let s = Setup::new(r, seed);
    match mode {
        "reader-writer" => reader_writer(&s, seed),
        "shared-read" => shared(&s),
        "writer-fifo" => conflict(&s),
        "boundary" | "interface" => boundaries(&s, mode == "interface"),
        pattern => benchmark(&s, pattern, seed),
    }
    super::ready::manual_claims(activities.as_ref(), previous);
    print(format_args!("test-d52-flow: ok\n"));
}
