use agent_assembly::Registry;
use agent_base::machine::print;
use alloc::{boxed::Box, format, string::String, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use iface_activity::{Activities, WaitCondition};
use iface_harness::{Continuation, Harness, HarnessHost, Input, Step};
use iface_kernel::Value;
use iface_object::{ObjectData, Objects};
use iface_platform::{Carriers, Clock};

const MAGIC: &[u8] = b"test-m7-writer/";

fn data(cpu: usize, round: usize) -> ObjectData {
    let mut bytes = MAGIC.to_vec();
    bytes.extend([cpu as u8, round as u8]);
    bytes.extend((0..64).map(|i| (cpu * 17 + round * 3 + i) as u8));
    ObjectData {
        bytes,
        references: vec![],
    }
}

struct ToolWait {
    clock: Arc<dyn Clock>,
    deadline: AtomicU64,
    index: usize,
    completed: Arc<AtomicBool>,
}

impl Harness for ToolWait {
    fn step(&self, _: Input) -> Result<Step, String> {
        let now = self.clock.now_ns();
        let due = self.deadline.load(Ordering::Acquire);
        if due == 0 {
            let due = now + 2_000_000;
            self.deadline.store(due, Ordering::Release);
            Ok(agent_services::system::step(Continuation::Wait(
                WaitCondition::Timer { deadline_ns: due },
            )))
        } else {
            assert!(now >= due);
            print(format_args!("tool-expiry {} {due} {now}\n", self.index));
            self.completed.store(true, Ordering::Release);
            Ok(agent_services::system::step(Continuation::Finished))
        }
    }
}

pub fn timers(r: &Registry) {
    let _claims = crate::manual_fixture(r);
    let clock = r.require::<Arc<dyn Clock>>();
    let host = r.require::<Arc<dyn HarnessHost>>();
    let d = r.require::<Arc<dyn Activities>>();
    let runtime = r.require::<Arc<agent_runtime::Runtime>>();
    let carriers = r.require::<Arc<dyn Carriers>>();
    let stop = Arc::new(AtomicBool::new(false));
    let completed = Arc::new(AtomicUsize::new(0));
    let writers_done = Arc::new(AtomicUsize::new(0));
    let deadline = clock.now_ns() + 30_000_000_000;
    print(format_args!("timer-stage mount\n"));
    let completions: Vec<_> = (0..8).map(|_| Arc::new(AtomicBool::new(false))).collect();
    let owners: Vec<_> = (0..8)
        .map(|i| {
            let completed = completions[i].clone();
            agent_services::system::mount(
                r,
                &format!("test.tool-wait.{i}"),
                Arc::new(ToolWait {
                    index: i,
                    clock: clock.clone(),
                    deadline: AtomicU64::new(0),
                    completed,
                }),
            )
            .unwrap()
        })
        .collect();
    for cpu in 1..4 {
        let objects = r.require::<Arc<dyn Objects>>().clone();
        let id = objects
            .create("environment-region", data(cpu, 0))
            .unwrap()
            .id;
        let (stop, completed) = (stop.clone(), completed.clone());
        let done = writers_done.clone();
        carriers
            .dispatch(
                cpu as u32,
                Box::new(move || {
                    let mut commits = 0;
                    while !stop.load(Ordering::Acquire) && commits < 2048 {
                        objects.update(&id, data(cpu, commits + 1)).unwrap();
                        commits += 1;
                        completed.fetch_add(1, Ordering::Release);
                    }
                    done.fetch_add(1, Ordering::Release);
                }),
            )
            .unwrap();
    }
    print(format_args!("timer-stage first-commit\n"));
    while completed.load(Ordering::Acquire) == 0 {
        assert!(
            clock.now_ns() < deadline,
            "timer timeout waiting for first commit"
        );
        agent_base::carriers::yield_now();
    }
    for (i, owner) in owners.iter().enumerate() {
        print(format_args!("timer-stage admit {i}\n"));
        host.send(owner, owner, None, Value::U64(1)).unwrap();
        host.wake_one().unwrap().expect("timer activation");
    }
    print(format_args!("timer-stage wait-jobs\n"));
    let mut pending: Vec<_> = owners.iter().enumerate().collect();
    while !pending.is_empty() {
        pending.retain(|(i, owner)| {
            if runtime.active_count(owner) == 0 {
                assert!(
                    completions[*i].load(Ordering::Acquire),
                    "timer job for {owner:?} ended without completing"
                );
                false
            } else {
                true
            }
        });
        if pending.is_empty() {
            break;
        }
        assert!(
            clock.now_ns() < deadline,
            "timer timeout waiting for jobs {pending:?}"
        );
        if let Some(a) = d.next(0) {
            d.execute(&a).unwrap();
        } else {
            agent_base::carriers::yield_now();
        }
    }
    print(format_args!("timer-stage writers-stop\n"));
    stop.store(true, Ordering::Release);
    while writers_done.load(Ordering::Acquire) < 3 {
        assert!(
            clock.now_ns() < deadline,
            "timer timeout waiting for writers"
        );
        agent_base::carriers::yield_now();
    }
    print(format_args!("test-commit-timers: ok\n"));
}
