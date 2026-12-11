use agent_assembly::Registry;
#[cfg(feature = "base-diagnostics")]
use agent_base::carriers::target_steal_ns;
use agent_base::{carriers, machine::print, smp, sync::ThreadLock, timing};
use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use iface_activity::Activities;
use iface_harness::{Continuation, Harness, HarnessHost, Input, Step};
use iface_kernel::Value;
use iface_platform::{BootFiles, Carriers, Clock, Locked};

#[cfg(not(feature = "base-diagnostics"))]
fn target_steal_ns(_: iface_platform::CpuId) -> Option<u64> {
    None
}

pub(super) fn value(key: &str, n: u64) {
    print(format_args!("d53 value {key} {n}\n"));
}

pub(super) fn finish_capture() {
    let (samples, lost) = timing::finish();
    for s in samples {
        if let Some(key) = crate::trace_fields::d53(s.name) {
            value(key, s.a);
        }
    }
    if lost != 0 {
        print(format_args!("d53 capture-lost {lost}\n"));
    }
}

fn counters(n: usize) -> Arc<[AtomicU64]> {
    (0..n).map(|_| AtomicU64::new(0)).collect::<Vec<_>>().into()
}

fn wait(clock: &dyn Clock, done: impl Fn() -> bool) {
    let limit = clock.now_ns() + 20_000_000_000;
    while !done() {
        assert!(clock.now_ns() < limit, "D53 workload did not complete");
        carriers::yield_now();
    }
}

fn locked(r: &Registry) {
    let pool = r.require::<Arc<dyn Carriers>>();
    let clock = r.require::<Arc<dyn Clock>>();
    let lock = ThreadLock::new(());
    let cpu = smp::current();
    for _ in 0..32 {
        let entered = Arc::new(AtomicU64::new(0));
        let steal = Arc::new(AtomicU64::new(u64::MAX));
        let visits = Arc::new(AtomicUsize::new(0));
        let (seen, after, count, timer) = (
            entered.clone(),
            steal.clone(),
            visits.clone(),
            clock.clone(),
        );
        let (before, released) = lock.with(|_| {
            pool.dispatch(
                cpu,
                Box::new(move || {
                    let start = timer.now_ns();
                    if let Some(n) = target_steal_ns(cpu) {
                        after.store(n, Ordering::Relaxed);
                    }
                    assert_eq!(smp::current(), cpu);
                    assert_eq!(count.fetch_add(1, Ordering::AcqRel), 0);
                    seen.store(start, Ordering::Release);
                }),
            )
            .unwrap();
            assert_eq!(
                entered.load(Ordering::Acquire),
                0,
                "carrier ran inside ThreadLock"
            );
            (target_steal_ns(cpu), clock.now_ns())
        });
        // Let the ordinary scheduler choose when to enter the submitted step.
        while entered.load(Ordering::Acquire) == 0 {
            core::hint::spin_loop();
        }
        let elapsed = entered
            .load(Ordering::Acquire)
            .checked_sub(released)
            .unwrap();
        value("release_enter_ns", elapsed);
        let end = steal.load(Ordering::Acquire);
        if let Some(delta) = before.and_then(|start| end.checked_sub(start))
            && end != u64::MAX
            && delta <= elapsed
        {
            value("release_enter_adjusted_ns", elapsed - delta);
        }
    }
}

fn occupy_cpus(r: &Registry, include_controller: bool) -> Arc<AtomicBool> {
    let pool = r.require::<Arc<dyn Carriers>>();
    let clock = r.require::<Arc<dyn Clock>>();
    let cpus = smp::count();
    let occupied = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(AtomicBool::new(false));
    let controller = smp::current();
    for cpu in (0..cpus).filter(|&cpu| include_controller || cpu != controller) {
        let (arrived, stop) = (occupied.clone(), release.clone());
        pool.dispatch(
            cpu,
            Box::new(move || {
                arrived.fetch_add(1, Ordering::Release);
                while !stop.load(Ordering::Acquire) {
                    // Keep doing work between reschedules during the full gateway
                    // run. A yield-only loop exhausts its bounded timing buffer.
                    if include_controller {
                        for _ in 0..4096 {
                            core::hint::spin_loop();
                        }
                    }
                    carriers::yield_now();
                }
            }),
        )
        .unwrap();
    }
    wait(clock.as_ref(), || {
        occupied.load(Ordering::Acquire) == cpus as usize - usize::from(!include_controller)
    });
    release
}

