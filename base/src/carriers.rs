use crate::{apic::LocalCpu, memory::CarrierStack, sync::IrqSpinLock, traps::TrapFrame};
use alloc::boxed::Box;
use core::mem::size_of;
use iface_platform::{Carriers, CpuId, Locked, PlatformError};

mod event;
pub use event::Event;
mod registration;

mod queue;
pub use queue::CAPACITY;
use queue::{Fifo, Submission};

type Step = Box<dyn FnOnce() + Send>;

struct Carrier {
    stack: CarrierStack,
    frame: usize,
    step: Option<Step>,
    movable: bool,
    retired: bool,
    submission: Submission,
    waiting: Option<event::Wait>,
}

// Slot zero is the boot thread. Only runnable steps consume a guarded stack.
// A retired stack is reclaimed when we are executing on a different stack.
struct Scheduler {
    current: usize,
    boot_frame: usize,
    ready: Fifo,
    asleep: Fifo,
    retired: u64,
    movable: usize,
    slots: [Option<Carrier>; CAPACITY + 1],
}

static STATES: [IrqSpinLock<Scheduler>; crate::smp::MAX_CPUS] = [const {
    crate::sync::irq_lock!(
        Scheduler {
            current: 0,
            boot_frame: 0,
            ready: Fifo::new(),
            asleep: Fifo::new(),
            retired: 0,
            movable: 0,
            slots: [const { None }; CAPACITY + 1],
        },
        switch
    )
}; crate::smp::MAX_CPUS];
static MOVABLE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
// Busy publishers rotate from their own CPU without a shared dispatch cursor.
static NEXT_BUSY: [crate::sync::CacheLine<core::sync::atomic::AtomicU32>; crate::smp::MAX_CPUS] =
    [const { crate::sync::CacheLine(core::sync::atomic::AtomicU32::new(0)) }; crate::smp::MAX_CPUS];
static JOBS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static WAITERS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
use core::sync::atomic::Ordering;

fn local() -> &'static IrqSpinLock<Scheduler> {
    &STATES[crate::smp::current() as usize]
}

impl Scheduler {
    fn free_slot(&self) -> Option<usize> {
        self.slots[..CAPACITY].iter().position(Option::is_none)
    }

    fn claim_movable(&mut self, cpu: usize, slot: usize) {
        if slot == 0 {
            return;
        }
        let carrier = self.slots[slot - 1].as_mut().unwrap();
        if core::mem::take(&mut carrier.movable) {
            #[cfg(feature = "workload-trace")]
            crate::wake_trace::reserved(carrier.stack.top(), cpu);
            self.movable -= 1;
            if self.movable == 0 {
                MOVABLE.fetch_and(!(1 << cpu), Ordering::Release);
            }
        }
    }
    fn wake_sleepers(&mut self) {
        let mut deadline = u64::MAX;
        for _ in 0..self.asleep.len {
            let slot = self.asleep.pop().unwrap();
            let carrier = self.slots[slot - 1].as_mut().unwrap();
            let condition = carrier.waiting.unwrap();
            if !condition.ready() {
                deadline = deadline.min(condition.deadline);
                self.asleep.push(slot);
            } else {
                carrier.waiting = None;
                self.ready.push(slot);
            }
        }
        crate::apic::wait_timer_at(deadline);
    }

    fn next_ready(&mut self) -> usize {
        let slots = &self.slots;
        let kind = |slot: usize| {
            slot.checked_sub(1)
                .and_then(|i| slots[i].as_ref())
                .map(|carrier| carrier.submission)
        };
        self.ready.next_ready(kind(self.current), kind)
    }

    fn switch(&mut self, frame: *mut TrapFrame) -> *mut TrapFrame {
        self.wake_sleepers();
        let cpu = crate::smp::current() as usize;
        if self.current == 0 {
            self.boot_frame = frame.addr();
            if cpu == 0 {
                self.ready.push(0);
            }
        } else {
            let carrier = self.slots[self.current - 1].as_mut().unwrap();
            carrier.frame = frame.addr();
            if !carrier.retired {
                if carrier.waiting.is_some_and(|condition| !condition.ready()) {
                    self.asleep.push(self.current);
                } else {
                    carrier.waiting = None;
                    self.ready.push(self.current);
                }
            }
        }
        let mut next = self.next_ready();
        if next == 0
            && BOOT_IDLE[cpu].load(Ordering::Relaxed)
            && self.slots.iter().flatten().any(|c| c.step.is_some())
        {
            if let Some(worker) = self.ready.pop() {
                self.ready.push(0);
                next = worker;
            }
        }
        let addr = if next == 0 {
            self.boot_frame
        } else {
            self.slots[next - 1].as_ref().unwrap().frame
        };
        if self.current != next {
            crate::cpu_measure::switched(cpu);
            crate::timing::mark("carrier.switch", self.current as u64, next as u64);
        }
        self.claim_movable(cpu, next);
        self.current = next;
        addr as *mut TrapFrame
    }
}

