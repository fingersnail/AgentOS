//! IRQs publish readiness after acknowledgement. One pinned carrier per CPU
//! delivers these level-triggered hints using the original CPU and vector.
use super::TIMER_VECTOR;
use crate::{
    carriers, smp,
    sync::{CacheLine, InstallSlot, ThreadLock},
};
use core::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering::*};
use iface_platform::{Interrupt, InterruptHandler, Locked, PlatformError};

#[derive(Clone, Copy)]
enum Observer {
    Poll(fn()),
    Vector(InterruptHandler),
}

const SLOTS: usize = u16::BITS as usize;
static OBSERVERS: [InstallSlot<Observer>; SLOTS] = [const { InstallSlot::new() }; SLOTS];
static SUBSCRIBERS: [AtomicU16; 256] = [const { AtomicU16::new(0) }; 256];
struct Routes {
    network: [bool; 256],
    pollers: u16,
}
static ROUTES: ThreadLock<Routes> = ThreadLock::new(Routes {
    network: [false; 256],
    pollers: 0,
});

fn install(observer: Observer) -> Result<u16, PlatformError> {
    OBSERVERS
        .iter()
        .position(|slot| slot.install(observer))
        .map(|i| 1 << i)
        .ok_or(PlatformError::Busy)
}
fn callbacks(mut mask: u16) -> impl Iterator<Item = Observer> {
    core::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let slot = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        Some(OBSERVERS[slot].get().unwrap())
    })
}

/// Coalesced work on this CPU's reserved interrupt worker. Scheduling needs
/// neither a free carrier slot nor a future device or timer interrupt.
pub struct DeferredPoll(u16);

impl DeferredPoll {
    pub fn register(poll: fn()) -> Result<Self, PlatformError> {
        install(Observer::Poll(poll)).map(Self)
    }

    pub fn schedule(&self) {
        self.schedule_on(smp::current());
    }

    /// Post CPU-independent work to a parked peer if one is available.
    /// Publication uses the selected worker's usual generation and doorbell.
    pub fn schedule_on_idle(&self) {
        let here = smp::current();
        let count = smp::count();
        let cpu = (1..count)
            .map(|distance| (here + distance) % count)
            .find(|&cpu| crate::wake::halted(cpu) && !crate::wake::carrier_requested(cpu))
            .unwrap_or(here);
        self.schedule_on(cpu);
    }

    fn schedule_on(&self, cpu: u32) {
        let lane = &PENDING[cpu as usize].0;
        if lane.deferred.fetch_or(self.0, AcqRel) == 0 {
            lane.ready.signal();
        }
    }
}

fn subscribe(vector: u8, mask: u16) {
    SUBSCRIBERS[usize::from(vector)].fetch_or(mask, Release);
}

/// Poll network transports on their device interrupts and on timer deadlines.
pub fn observe_interrupts(observer: fn()) -> Result<(), PlatformError> {
    let mask = install(Observer::Poll(observer))?;
    ROUTES.with(|routes| {
        routes.pollers |= mask;
        for (vector, &active) in routes.network.iter().enumerate() {
            if active {
                subscribe(vector as u8, mask);
            }
        }
        subscribe(TIMER_VECTOR, mask);
    });
    Ok(())
}
pub(crate) fn network_vector(vector: u8) {
    ROUTES.with(|routes| {
        routes.network[usize::from(vector)] = true;
        subscribe(vector, routes.pollers);
    });
}

/// Subscribe one callback to the selected vectors using one observer slot.
pub fn observe_vectors(
    vectors: impl IntoIterator<Item = u8>,
    observer: InterruptHandler,
) -> Result<(), PlatformError> {
    let mut vectors = vectors.into_iter();
    let Some(first) = vectors.next() else { return Ok(()) };
    let mask = install(Observer::Vector(observer))?;
    subscribe(first, mask);
    for vector in vectors {
        subscribe(vector, mask);
    }
    Ok(())
}

pub fn observe_timer(observer: InterruptHandler) -> Result<(), PlatformError> {
    observe_vectors([TIMER_VECTOR], observer)
}

struct Pending {
    deferred: AtomicU16,
    vectors: [AtomicU32; 8],
    callbacks: [AtomicU16; 256],
    deliveries: [AtomicU64; 256],
    ready: carriers::Event,
}
static PENDING: [CacheLine<Pending>; smp::MAX_CPUS] = [const {
    CacheLine(Pending {
        deferred: AtomicU16::new(0),
        vectors: [const { AtomicU32::new(0) }; 8],
        callbacks: [const { AtomicU16::new(0) }; 256],
        deliveries: [const { AtomicU64::new(0) }; 256],
        ready: carriers::Event::new(),
    })
}; smp::MAX_CPUS];

pub(super) fn post(cpu: u32, vector: u8, deliver: bool) {
    let index = usize::from(vector);
    let mask = SUBSCRIBERS[index].load(Acquire);
    if mask == 0 && !deliver {
        return;
    }
    let lane = &PENDING[cpu as usize].0;
    let first = deliver && lane.deliveries[index].fetch_add(1, Release) == 0;
    let notify = mask != 0 && lane.callbacks[index].fetch_or(mask, AcqRel) == 0;
    if (first || notify) && lane.vectors[index / 32].fetch_or(1 << (index % 32), Release) == 0 {
        // The worker takes the whole group. Its first new vector after the
        // exchange advances the event generation again.
        lane.ready.signal();
    }
}

fn run() -> ! {
    let cpu = smp::current();
    let lane = &PENDING[cpu as usize].0;
    loop {
        let generation = lane.ready.generation();
        for (group, pending) in lane.vectors.iter().enumerate() {
            if pending.load(Acquire) == 0 {
                continue;
            }
            let mut vectors = pending.swap(0, Acquire);
            while vectors != 0 {
                let index = group * 32 + vectors.trailing_zeros() as usize;
                vectors &= vectors - 1;
                let irq = Interrupt {
                    cpu,
                    vector: index as u8,
                };
                for observer in callbacks(lane.callbacks[index].swap(0, AcqRel)) {
                    #[cfg(feature = "diagnostics")]
                    if irq.vector == smp::WAKE_VECTOR {
                        crate::cpu_measure::ipi_observer(cpu);
                    }
                    match observer {
                        Observer::Poll(f) => f(),
                        Observer::Vector(f) => f(irq),
                    }
                }
                // Observers consume coalesced device readiness first. Public
                // callbacks run once per delivered occurrence on this worker.
                let count = lane.deliveries[index].swap(0, Acquire);
                if count != 0 {
                    let Some(super::Handler::Worker(handler)) = super::HANDLERS[index].get() else {
                        unreachable!()
                    };
                    for _ in 0..count {
                        handler(irq);
                    }
                }
            }
        }
        let deferred = lane.deferred.swap(0, AcqRel);
        if deferred != 0 {
            for observer in callbacks(deferred) {
                if let Observer::Poll(poll) = observer {
                    poll();
                }
            }
            // A poll can queue itself again while public slots are full.
            // Let a runnable carrier release a slot even with the quantum off.
            if lane.deferred.load(Acquire) != 0 {
                carriers::yield_now();
            }
        }
        lane.ready.wait(generation);
    }
}

pub(crate) fn start_observers() {
    for cpu in 0..smp::count() {
        carriers::start_interrupt_worker(cpu, run);
    }
}
