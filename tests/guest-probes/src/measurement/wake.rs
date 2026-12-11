//! Keep serial output and aggregation outside timed intervals.
use agent_assembly::Registry;
use agent_base::{
    apic::{self, LocalCpu},
    carriers, machine, timing,
};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use iface_activity::{Activities, EndState, ResumeState, Start, State, WaitCondition};
use iface_block::ScratchDisk;
use iface_object::{ObjectId, ObjectVersion};
use iface_platform::{BootConfig, Carriers, Clock, Interrupt, Interrupts};

const TIMER: u8 = 1;
const DEVICE: u8 = 2;
static ARMED: AtomicU8 = AtomicU8::new(0);
static DEADLINE: AtomicU64 = AtomicU64::new(0);
static OBSERVED: AtomicU64 = AtomicU64::new(0);
static ENTERED: AtomicU64 = AtomicU64::new(0);
static RAN: AtomicU64 = AtomicU64::new(0);

fn observe(irq: Interrupt) {
    let mode = ARMED.load(Ordering::Acquire);
    if mode == 0 || irq.cpu != 0 {
        return;
    }
    let now = LocalCpu.now_ns();
    if (mode == TIMER
        && (irq.vector != apic::TIMER_VECTOR || now < DEADLINE.load(Ordering::Acquire)))
        || (mode == DEVICE && irq.vector == apic::TIMER_VECTOR)
    {
        return;
    }
    if ARMED
        .compare_exchange(mode, 0, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    OBSERVED.store(now, Ordering::Release);
    LocalCpu
        .dispatch(
            0,
            Box::new(|| RAN.store(LocalCpu.now_ns(), Ordering::Release)),
        )
        .unwrap();
}

fn probe_start() {
    OBSERVED.store(0, Ordering::Relaxed);
    ENTERED.store(0, Ordering::Relaxed);
    RAN.store(0, Ordering::Relaxed);
    timing::start(512);
}
struct Row {
    name: &'static str,
    gap: u64,
    origin: u64,
    submit: u64,
    observed: u64,
    queued: u64,
    sent: u64,
    wake: u64,
    enter: u64,
    ran: u64,
    device: u64,
}
fn finish(name: &'static str, gap: u64, origin: u64, submit: u64, cpu: u32) -> Row {
    carriers::idle_until(|| RAN.load(Ordering::Acquire) != 0);
    let (events, lost) = timing::finish();
    assert_eq!(lost, 0, "wake trace overflow");
    let observed = OBSERVED.load(Ordering::Acquire);
    let point = |k, since| {
        events
            .iter()
            .find(|e| e.name == k && e.ns >= since && (k == "block.irq" || e.a == u64::from(cpu)))
            .map_or(0, |e| e.ns)
    };
    let queued = point("carrier.enqueue", submit.max(observed));
    let sent = point("carrier.ipi", queued);
    let device = point("block.irq", origin);
    if name == "device" {
        assert!(
            device != 0 && device <= observed,
            "expected an acknowledged disk IRQ"
        );
    }
    Row {
        name,
        gap,
        origin,
        submit,
        observed,
        queued,
        sent,
        wake: point("cpu.wake", sent.max(queued)),
        enter: ENTERED.load(Ordering::Acquire),
        ran: RAN.load(Ordering::Acquire),
        device,
    }
}
fn resume() -> ResumeState {
    ResumeState::System {
        step: 1,
        saved: Vec::new(),
    }
}
fn dispatch_activity(activities: &Arc<dyn Activities>, id: &ObjectId, cpu: u32) -> u64 {
    let activities = activities.clone();
    let id = id.clone();
    let submit = LocalCpu.now_ns();
    LocalCpu
        .dispatch(
            cpu,
            Box::new(move || {
                ENTERED.store(LocalCpu.now_ns(), Ordering::Release);
                let activity = activities.next(cpu).expect("ready activity");
                assert_eq!(activity.id, id);
                RAN.store(LocalCpu.now_ns(), Ordering::Release);
            }),
        )
        .unwrap();
    submit
}
pub(super) fn run(r: &Registry) {
    assert!(agent_base::smp::count() >= 2);
    machine::print(format_args!(
        "wake-clock {}\n",
        if apic::has_tsc_deadline() {
            "tsc-deadline"
        } else {
            "apic-oneshot"
        }
    ));
    let n = r
        .require::<Arc<dyn BootConfig>>()
        .get("WAKE_SAMPLES")
        .unwrap_or("128")
        .parse::<usize>()
        .unwrap();
    assert!((1..=1024).contains(&n));
    let vectors = core::iter::once(apic::TIMER_VECTOR).chain(agent_base::virtio::completion_vectors());
    apic::observe_vectors(vectors, observe).unwrap();
    let disk = &r.require::<ScratchDisk>().0;
    let mut sector = [0; 512];
    let act = r.require::<Arc<dyn Activities>>();
    let previous = act.set_manual_claims(true);
    let object = |kind: &str| ObjectId {
        kind: kind.into(),
        random: 1,
    };
    let id = act
        .create(Start {
            agent: object("agent"),
            program: ObjectVersion {
                id: object("program"),
                version: 1,
            },
            environment: object("environment"),
            input: None,
            cause: None,
            parent: None,
            resume: resume(),
        })
        .unwrap();
    let mut rows = Vec::new();
    for (name, cpu) in [("local", 0), ("remote", 1)] {
        for _ in 0..n {
            probe_start();
            let ready = LocalCpu.now_ns();
            act.ready(&id).unwrap();
            let submit = dispatch_activity(act, &id, cpu);
            rows.push(finish(name, 0, ready, submit, cpu));
        }
    }
    for gap in [
        10_000,
        50_000,
        100_000,
        500_000,
        1_000_000,
        10_000_000,
        100_000_000,
    ] {
        for _ in 0..n {
            probe_start();
            let deadline = LocalCpu.now_ns() + gap;
            DEADLINE.store(deadline, Ordering::Release);
            ARMED.store(TIMER, Ordering::Release);
            LocalCpu.wake_at(0, deadline).unwrap();
            rows.push(finish("deadline", gap, deadline, deadline, 0));
        }
    }
    for gap in [10_000, 1_000_000, 100_000_000] {
        for _ in 0..n {
            probe_start();
            let deadline = LocalCpu.now_ns() + gap;
            act.wait(
                &id,
                resume(),
                WaitCondition::Timer {
                    deadline_ns: deadline,
                },
            )
            .unwrap();
            carriers::idle_until(|| matches!(act.get(&id).unwrap().state, State::Ready));
            let submit = dispatch_activity(act, &id, 0);
            rows.push(finish("activity", gap, deadline, submit, 0));
        }
    }
    act.finish(&id, EndState::Completed(None)).unwrap();
    for _ in 0..n {
        probe_start();
        let start = LocalCpu.now_ns();
        ARMED.store(DEVICE, Ordering::Release);
        disk.read_blocks(0, &mut sector).unwrap();
        rows.push(finish("device", 0, start, start, 0));
    }
    for v in rows {
        machine::print(format_args!(
            "wake {} {} {} {} {} {} {} {} {} {} {}\n",
            v.name,
            v.gap,
            v.origin,
            v.submit,
            v.observed,
            v.queued,
            v.sent,
            v.wake,
            v.enter,
            v.ran,
            v.device
        ));
    }
    act.set_manual_claims(previous);
    machine::print(format_args!("bench-wake: ok\n"));
}
