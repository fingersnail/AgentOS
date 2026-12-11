//! Native long-dialogue workload. All owners, segments, commits and images use
//! the ordinary service interfaces. The final census starts with every image cold.
use super::*;
use agent_runtime::{AgentSpec, Runtime};
use alloc::{format, string::String, vec};
use iface_context::{OpenSegment, Part, Segment, SegmentKind};
use iface_platform::{BootConfig, MemoryAccounting};
use iface_program::Program;
use serde_json::json;

const PREFIX: &str = "You are a research assistant. Read the task, inspect its sources, and explain your conclusion. The available tools include search, read, calculate, and record. ";
const USER: &str =
    "Please read the previous observation and calculate the next measurement for this case. ";
const MODEL: &str = "The reading is consistent with the preceding observations. Here is the updated result and its explanation. ";

fn sized(mut start: String, body: &str, bytes: usize) -> String {
    start.reserve(bytes.saturating_sub(start.len()));
    while start.len() < bytes {
        start.push_str(body);
    }
    start.truncate(bytes);
    start
}

fn dialogue(owner: usize, first: usize, last: usize) -> Vec<OpenSegment> {
    (first..=last)
        .flat_map(|round| {
            [(SegmentKind::User, USER), (SegmentKind::Model, MODEL)].map(|(kind, text)| {
                OpenSegment {
                    kind,
                    parts: vec![Part::Text(sized(
                        format!("Case {owner}, turn {round}. "),
                        text,
                        1000,
                    ))],
                }
            })
        })
        .collect()
}

struct Conversation;
impl iface_harness::Harness for Conversation {
    fn step(&self, _: iface_harness::Input) -> Result<iface_harness::Step, String> {
        Ok(iface_harness::Step {
            calls: Vec::new(),
            continuation: iface_harness::Continuation::Finished,
        })
    }
}

fn id(kind: &str, random: u128) -> ObjectId {
    ObjectId {
        kind: kind.into(),
        random,
    }
}