impl Carriers for LocalCpu {
    fn dispatch(&self, cpu: CpuId, step: Step) -> Result<(), PlatformError> {
        dispatch(cpu, step, None)
    }
    fn dispatch_any(&self, preferred: CpuId, step: Step) -> Result<(), PlatformError> {
        submit(preferred, step, None, Submission::Movable)
    }
    fn dispatch_service(&self, preferred: CpuId, step: Step) -> Result<(), PlatformError> {
        submit(preferred, step, None, Submission::DeviceService)
    }
}

/// A device caller on the interrupt worker must poll its own completion.
pub fn on_interrupt_worker() -> bool {
    crate::smp::running_slot(crate::smp::current() as usize) == CAPACITY + 1
}

pub(crate) fn start_interrupt_worker(cpu: CpuId, run: fn() -> !) {
    submit(
        cpu,
        Box::new(move || run()),
        None,
        Submission::InterruptWorker,
    )
    .expect("reserved interrupt carrier");
}

pub(crate) fn dispatch(
    cpu: CpuId,
    step: Step,
    published: Option<fn(CpuId)>,
) -> Result<(), PlatformError> {
    submit(cpu, step, published, Submission::Pinned)
}

fn submit(
    preferred: CpuId,
    step: Step,
    published: Option<fn(CpuId)>,
    submission: Submission,
) -> Result<(), PlatformError> {
    let movable = matches!(submission, Submission::Movable | Submission::DeviceService);
    let count = crate::smp::count();
    if preferred >= count {
        return Err(PlatformError::InvalidCpu);
    }
    let here = crate::smp::current();
    let broadcasts = crate::timing::active().then(crate::smp::broadcasts);
    reap_local();
    let stack = CarrierStack::take(preferred as usize).ok_or(PlatformError::Busy)?;
    let sp = stack.top() - 8; // SysV entry alignment
    let addr = (sp - size_of::<TrapFrame>()) & !15;
    // FXRSTOR reads the entire saved register image, including XMM registers.
    const FXSAVE_BYTES: usize = 512;
    unsafe {
        let fx = (addr - FXSAVE_BYTES) as *mut u8;
        core::ptr::write_bytes(fx, 0, FXSAVE_BYTES);
        fx.cast::<u16>().write(0x037f);
        fx.add(24).cast::<u32>().write(0x1f80);
        (addr as *mut TrapFrame).write(TrapFrame {
            gp: [0; 15],
            vector: 0,
            error: 0,
            rip: carrier_entry as *const () as u64,
            cs: 8,
            rflags: 0x202,
            rsp: sp as u64,
            ss: 16,
        });
    }
    if let Some(before) = broadcasts {
        crate::timing::mark(crate::timing::tracepoint::mm::STACK_ZEROED_BYTES, FXSAVE_BYTES as u64, 0);
        crate::timing::mark(
            crate::timing::tracepoint::sched::DISPATCH_BROADCASTS,
            crate::smp::broadcasts().wrapping_sub(before) as u64,
            0,
        );
    }
    // The initialized context can run anywhere. Select its destination just before
    // publication and finish posting all wakes before a local interrupt can
    // switch the publisher away (including our own reschedule IPI).
    let _irq = crate::sync::IrqGuard::new();
    let cpu = if movable {
        let available = |cpu| !crate::wake::carrier_requested(cpu);
        let awake = |cpu| !crate::wake::in_hlt(cpu) && available(cpu);
        // Ordinary work can start on a parked CPU while the preferred CPU
        // finishes its current step. Device polls can hand off directly from
        // the interrupt worker through the preferred CPU's ready queue.
        let idle = match submission {
            Submission::Movable => (0..count)
                .map(|i| (preferred + i) % count)
                .find(|&cpu| crate::wake::halted(cpu) && available(cpu)),
            _ => None,
        };
        if let Some(cpu) = idle {
            cpu
        } else if awake(preferred) {
            preferred
        } else if awake(here) {
            here
        } else {
            let offset = NEXT_BUSY[here as usize].0.fetch_add(1, Ordering::Relaxed);
            let first = (here + offset % count) % count;
            let mut candidates = (0..count).map(|i| (first + i) % count);
            candidates
                .clone()
                .find(|&c| awake(c))
                .or_else(|| candidates.find(|&c| available(c)))
                .unwrap_or(first)
        }
    } else {
        preferred
    };
    let mut carrier = Some(Carrier {
        stack,
        frame: addr,
        step: Some(step),
        movable,
        retired: false,
        submission,
        waiting: None,
    });
    let enqueue = |cpu: CpuId| {
        #[cfg(feature = "diagnostics")]
        let was_busy = movable && !crate::wake::halted(cpu);
        let result = STATES[cpu as usize].with(|state| {
            // The permanent interrupt worker has its own slot. All ordinary
            // publishers and stealing peers retain the full public capacity.
            let slot = if submission == Submission::InterruptWorker {
                assert!(state.slots[CAPACITY].is_none());
                CAPACITY
            } else {
                state.free_slot()?
            };
            state.slots[slot] = carrier.take();
            state.ready.push(slot + 1);
            if movable {
                state.movable += 1;
                // Pair with the final search after a prospective helper publishes
                // its parked flag. The queue is protected by the donor lock.
                MOVABLE.fetch_or(1 << cpu, Ordering::SeqCst);
            }
            if matches!(submission, Submission::Pinned | Submission::Movable) {
                JOBS.fetch_add(1, Ordering::Release);
            }
            if let Some(stamp) = published {
                stamp(cpu);
            }
            crate::timing::mark("carrier.enqueue", cpu.into(), 0);
            #[cfg(feature = "workload-trace")]
            crate::wake_trace::enqueue(cpu, sp + 8);
            Some((crate::wake::request_carrier(cpu), state.movable > 1))
        });
        #[cfg(feature = "diagnostics")]
        if result.is_some() && was_busy {
            crate::cpu_measure::busy_dispatch(cpu);
        }
        result
    };
    let (cpu, (notify, backlog)) =
        submission.place(cpu, count, enqueue).ok_or(PlatformError::Busy)?;
    let mut targets = 0;
    if notify && (cpu != here || !crate::apic::in_irq(here)) {
        targets |= 1 << cpu;
    }
    if backlog
        && (!notify || !crate::wake::halted(cpu))
        && MOVABLE.load(Ordering::Relaxed) & (1 << cpu) != 0
    {
        // A single fresh step can run on its awake destination. Recruit an
        // additional CPU once there are unstarted steps for both of them.
        if let Some(helper) = (1..count)
            .map(|i| (cpu + i) % count)
            .find(|&i| crate::wake::halted(i) && crate::wake::request_carrier(i))
        {
            targets |= 1 << helper;
        }
    }
    if targets != 0 {
        let _sample = (targets & !(1 << here) != 0)
            .then(|| crate::profile::enter(crate::profile::Service::RemoteWake));
        crate::timing::mark("carrier.ipi", cpu.into(), 0);
        crate::wake::notify(targets);
    }
    Ok(())
}

