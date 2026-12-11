use agent_assembly::Registry;
use agent_scheduler::Scheduling;
use alloc::{collections::BTreeMap, string::String, sync::Arc, vec::Vec};
use iface_activity::Activities;
use iface_harness::{Continuation, Harness, Input, Step};
use iface_object::ObjectId;
use iface_platform::Locked;
use iface_system_agent::{SharedState, SystemServices, step};
use agent_assembly::RunUntilIdle;
use alloc::{boxed::Box, format, vec};
use iface_activity::{EndState, ResumeState, Start, WaitCondition};
use iface_platform::{Carriers, Clock};
use iface_serial::SerialDevice;

struct Worker;
impl Harness for Worker {
    fn step(&self, _: Input) -> Result<Step, String> {
        Ok(step(Continuation::Finished))
    }
}

struct Trial<'a> {
    r: &'a Registry,
    activities: Arc<dyn Activities>,
    completed: Arc<SharedState<Vec<(ObjectId, u32)>>>,
}
impl Trial<'_> {
    fn wave(&self, cpus: u32) {
        let carriers = self.r.require::<Arc<dyn Carriers>>();
        let current = *self.r.require::<fn() -> u32>();
        for cpu in 0..cpus {
            let activities = self.activities.clone();
            let completed = self.completed.clone();
            carriers
                .dispatch(
                    cpu,
                    Box::new(move || {
                        let actual = current();
                        assert_eq!(actual, cpu);
                        if let Some(a) = activities.next(actual) {
                            // Identical bounded work in both trials.
                            let mut n = 1u64;
                            for i in 1..2048 {
                                n = core::hint::black_box(n.wrapping_mul(3).wrapping_add(i));
                            }
                            completed.with(|log| log.push((a.id.clone(), actual)));
                            activities.finish(&a.id, EndState::Completed(None)).unwrap();
                        }
                    }),
                )
                .unwrap();
        }
        (self.r.require::<RunUntilIdle>().0)();
    }
}

pub fn run(r: &Registry) {
    let services = r.require::<SystemServices>();
    // Both waves compare explicit claims in a prescribed order on four CPUs.
    let activities = r.require::<Arc<dyn Activities>>();
    let previous = activities.set_manual_claims(true);
    let scheduler = r.require::<Arc<Scheduling>>();
    assert_eq!(services.cpus, 4, "sched-policy needs --smp 4");
    scheduler.disable().unwrap();
    let serial = r.require::<Arc<dyn SerialDevice>>();
    let clock = r.require::<Arc<dyn Clock>>();
    let mut workers = Vec::new();
    for i in 0..7 {
        let owner = services
            .host
            .mount(&format!("sched.worker.{i}"), Arc::new(Worker))
            .unwrap();
        let (program, environment) = services.host.describe(&owner).unwrap();
        workers.push(Start {
            agent: owner,
            program,
            environment,
            input: None,
            cause: None,
            parent: None,
            resume: ResumeState::System {
                step: 0,
                saved: vec![],
            },
        });
    }
    for policy in [false, true] {
        let d = Arc::clone(activities);
        let trial = Trial {
            r,
            activities: d.clone(),
            completed: Arc::new(services.state(Vec::new())),
        };
        let mut names = BTreeMap::new();
        let mut create = |name: String, worker: usize| {
            let id = d.create(workers[worker].clone()).unwrap();
            names.insert(id.clone(), name);
            id
        };
        let tail = create("tail".into(), 4);
        let mid = create("middle".into(), 5);
        let mut independent = Vec::new();
        for i in 0..8 {
            independent.push(create(format!("I{i}"), i % 4));
        }
        let root = create("root".into(), 6);
        for (waiter, target) in [(&tail, &mid), (&mid, &root)] {
            let a = d.next(0).unwrap();
            assert_eq!(&a.id, waiter);
            d.wait(waiter, a.resume, WaitCondition::Activity(target.clone()))
                .unwrap();
        }
        assert_eq!(
            d.graph().longest_chain,
            [tail.clone(), mid.clone(), root.clone()]
        );
        let start = clock.now_ns();
        if policy {
            scheduler.enable().unwrap();
            for (i, priority) in [(4, 1), (5, 1), (6, 2)] {
                scheduler.prioritize(&workers[i].agent, priority).unwrap();
            }
        }
        let initial = scheduler.priorities();
        assert_eq!(initial.len(), if policy { 3 } else { 0 });
        // Observe the first scheduling decision before the other CPUs may steal work.
        trial.wave(1);
        assert_eq!(
            trial.completed.with(|c| c[0].0.clone()),
            if policy {
                root.clone()
            } else {
                independent[0].clone()
            }
        );
        while trial.completed.with(|log| log.len()) < names.len() {
            trial.wave(4);
            assert!(
                clock.now_ns() - start < 5_000_000_000,
                "scheduling deadline"
            );
        }
        let elapsed = clock.now_ns() - start;
        if policy {
            scheduler.disable().unwrap();
        }
        let log = trial.completed.with(core::mem::take);
        let pos = |id: &ObjectId| log.iter().position(|(a, _)| a == id).unwrap();
        assert!(pos(&root) < pos(&mid) && pos(&mid) < pos(&tail));
        assert_eq!(
            log.iter().fold(0u32, |mask, (_, cpu)| mask | (1 << cpu)),
            15
        );
        let order: Vec<_> = log
            .iter()
            .map(|(id, cpu)| format!("{}@{cpu}", names[id]))
            .collect();
        let submitted: Vec<_> = initial
            .iter()
            .map(|(owner, priority)| {
                let name = ["tail", "middle", "root"]
                    [workers[4..].iter().position(|w| &w.agent == owner).unwrap()];
                format!("{name}:{priority}")
            })
            .collect();
        serial.write(format!("sched-policy: mode={} hints={submitted:?} order={order:?} elapsed_ns={elapsed}\n",
            if policy {"policy"} else {"fifo"}).as_bytes()).unwrap();
    }
    activities.set_manual_claims(previous);
    serial.write(b"sched-policy: ok\n").unwrap();
}
