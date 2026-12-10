//! A deadline interrupts one CPU and releases the elapsed waits on a carrier.
//! Housekeeping has its own admission flag so a sweep cannot mask a later deadline.
use crate::*;
use agent_runtime::RuntimeError;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use iface_platform::{Carriers, Interrupt};

type ActivityDispatcher = Dispatcher<agent_runtime::contention::Profiled<ActivityState>>;

const PRESSURE_CHECK_INTERVAL_NS: u64 = 100_000_000;

fn maintenance_cpu(cpus: u32) -> u32 {
    if cpus > 1 { cpus - 1 } else { 0 }
}

struct TimerPump {
    activities: Arc<ActivityDispatcher>,
    periodic: Arc<periodic::Periodic>,
    clock: Arc<dyn Clock>,
    carriers: Arc<dyn Carriers>,
    dispatch: Arc<agent_os_activity::CarrierDispatch>,
    receiver: Arc<agent_runtime::WakeReceiver>,
    deadline_work: AtomicBool,
    maintenance: AtomicBool,
    runtime: Arc<Runtime>,
    errors: Arc<dyn SerialDevice>,
    store: Arc<dyn ObjectStore>,
    next_sweep: AtomicU64,
    next_pressure: AtomicU64,
}
// Timer vectors on distinct vCPUs can inspect the installed pump independently.
#[repr(align(64))]
struct PumpSlot(ThreadLock<Option<Arc<TimerPump>>>);
static PUMPS: [PumpSlot; agent_base::smp::MAX_CPUS] =
    [const { PumpSlot(ThreadLock::new(None)) }; agent_base::smp::MAX_CPUS];

pub(super) fn install(
    platform: &PlatformServices,
    submission: Option<agent_runtime::WakeSubmission>,
    activities: Arc<ActivityDispatcher>,
    runtime: Arc<Runtime>,
    periodic: Arc<periodic::Periodic>,
    store: Arc<dyn ObjectStore>,
) -> Arc<dyn iface_event::WakeMeasurements> {
    let clock = platform.clock.clone();
    let now = clock.now_ns();
    let carriers = platform.carriers.clone();
    let serial = platform.serial.clone();
    let errors = serial.clone();
    let maintenance_errors = serial.clone();
    let receiver = runtime.enable_wake_receiver(
        carriers.clone(),
        cpu_count() as usize,
        || {
            // The BSP boot thread can be publishing the next group. Its slot
            // is omitted by yield_to_ready, so include it at quantum expiry.
            if agent_base::smp::current() == 0 {
                agent_base::carriers::yield_now();
            } else {
                agent_base::carriers::yield_to_ready();
            }
        },
        submission,
        move |failure| {
            let (kind, detail) = match failure {
                agent_runtime::WakeFailure::Admission(error) => {
                    ("wake-admission-failed", alloc::format!("{error:?}"))
                }
                agent_runtime::WakeFailure::Execution { activity, error } => (
                    "wake-execution-failed",
                    alloc::format!("activity={activity:?} error={error}"),
                ),
            };
            let line = alloc::format!(
                "{kind} {detail}\nterminal-timing {}\n",
                serde_json::json!({"kind": kind, "error": detail})
            );
            let _ = errors.write(line.as_bytes());
        },
    );
    #[cfg(target_os = "none")]
    {
        // A real Ready record is already in the scheduler. Signal a single
        // sleeping submission service so no publisher allocates a carrier stack.
        let bell = Arc::new(agent_base::carriers::Event::new());
        let waiting = bell.clone();
        let worker = Arc::downgrade(&receiver);
        if carriers
            .dispatch_service(
                0,
                Box::new(move || {
                    loop {
                        let observed = waiting.generation();
                        let Some(receiver) = worker.upgrade() else {
                            break;
                        };
                        receiver.retry_pending();
                        drop(receiver);
                        waiting.wait(observed);
                    }
                }),
            )
            .is_ok()
        {
            receiver.enable_prepared_wakes(Arc::new(move || {
                bell.signal();
            }));
        }
    }
    let dispatch = activities.enable_carriers(
        carriers.clone(),
        cpu_count() as usize,
        || {
            // A completed continuation can claim the next one on this stack
            // when there is no other runnable carrier on the CPU.
            agent_base::carriers::yield_to_ready();
        },
        move |error| {
            let _ = serial.write(alloc::format!("activity executor failed {error}\n").as_bytes());
        },
    );
    receiver.enable_executor_dispatch();
    let pump = Arc::new(TimerPump {
        activities: activities.clone(),
        periodic,
        clock,
        runtime,
        errors: maintenance_errors,
        store,
        next_pressure: AtomicU64::new(now),
        next_sweep: AtomicU64::new(now.saturating_add(IDLE_NS)),
        carriers,
        dispatch,
        receiver: receiver.clone(),
        deadline_work: AtomicBool::new(false),
        maintenance: AtomicBool::new(false),
    });
    for slot in &PUMPS[..cpu_count() as usize] {
        slot.0.with(|p| *p = Some(pump.clone()));
    }
    agent_base::apic::observe_timer(tick).expect("deferred activity timers");
    receiver
}