extern "C" fn carrier_entry() -> ! {
    let step = local().with(|s| {
        let carrier = s.slots[s.current - 1].as_mut().unwrap();
        #[cfg(feature = "workload-trace")]
        crate::wake_trace::mark(
            crate::wake_trace::Kind::Claim,
            carrier.stack.top() as u64,
            0,
        );
        carrier.step.take().unwrap()
    });
    step();
    let last = local().with(|s| {
        let carrier = s.slots[s.current - 1].as_mut().unwrap();
        carrier.retired = true;
        let counted = matches!(carrier.submission, Submission::Pinned | Submission::Movable);
        s.retired |= 1 << (s.current - 1);
        RETIRED[crate::smp::current() as usize].store(true, Ordering::Release);
        counted && JOBS.fetch_sub(1, Ordering::SeqCst) == 1
    });
    if last {
        let waiting = WAITERS.load(Ordering::SeqCst) & !(1 << crate::smp::current());
        if waiting != 0 {
            crate::wake::notify(waiting);
        }
    }
    yield_now();
    unreachable!("retired carrier resumed")
}

/// Sample the target state before a cross-CPU diagnostic stimulus.
#[cfg(feature = "diagnostics")]
pub fn target_state(cpu: CpuId) -> (bool, bool) {
    assert!(cpu < crate::smp::count());
    (crate::domain::in_user(cpu), crate::wake::halted(cpu))
}