fn dispatch(r: &Registry, tool: bool) {
    let _manual = tool.then(|| super::manual_fixture(r));
    let activity = tool.then(|| super::d53_events::running(r, "d53-tool").id);
    let pool = r.require::<Arc<dyn Carriers>>();
    let clock = r.require::<Arc<dyn Clock>>();
    let cpus = smp::count();
    let controller = smp::current();
    let release = occupy_cpus(r, false);
    let mut requests = alloc::collections::BTreeSet::new();
    let latencies = counters(32);
    let per_cpu = counters(cpus as usize);
    let done = Arc::new(AtomicUsize::new(0));
    for index in 0..latencies.len() {
        let (latency, counts, timer, done) = (
            latencies.clone(),
            per_cpu.clone(),
            clock.clone(),
            done.clone(),
        );
        let submitted = clock.now_ns();
        let enter = move || {
            let elapsed = timer.now_ns() - submitted;
            counts[smp::current() as usize].fetch_add(1, Ordering::Relaxed);
            latency[index].store(elapsed, Ordering::Relaxed);
            done.fetch_add(1, Ordering::Release);
        };
        if let Some(activity) = &activity {
            let request = r
                .require::<Arc<dyn model_harness::ToolDispatch>>()
                .submit(
                    activity,
                    Box::new(move || {
                        enter();
                        Ok(iface_kernel::CallOutcome::Returned(Vec::new()))
                    }),
                )
                .unwrap();
            let iface_kernel::CallOutcome::Pending(id) = request else {
                panic!("synchronous tool dispatch")
            };
            assert!(requests.insert(id));
        } else {
            pool.dispatch_any(controller, Box::new(enter)).unwrap();
        }
    }
    wait(clock.as_ref(), || {
        done.load(Ordering::Acquire) == latencies.len()
    });
    release.store(true, Ordering::Release);
    for (cpu, n) in per_cpu.iter().enumerate() {
        value(
            &alloc::format!("dispatch_cpu_{cpu}"),
            n.load(Ordering::Acquire),
        );
    }
    for n in latencies.iter() {
        value("submit_enter_ns", n.load(Ordering::Acquire));
    }
}

pub fn cli_gateway(r: &Registry) {
    use alloc::collections::BTreeMap;
    // The web gateway parks between messages, so keep a runnable carrier on
    // the controller CPU as well for the entire command workload.
    let release = occupy_cpus(r, true);
    timing::start(262144);
    r.run("m4-demo");
    release.store(true, Ordering::Release);
    let (events, lost) = timing::finish();
    let mut requests = BTreeMap::new();
    for e in events {
        let (id, stamp) = match e.name {
            "cli.submit" => (e.a, 0),
            "cli.carrier" => (e.a, 1),
            iface_measure::tracepoint::cli::DISPATCH_CPU => (e.b, 2),
            _ => continue,
        };
        let row = requests.entry(id).or_insert([None; 3]);
        assert!(
            row[stamp]
                .replace(if stamp == 2 { e.a } else { e.ns })
                .is_none(),
            "duplicate CLI dispatch record"
        );
    }
    let mut counts = alloc::vec![0u64; smp::count() as usize];
    let mut entered = 0;
    let mut attributed = 0;
    for row in requests.values() {
        if let [Some(sent), Some(start), cpu] = *row {
            // Different virtual CPUs may give an unusable timestamp pair.
            if let Some(elapsed) = start.checked_sub(sent) {
                value("cli_submit_enter_ns", elapsed);
            }
            entered += 1;
            if let Some(cpu) = cpu {
                counts[usize::try_from(cpu).unwrap()] += 1;
                attributed += 1;
            }
        }
    }
    if !requests.is_empty() && entered == requests.len() && attributed == entered && lost == 0 {
        for (cpu, count) in counts.into_iter().enumerate() {
            value(&alloc::format!("cli_dispatch_cpu_{cpu}"), count);
        }
    }
    value("cli_samples", entered as u64);
    if lost != 0 || requests.len() != entered {
        print(format_args!(
            "d53 capture-lost {}\n",
            lost + requests.len() - entered
        ));
    }
    print(format_args!("d53 ok cli-dispatch\n"));
}