impl TimerPump {
    fn report_reclaim_error(&self, phase: &str, error: RuntimeError) {
        let line = alloc::format!("runtime-reclaim-failed phase={phase} error={error:?}\n");
        let _ = self.errors.write(line.as_bytes());
    }

    fn submit_deadlines(self: &Arc<Self>, cpu: CpuId, observed: u64) {
        if (!self.activities.timer_due(observed) && !self.periodic.due(observed))
            || self.deadline_work.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let work = self.clone();
        if self
            .carriers
            .dispatch(
                cpu,
                Box::new(move || {
                    let now = work.clock.now_ns();
                    if work.activities.timer_due(now) {
                        work.activities.release_timers(now, observed);
                    }
                    work.periodic.release(now);
                    work.deadline_work.store(false, Ordering::Release);
                    let now = work.clock.now_ns();
                    if work.activities.timer_due(now) {
                        work.activities.retry_elapsed(now);
                    }
                }),
            )
            .is_err()
        {
            self.deadline_work.store(false, Ordering::Release);
            self.activities.retry_elapsed(self.clock.now_ns());
        }
    }

    fn submit_maintenance(self: &Arc<Self>, now: u64) {
        let sweep = now >= self.next_sweep.load(Ordering::Acquire);
        let pressure_due = now >= self.next_pressure.load(Ordering::Relaxed);
        if !(sweep || pressure_due) || self.maintenance.swap(true, Ordering::AcqRel) {
            return;
        }
        // Keep bounded idle and pressure sweeps off the boot CPU when the
        // machine has another online carrier.
        let cpu = maintenance_cpu(cpu_count());
        let work = self.clone();
        if self
            .carriers
            .dispatch(
                cpu,
                Box::new(move || {
                    work.store.sweep_pin_releases();
                    if sweep {
                        work.next_sweep.store(
                            work.clock.now_ns().saturating_add(IDLE_NS),
                            Ordering::Release,
                        );
                        if let Some(env) = work.runtime.environments() {
                            env.reap_ended_callers();
                        }
                        if let Err(error) = work.runtime.reclaim_idle() {
                            work.report_reclaim_error("idle", error);
                        }
                    }
                    if pressure_due {
                        if work.runtime.under_image_pressure() {
                            if let Err(error) = work.runtime.reclaim_pressure() {
                                work.report_reclaim_error("pressure", error);
                            }
                        }
                        // Pressure checks include an allocator snapshot. Keep
                        // them off the boot CPU and rate-limit them even when
                        // the system is below the high watermark.
                        work.next_pressure.store(
                            work.clock
                                .now_ns()
                                .saturating_add(PRESSURE_CHECK_INTERVAL_NS),
                            Ordering::Release,
                        );
                    }
                    work.maintenance.store(false, Ordering::Release);
                }),
            )
            .is_err()
        {
            self.maintenance.store(false, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::maintenance_cpu;

    #[test]
    fn maintenance_uses_a_non_boot_cpu_when_available() {
        assert_eq!(maintenance_cpu(8), 7);
        assert_eq!(maintenance_cpu(2), 1);
        assert_eq!(maintenance_cpu(1), 0);
    }
}

fn tick(interrupt: Interrupt) {
    PUMPS[interrupt.cpu as usize].0.with(|slot| {
        let pump = slot.as_ref().expect("installed timer pump");
        pump.dispatch.retry_refused();
        pump.receiver.retry_pending();
        let now = pump.clock.now_ns();
        pump.submit_deadlines(interrupt.cpu, now);
        if interrupt.cpu == 0 {
            pump.submit_maintenance(now);
        }
    });
}