/// Cumulative KVM steal time for a diagnostic sample on an online CPU.
#[cfg(feature = "diagnostics")]
pub fn target_steal_ns(cpu: CpuId) -> Option<u64> {
    assert!(cpu < crate::smp::count());
    crate::kvm_wait::steal_ns(cpu)
}

/// Stable identity for the carrier currently running on this CPU.
///
/// Slot zero is the boot thread, ordinary carriers use their scheduler slot,
/// and the permanent interrupt worker has its own reserved slot. A parked
/// carrier resumes on the same slot. If running stacks become migratable, this
/// key must remain stable across that migration.
pub fn current_key() -> u64 {
    let cpu = crate::smp::current();
    let slot = crate::smp::running_slot(cpu as usize);
    ((cpu as u64) << 32) | slot as u64
}

pub fn yield_now() {
    unsafe extern "C" {
        fn base_yield();
    }
    unsafe { base_yield() }
}

#[unsafe(no_mangle)]
extern "C" fn base_cooperate(frame: usize) -> usize {
    if crate::sync::admit_switch(crate::apic::SWITCH_VECTOR) && !crate::native::request_checkpoint()
    {
        switch(frame as *mut TrapFrame).addr()
    } else {
        frame
    }
}

/// A synchronous device service can be reached with interrupts masked (for
/// example during install). Only hand off a preemptible caller's stack.
pub fn yield_to_ready() -> bool {
    let irq = crate::sync::IrqGuard::new();
    if !irq.was_enabled() || crate::sync::thread_lock_depth(crate::smp::current() as usize) != 0 {
        return false;
    }
    let ready = local().with(|s| {
        s.wake_sleepers();
        s.ready.iter().any(|slot| slot != 0)
    });
    if ready {
        yield_now();
    }
    ready
}

/// Sleep only while the local interrupt-driven condition is still false.
/// STI's interrupt shadow closes the check-to-HLT race.
#[track_caller]
pub fn idle_until(mut ready: impl FnMut() -> bool) {
    let cpu = crate::smp::current() as usize;
    if crate::sync::pinned_wait(cpu, || {
        let _irq = crate::sync::IrqGuard::new();
        ready()
    })
    .unwrap_or_else(|error| crate::machine::abort_wait(error))
    {
        return;
    }
    assert!(local().with(|s| s.current == 0), "idle on boot carrier");
    loop {
        let irq = crate::sync::IrqGuard::new();
        assert!(irq.was_enabled(), "idle requires enabled interrupts");
        BOOT_IDLE[cpu].store(true, Ordering::Relaxed);
        let finished = crate::wake::idle(cpu as u32, crate::wake::IdleSite::Condition, &mut ready);
        BOOT_IDLE[cpu].store(false, Ordering::Relaxed);
        drop(irq);
        if finished {
            return;
        }
    }
}
static BOOT_IDLE: [core::sync::atomic::AtomicBool; crate::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicBool::new(false) }; crate::smp::MAX_CPUS];

/// Drive outstanding carrier steps from the kernel assembly thread. A waiting
/// activity resumes through a later dispatch with its saved continuation.
#[track_caller]
pub fn run_until_idle() {
    let cpu = crate::smp::current() as usize;
    if crate::sync::pinned_wait(cpu, || JOBS.load(Ordering::Acquire) == 0)
        .unwrap_or_else(|error| crate::machine::abort_wait(error))
    {
        // A later submit must not turn this already-idle probe into a wait
        // while its caller still holds the lock.
        return;
    }
    let bit = 1 << cpu;
    loop {
        let irq = crate::sync::IrqGuard::new();
        reap_local();
        let idle = local().with(|state| {
            assert_eq!(state.current, 0, "run_until_idle on worker");
            state.wake_sleepers();
            state.ready.len == 0
        });
        if JOBS.load(Ordering::Acquire) == 0 {
            return;
        }
        if !idle {
            drop(irq);
            yield_now();
            continue;
        }
        if irq.was_enabled() {
            // Pair registration and the final check with the last worker's
            // decrement and waiter load. Local dispatch also sends an IPI.
            WAITERS.fetch_or(bit, Ordering::SeqCst);
            if JOBS.load(Ordering::SeqCst) != 0 {
                BOOT_IDLE[cpu].store(true, Ordering::Relaxed);
                crate::wake::idle(cpu as u32, crate::wake::IdleSite::Drain, || {
                    JOBS.load(Ordering::SeqCst) == 0
                });
                BOOT_IDLE[cpu].store(false, Ordering::Relaxed);
            }
            WAITERS.fetch_and(!bit, Ordering::SeqCst);
        } else {
            core::hint::spin_loop();
        }
    }
}