struct Recipient {
    clock: Arc<dyn Clock>,
    taken: Arc<[AtomicU64]>,
}

impl Harness for Recipient {
    fn step(&self, input: Input) -> Result<Step, String> {
        let now = self.clock.now_ns();
        for event in &input.events {
            if event.kind == "message" {
                let Value::U64(seq) = event.content else {
                    panic!("unidentified message")
                };
                assert_eq!(
                    self.taken[seq as usize].swap(now, Ordering::AcqRel),
                    0,
                    "duplicate wake"
                );
            }
        }
        Ok(agent_services::system::step(Continuation::Finished))
    }
}

fn burst(r: &Registry, count: usize) {
    let clock = r.require::<Arc<dyn Clock>>();
    let host = r.require::<Arc<dyn HarnessHost>>();
    let acts = r.require::<Arc<dyn Activities>>();
    let taken = counters(count);
    let sink = Recipient {
        clock: clock.clone(),
        taken: taken.clone(),
    };
    let owner = agent_services::system::mount(r, "d53-recipient", Arc::new(sink)).unwrap();
    let sender = super::member(r, "d53-sender");
    let previous = super::ready::manual_claims(acts.as_ref(), false);
    let mut sent = Vec::new();
    for i in 0..count {
        sent.push(clock.now_ns());
        host.send(&sender, &owner, None, Value::U64(i as u64))
            .unwrap();
    }
    wait(clock.as_ref(), || {
        taken.iter().all(|n| n.load(Ordering::Acquire) > 0)
    });
    super::ready::manual_claims(acts.as_ref(), previous);
    for (i, start) in sent.into_iter().enumerate() {
        let end = taken[i].load(Ordering::Acquire);
        value("send_taken_ns", end.checked_sub(start).unwrap());
        print(format_args!("d53 span {i} {start} {end}\n"));
    }
}

pub fn run(r: &Registry) {
    let mode = core::str::from_utf8(r.require::<Arc<dyn BootFiles>>().get("test-d53").unwrap())
        .unwrap()
        .trim();
    timing::start(32768);
    match mode {
        "lock-release" => locked(r),
        "busy-dispatch" => dispatch(r, false),
        "busy-tool" => dispatch(r, true),
        "wake-10" => burst(r, 10),
        "wake-100" => burst(r, 100),
        "observe-events" => super::d53_events::run(r),
        "net-block" => super::d53_io::run(r),
        mode if mode.starts_with("timeline-") => {
            let n = mode[9..].parse().unwrap();
            super::incremental::gateway_rows(r, n);
            value("history_rows", n as u64);
        }
        "transfer-bytes" => {
            print(format_args!(
                "d53 stream-timing {}\n",
                iface_environment::timing::ENABLED as u8
            ));
        }
        "model-delta" => super::model_wire::delta(r),
        mode if mode.starts_with("publish-") => {
            super::d53_storage::publish(r, mode[8..].parse().unwrap())
        }
        mode if mode.starts_with("manifest-") => super::d53_storage::manifest(r, mode[9..].parse().unwrap()),
        other => super::d52_flow::d53_stream(r, other),
    }
    finish_capture();
    print(format_args!("d53 ok {mode}\n"));
}
