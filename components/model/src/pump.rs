//! Admission and device interrupts schedule bounded I/O on a carrier.
use crate::poll_state::PollState;
use agent_assembly::Registry;
use agent_base::{carriers::Event, sync::ThreadLock};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering};
use iface_model::ModelControl;
use iface_platform::{Carriers, Clock, Locked};

struct Pump {
    control: Arc<dyn ModelControl>,
    carriers: Arc<dyn Carriers>,
    lanes: Vec<PollState>,
    next: AtomicUsize,
}
static PUMP: ThreadLock<Option<Arc<Pump>>> = ThreadLock::new(None);
static TIMER_CHANGED: Event = Event::new();

pub(super) fn timer_changed() {
    TIMER_CHANGED.signal();
}

pub(super) fn install(r: &Registry) {
    PUMP.with(|slot| {
        *slot = Some(Arc::new(Pump {
            control: Arc::clone(r.require()),
            carriers: Arc::clone(r.require()),
            lanes: (0..agent_base::smp::count().max(1))
                .map(|_| PollState::default())
                .collect(),
            next: AtomicUsize::new(0),
        }))
    });
    agent_base::apic::observe_interrupts(schedule).expect("model I/O interrupts");
    let control = r.require::<Arc<dyn ModelControl>>().clone();
    let clock = r.require::<Arc<dyn Clock>>().clone();
    r.require::<Arc<dyn Carriers>>()
        .dispatch_service(0, Box::new(move || poll_deadlines(&*control, &*clock)))
        .expect("model I/O deadline service");
}
// Once the last exchange enters backoff, every CPU can park. A carrier
// deadline wakes this service even when there are no further device interrupts.
fn poll_deadlines(control: &dyn ModelControl, clock: &dyn Clock) {
    loop {
        let generation = TIMER_CHANGED.generation();
        match control.next_poll_ns() {
            None => {
                TIMER_CHANGED.wait(generation);
            }
            Some(at) if clock.now_ns() < at => {
                TIMER_CHANGED.wait_until_ns(generation, at);
            }
            Some(at) => {
                if !matches!(control.poll(), Ok(true)) && control.next_poll_ns() == Some(at) {
                    // A metered dispatcher can already own the due work.
                    TIMER_CHANGED.wait(generation);
                }
            }
        }
    }
}
// Poll on a fresh carrier stack. Model submission and context writes
// can both happen deep inside a Harness step. A TLS handshake needs its
// own stack even when starting a nonblocking exchange.
pub(super) fn admitted() {
    let pump = PUMP.with(|p| p.as_ref().unwrap().clone());
    let width = pump.control.poll_width().min(pump.lanes.len());
    if width > 0 {
        let lane = pump.next.fetch_add(1, Ordering::Relaxed) % pump.lanes.len();
        enqueue(&pump, lane, true);
    }
}
fn schedule() {
    let pump = PUMP.with(|p| p.as_ref().unwrap().clone());
    let width = pump.control.poll_width().min(pump.lanes.len());
    if width > 0 {
        let cpu = agent_base::smp::current() as usize;
        // Device interrupts on the boot CPU also service the first lane.
        let lane = (cpu + pump.lanes.len() - 1) % pump.lanes.len();
        if lane < width {
            enqueue(&pump, lane, false);
        } else if cpu == 0 {
            enqueue(&pump, 0, false);
        }
    }
}
fn enqueue(pump: &Arc<Pump>, lane: usize, ready: bool) {
    if !pump.lanes[lane].reserve(ready) {
        return;
    }
    let cpu = ((lane + 1) % pump.lanes.len()) as u32;
    let work = pump.clone();
    if pump
        .carriers
        .dispatch_any(
            cpu,
            Box::new(move || {
                if agent_base::timing::active() {
                    agent_base::timing::mark(
                        "pump.carrier",
                        lane as u64,
                        u64::from(agent_base::smp::current()),
                    );
                }
                work.lanes[lane].begin();
                let mut exhausted = true;
                for _ in 0..8 {
                    if !matches!(work.control.poll(), Ok(true)) {
                        exhausted = false;
                        break;
                    }
                }
                if (work.lanes[lane].release() || exhausted) && work.control.poll_width() != 0 {
                    enqueue(&work, lane, false);
                }
            }),
        )
        .is_err()
    {
        pump.lanes[lane].release();
    }
}