pub(super) fn run(r: &Registry) {
    assert!(r.get::<Arc<dyn BlockDevice>>().is_some());
    let cfg = r.require::<Arc<dyn BootConfig>>();
    let n: usize = cfg.get("CONTEXT_AGENTS").unwrap().parse().unwrap();
    assert!(n > 0);
    let limit: usize = cfg
        .get("CONTEXT_MAX_ROUNDS")
        .unwrap_or("50")
        .parse()
        .unwrap();
    let ctx = r.require::<Arc<dyn Contexts>>();
    let objects = r.require::<Arc<dyn Objects>>();
    let rt = r.require::<Arc<Runtime>>();
    let pager = r.require::<Arc<dyn AgentPaging>>();
    let events = r.require::<Arc<dyn Events>>();
    let clock = r.require::<Arc<dyn Clock>>();
    let memory = r.require::<Arc<dyn MemoryAccounting>>();
    let meter = r.get::<iface_measure::BlockIoMeter<'static>>();
    let swap_reads = || meter.as_ref()?.snapshot()[0].map(|device| device.reads.completed_bytes);
    let serial = r.require::<Arc<dyn SerialDevice>>();
    let emit = |value| {
        serial
            .write(format!("context-scale {value}\n").as_bytes())
            .unwrap()
    };
    let program = r
        .require::<Arc<dyn Programs>>()
        .register(Program {
            entry: Entry::Builtin("context-scale".into()),
            interfaces: Vec::new(),
            origin: None,
            previous: None,
        })
        .unwrap();
    rt.register_harness(&program, Arc::new(Conversation))
        .unwrap();
    let home = scenarios::environment(r);
    let mut owners = Vec::with_capacity(n);
    let mem0 = memory.snapshot().used_bytes;
    let swap = r.get::<Arc<dyn iface_object::SwapStore>>();
    let swap0 = swap.as_ref().map_or(0, |s| s.used_bytes()) as u64;
    let root = ctx.create(SegmentKind::System).unwrap();
    ctx.append(&root, Part::Text(sized(String::new(), PREFIX, 32_000)))
        .unwrap();
    let prefix = ctx.seal(&root, SegmentKind::User).unwrap();
    let share = mechanism_enabled(r, iface_platform::parameters::CONTEXT_SHARING);
    for start in (0..n).step_by(64) {
        objects
            .try_batch_changes(&mut || {
                for _ in start..(start + 64).min(n) {
                    let context = ctx.fork(&root).unwrap();
                    let owner = rt
                        .create(AgentSpec {
                            program: program.clone(),
                            context: context.clone(),
                            environment: home.clone(),
                            private: vec![],
                        })
                        .unwrap();
                    assert_eq!(events.subscriptions(&owner).len(), 1);
                    assert_eq!(rt.active_count(&owner), 0);
                    owners.push((owner.random, context.random));
                }
            })
            .unwrap();
    }
    emit(
        json!({"agents":n,"share":share,"prefix":prefix.to_string(),"prefix_bytes":32000,
        "round_bytes":2000,"ram_start":mem0,"swap_start":swap0}),
    );
    let mut previous = 0;
    let sample_count = n.min(32);
    let sampled = |i: usize| i * sample_count / n != (i + 1) * sample_count / n;
    for depth in [1, 5, 20, 50].into_iter().filter(|&v| v <= limit) {
        let census = depth == limit && cfg.get("CONTEXT_RESTORE_ALL") == Some("1");
        for (chunk, group) in owners.chunks(32).enumerate() {
            objects
                .try_batch_changes(&mut || {
                    for (j, &(_, context)) in group.iter().enumerate() {
                        let i = chunk * 32 + j;
                        let last = depth - usize::from(sampled(i));
                        if last > previous {
                            ctx.append_history(
                                &id("context", context),
                                &dialogue(i, previous + 1, last),
                            )
                            .unwrap();
                        }
                    }
                })
                .unwrap();
        }
        let order: Vec<_> = (0..2 * depth + 2).collect();
        let mut cold = Vec::with_capacity(if census { n } else { sample_count });
        for (i, &(owner, context)) in owners
            .iter()
            .enumerate()
            .filter(|(i, _)| census || sampled(*i))
        {
            let owner = id("agent", owner);
            let append_ns = sampled(i).then(|| {
                let round = dialogue(i, depth, depth);
                let t0 = clock.now_ns();
                ctx.append_history(&id("context", context), &round).unwrap();
                clock.now_ns() - t0
            });
            drop(rt.image(&owner).unwrap());
            let t0 = clock.now_ns();
            assert!(rt.hibernate(&owner).unwrap().is_some());
            cold.push((i, append_ns, clock.now_ns() - t0));
        }
        assert_eq!(pager.total_resident_bytes(), 0);
        let restore_start = clock.now_ns();
        let restored = cold.len();
        for (i, append_ns, out_ns) in cold {
            let (owner, context) = owners[i];
            let owner = id("agent", owner);
            let expected = dialogue(i, 1, depth);
            let io_before = swap_reads();
            let t0 = clock.now_ns();
            let image = rt.image(&owner).unwrap();
            let t1 = clock.now_ns();
            let io_after = swap_reads();
            assert_eq!(image.agent.revision.id, owner);
            assert_eq!(image.context.revision.id, id("context", context));
            let view = ctx.view_record(&image.context, &order).unwrap();
            let t2 = clock.now_ns();
            assert_eq!(view.segments.len(), expected.len() + 2);
            let Some(Segment::Sealed { hash, .. }) = view.segments.first() else {
                panic!("missing sealed system prefix")
            };
            assert_eq!(*hash, prefix);
            let system = ctx.read_sealed(*hash).unwrap();
            assert_eq!(system.body.kind, SegmentKind::System);
            assert_eq!(system.body.bytes(), 32_000);
            assert!(matches!(view.segments.last(), Some(Segment::Open(s)) if s.parts.is_empty()));
            let mut bytes = system.body.bytes();
            let mut copies = system.copied_bytes;
            for (segment, expected) in view.segments[1..].iter().zip(&expected) {
                let Segment::Sealed { hash, .. } = segment else {
                    panic!("unsealed dialogue")
                };
                let body = ctx.read_sealed(*hash).unwrap();
                assert_eq!(body.body.as_ref(), expected);
                bytes += body.body.bytes();
                copies += body.copied_bytes;
            }
            let t3 = clock.now_ns();
            assert_eq!(bytes, 32_000 + 2_000 * depth);
            drop(image);
            assert!(rt.hibernate(&owner).unwrap().is_some());
            let mut sample = json!({"depth":depth, "owner":i, "append_ns":append_ns, "view_ns":t2-t1,
                "materialize_ns":t3-t2, "copied_bytes":copies, "out_ns":out_ns, "in_ns":t1-t0,
                "readback_ns":t3-t0});
            if let Some((before, after)) = io_before.zip(io_after) {
                sample["image_read_bytes"] = json!(after - before);
            }
            emit(sample);
        }
        let restore_elapsed_ns = clock.now_ns() - restore_start;
        assert_eq!(pager.total_resident_bytes(), 0);
        let swap_bytes = swap.as_ref().map_or(0, |s| s.used_bytes()) as u64;
        emit(
            json!({"depth":depth,"sleeping":n,"samples":restored,"restored":restored,"restore_elapsed_ns":restore_elapsed_ns,"ram_bytes":memory.snapshot().used_bytes-mem0,
            "swap_bytes":swap_bytes.saturating_sub(swap0),"swap_end":swap_bytes}),
        );
        previous = depth;
    }
    let mut shared_prefixes = Vec::new();
    for &(_, context) in &owners {
        let view = ctx.view(&id("context", context), &[0]).unwrap();
        let Some(Segment::Sealed { hash, .. }) = view.segments.first() else {
            panic!("missing shared sealed prefix")
        };
        assert_eq!(*hash, prefix);
        if !shared_prefixes.contains(hash) {
            shared_prefixes.push(*hash);
        }
    }
    assert_eq!(shared_prefixes.len(), 1);
    serial
        .write(
            format!(
                "context-shared-prefix sealed_copies={} prefix_bytes=32000\n",
                shared_prefixes.len()
            )
            .as_bytes(),
        )
        .unwrap();
    serial.write(b"bench-context-scale: ok\n").unwrap();
}