// Lock pairs in CPU order. A claimed step has already lost its movable flag,
// including the interval before its trampoline first runs on the selected CPU.
fn take_unstarted(cpu: usize) -> bool {
    let mut candidates = MOVABLE.load(Ordering::SeqCst) & !(1 << cpu);
    if candidates == 0
        || !STATES[cpu]
            .with(|s| s.ready.len == 0 && s.slots[..CAPACITY].iter().any(Option::is_none))
    {
        return false;
    }
    while candidates != 0 {
        let from = candidates.trailing_zeros() as usize;
        candidates &= candidates - 1;
        let take = |home: &mut Scheduler, donor: &mut Scheduler| {
            if home.ready.len != 0 || donor.movable == 0 {
                return false;
            }
            let Some(free) = home.free_slot() else {
                return false;
            };
            let Some(slot) = donor
                .ready
                .take_first(|s| s != 0 && donor.slots[s - 1].as_ref().unwrap().movable)
            else {
                return false;
            };
            donor.claim_movable(from, slot);
            home.slots[free] = donor.slots[slot - 1].take();
            home.ready.push(free + 1);
            true
        };
        let took = if cpu < from {
            STATES[cpu].with(|h| STATES[from].with(|d| take(h, d)))
        } else {
            STATES[from].with(|d| STATES[cpu].with(|h| take(h, d)))
        };
        if took {
            return true;
        }
    }
    false
}

static RETIRED: [core::sync::atomic::AtomicBool; crate::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicBool::new(false) }; crate::smp::MAX_CPUS];

static CAPACITY_RELEASED: Event = Event::new();
static CAPACITY_WAITERS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Register before retrying a movable submission. A release during the retry
/// changes the generation, including when it happens before the carrier parks.
pub fn wait_for_capacity_if(still_full: impl FnOnce() -> bool) {
    CAPACITY_WAITERS.fetch_add(1, Ordering::SeqCst);
    let generation = CAPACITY_RELEASED.generation();
    if still_full() {
        CAPACITY_RELEASED.wait(generation);
    }
    CAPACITY_WAITERS.fetch_sub(1, Ordering::SeqCst);
}

fn reap_local() {
    let mut reclaimed = false;
    let cpu = crate::smp::current() as usize;
    while RETIRED[cpu].load(Ordering::Acquire) {
        // Only this CPU can establish that it has physically left the retiring
        // stack. A remote observer could see current change before IRET.
        let carrier = STATES[cpu].with(|s| {
            let current = s.current.checked_sub(1).map_or(0, |i| 1 << i);
            let retired = s.retired & !current;
            if retired == 0 {
                return None;
            }
            let i = retired.trailing_zeros() as usize;
            s.retired &= !(1 << i);
            RETIRED[cpu].store(s.retired != 0, Ordering::Release);
            s.slots[i].take()
        });
        if carrier.is_none() {
            break;
        }
        drop(carrier);
        reclaimed = true;
    }
    // Both the scheduler slot and the physical stack can be reused now.
    if reclaimed && CAPACITY_WAITERS.load(Ordering::SeqCst) != 0 {
        CAPACITY_RELEASED.signal();
    }
}

pub(crate) fn idle_work(cpu: u32) -> bool {
    let cpu = cpu as usize;
    reap_local();
    STATES[cpu].with(|s| s.ready.len != 0) || take_unstarted(cpu)
}
pub(crate) fn switch(frame: *mut TrapFrame) -> *mut TrapFrame {
    let _sample = crate::profile::enter(crate::profile::Service::Switch);
    let cpu = crate::smp::current() as usize;
    reap_local();
    take_unstarted(cpu);
    STATES[cpu].with(|state| {
        crate::wake::clear_carrier_request(cpu as u32);
        let old = state.current;
        let next = state.switch(frame);
        if state.current != old {
            let top = state
                .current
                .checked_sub(1)
                .map(|i| state.slots[i].as_ref().unwrap().stack.top());
            crate::smp::set_running_stack(cpu, state.current, top);
        }
        next
    })
}
