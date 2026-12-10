use crate::{
    machine::{in8, out8},
    memory,
    sync::{CacheLine, InstallSlot, IrqGuard, IrqSpinLock},
};
use core::{
    arch::asm,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};
use iface_platform::{
    Clock, CpuId, Interrupt, InterruptHandler, Interrupts, Locked, PlatformError, TimerMode,
};

pub const TIMER_VECTOR: u8 = 0x40;
pub(crate) const SWITCH_VECTOR: u8 = 0xf0;
pub(crate) const SPURIOUS_VECTOR: u8 = 0xff;
const APIC_BASE_MSR: u32 = 0x1b;
const EOI: u32 = 0xb0;
const SVR: u32 = 0xf0;
const LVT_TIMER: u32 = 0x320;
const INITIAL_COUNT: u32 = 0x380;
const CURRENT_COUNT: u32 = 0x390;
const DIVIDE: u32 = 0x3e0;
const MASK: u32 = 1 << 16;
const PIT_HZ: u64 = 1_193_182;
const PIT_SAMPLE: u16 = 11932;
static X2APIC: AtomicBool = AtomicBool::new(false);
static CLOCK: InstallSlot<iface_platform::TscClock> = InstallSlot::new();
static TSC_HZ: AtomicU64 = AtomicU64::new(0);
static APIC_HZ: AtomicU64 = AtomicU64::new(0);
// Only these closed, integer-only operations run on an interrupted stack.
#[derive(Clone, Copy)]
pub(crate) enum Handler {
    Uart,
    Virtio,
    Pci,
    Echo(CpuId),
    Worker(InterruptHandler),
}

static IPI_RECEIPTS: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
static HANDLERS: [InstallSlot<Handler>; 256] = [const { InstallSlot::new() }; 256];

pub struct LocalCpu;

pub(crate) fn rdmsr(index: u32) -> u64 {
    let (low, high): (u32, u32);
    unsafe {
        asm!("rdmsr", in("ecx") index, out("eax") low, out("edx") high, options(nostack));
    }
    u64::from(high) << 32 | u64::from(low)
}

pub(crate) fn wrmsr(index: u32, value: u64) {
    unsafe {
        asm!("wrmsr", in("ecx") index, in("eax") value as u32, in("edx") (value >> 32) as u32, options(nostack));
    }
}

fn read(register: u32) -> u32 {
    if X2APIC.load(Ordering::Relaxed) {
        rdmsr(0x800 + register / 16) as u32
    } else {
        unsafe { ((memory::LAPIC_VA + register as usize) as *const u32).read_volatile() }
    }
}

fn write(register: u32, value: u32) {
    if X2APIC.load(Ordering::Relaxed) {
        wrmsr(0x800 + register / 16, value.into());
    } else {
        unsafe {
            ((memory::LAPIC_VA + register as usize) as *mut u32).write_volatile(value);
        }
    }
}

pub fn tsc() -> u64 {
    let (lo, hi): (u32, u32);
    unsafe {
        asm!("lfence", "rdtsc", out("eax") lo, out("edx") hi, options(nostack));
    }
    u64::from(hi) << 32 | u64::from(lo)
}

/// Selected TSC and local timer frequencies for per-boot measurements.
pub fn timer_rates_hz() -> (u64, u64) {
    (
        TSC_HZ.load(Ordering::Acquire),
        APIC_HZ.load(Ordering::Acquire),
    )
}

/// A fixed-delivery IPI with a registered handler. Its vector cannot select an
/// exception, the scheduler trap or an APIC command such as INIT or NMI.
#[derive(Clone, Copy)]
pub struct Ipi(u8);

impl Ipi {
    pub fn register(handler: InterruptHandler) -> Result<Self, PlatformError> {
        Self::allocate(Handler::Worker(handler))
    }

    fn allocate(handler: Handler) -> Result<Self, PlatformError> {
        (0xd0..0xe0)
            .find(|&v| HANDLERS[v as usize].install(handler))
            .map(Self)
            .ok_or(PlatformError::Busy)
    }

    /// Reserve an integer-only echo vector. A remote receiver sends it back
    /// to this CPU, which increments the corresponding receipt count.
    pub fn echo() -> Result<Self, PlatformError> {
        Self::allocate(Handler::Echo(crate::smp::current()))
    }

    /// Accepted public deliveries, or completed replies for an echo vector.
    pub fn receipts(self) -> u64 {
        IPI_RECEIPTS[usize::from(self.0 - 0xd0)].load(Ordering::Acquire)
    }

    /// Hardware FX saves charged to this vector at the actual trap save site.
    pub fn fpu_saves(self) -> u64 {
        crate::traps::BASE_IRQ_FX_SAVES[usize::from(self.0)].load(Ordering::Acquire)
    }

    pub fn send(self, cpu: CpuId) -> Result<(), PlatformError> {
        if cpu >= crate::smp::count() {
            return Err(PlatformError::InvalidCpu);
        }
        send_ipi(cpu, u32::from(self.0));
        Ok(())
    }
}

pub fn cycles_ns(cycles: u64) -> u64 {
    (u128::from(cycles) * 1_000_000_000 / u128::from(TSC_HZ.load(Ordering::Acquire))) as u64
}

// CPUID.15H gives TSC cycles per crystal tick. A zero denominator,
// numerator or crystal frequency leaves the ratio unspecified.
fn cpuid_tsc_hz() -> Option<u64> {
    use core::arch::x86_64::__cpuid;
    let last = __cpuid(0).eax;
    let ratio = (last >= 0x15)
        .then(|| __cpuid(0x15))
        .map(|v| (v.eax, v.ebx, v.ecx));
    let mhz = (last >= 0x16).then(|| __cpuid(0x16).eax as u16);
    crate::frequency::from_cpuid(ratio, mhz)
}

// HPET advances in femtoseconds per tick. Use the low 32 counter bits
// and modular subtraction so both 32-bit and 64-bit counters work.
fn hpet_sample() -> Option<(u64, u64, u64, u64)> {
    let address = crate::acpi::platform()?.hpet?;
    let regs = unsafe { memory::map_mmio(address, 0xf8)? } as *mut u32;
    unsafe {
        let period = regs.add(1).read_volatile();
        if !(1..=100_000_000).contains(&period) {
            return None;
        }
        let target = 10_000_000_000_000u64.div_ceil(u64::from(period));
        if target > u64::from(u32::MAX / 2) {
            return None;
        }
        let config = regs.add(0x10 / 4);
        let old = config.read_volatile();
        if old & 1 == 0 {
            config.write_volatile(old | 1);
        }
        write(INITIAL_COUNT, u32::MAX);
        let counter = regs.add(0xf0 / 4);
        let first = counter.read_volatile();
        let start = tsc();
        let mut ticks = 0;
        for _ in 0..4_000_000 {
            ticks = counter.read_volatile().wrapping_sub(first);
            if u64::from(ticks) >= target {
                break;
            }
            core::hint::spin_loop();
        }
        let end = tsc();
        let elapsed = u64::from(u32::MAX - read(CURRENT_COUNT));
        if old & 1 == 0 {
            config.write_volatile(old);
        }
        if u64::from(ticks) < target || elapsed == 0 {
            return None;
        }
        let hz = (u128::from(end - start) * 1_000_000_000_000_000
            / (u128::from(ticks) * u128::from(period))) as u64;
        (hz != 0).then_some((start, end, elapsed, hz))
    }
}

pub(crate) unsafe fn init() {
    crate::memops::init();
    let base = rdmsr(APIC_BASE_MSR);
    crate::smp::init_cpu_id();
    let features = core::arch::x86_64::__cpuid(1).ecx;
    let x2 = base & (1 << 10) != 0 || features & (1 << 21) != 0;
    TSC_DEADLINE.store(features & (1 << 24) != 0, Ordering::Release);
    X2APIC.store(x2, Ordering::Relaxed);
    if !x2 {
        unsafe {
            memory::map_lapic(base & 0x000f_ffff_ffff_f000);
        }
    }
    wrmsr(APIC_BASE_MSR, base | (1 << 11) | (u64::from(x2) << 10));
    write(SVR, (1 << 8) | u32::from(SPURIOUS_VECTOR));
    write(0x80, 0); // task priority
    write(DIVIDE, 3); // divide by 16
    write(LVT_TIMER, MASK | u32::from(TIMER_VECTOR));
    unsafe {
        let mut known_hz = crate::kvm_clock::tsc_hz().or_else(cpuid_tsc_hz);
        let (start, end, elapsed) = if let Some(hz) = known_hz {
            write(INITIAL_COUNT, u32::MAX);
            let start = tsc();
            while tsc().wrapping_sub(start) < hz / 100 {
                core::hint::spin_loop();
            }
            (start, tsc(), u64::from(u32::MAX - read(CURRENT_COUNT)))
        } else if let Some((start, end, count, hz)) = hpet_sample() {
            known_hz = Some(hz);
            (start, end, count)
        } else {
            // Channel 2 is the legacy fallback. Restore the speaker and gate,
            // including on hardware that never raises OUT2.
            let original = in8(0x61);
            let gate = original & !3;
            out8(0x61, gate);
            out8(0x43, 0xb0);
            out8(0x42, PIT_SAMPLE as u8);
            out8(0x42, (PIT_SAMPLE >> 8) as u8);
            write(INITIAL_COUNT, u32::MAX);
            let start = tsc();
            out8(0x61, gate | 1);
            let ready = (0..4_000_000).any(|_| {
                let status = in8(0x61);
                status != 0xff && status & 0x20 != 0
            });
            let end = tsc();
            let elapsed = u64::from(u32::MAX - read(CURRENT_COUNT));
            out8(0x61, original);
            assert!(ready, "no working calibration reference");
            (start, end, elapsed)
        };
        write(INITIAL_COUNT, 0);
        let delta = end - start;
        let tsc_hz = known_hz.unwrap_or_else(|| delta * PIT_HZ / u64::from(PIT_SAMPLE));
        // Both counters advance while the boot CPU is descheduled. Their ratio
        // remains meaningful when the polling loop observes the PIT edge late.
        let apic_hz = (u128::from(elapsed) * u128::from(tsc_hz) / u128::from(delta)) as u64;
        assert!(tsc_hz != 0 && apic_hz != 0, "timer calibration");
        assert!(CLOCK.install(iface_platform::TscClock::new(
            end,
            tsc_hz.try_into().unwrap()
        )));
        TSC_HZ.store(tsc_hz, Ordering::Release);
        APIC_HZ.store(apic_hz, Ordering::Release);
        init_timer_mode();
        start_quantum();
        asm!("sti", options(nostack));
    }
}

impl Clock for LocalCpu {
    fn now_ns(&self) -> u64 {
        let _sample = crate::profile::enter(crate::profile::Service::Clock);
        self.tsc_parameters()
            .expect("clock not initialized")
            .nanoseconds(tsc())
    }
    fn tsc_parameters(&self) -> Option<iface_platform::TscClock> {
        CLOCK.get()
    }
}

pub(crate) fn install_handler(vector: u8, handler: Handler) -> Result<(), PlatformError> {
    if !(32..SWITCH_VECTOR).contains(&vector) {
        return Err(PlatformError::InvalidVector);
    }
    HANDLERS[usize::from(vector)]
        .install(handler)
        .then_some(())
        .ok_or(PlatformError::Busy)
}

impl Interrupts for LocalCpu {
    fn register(&self, vector: u8, handler: InterruptHandler) -> Result<(), PlatformError> {
        install_handler(vector, Handler::Worker(handler))
    }

    fn arm(&self, cpu: CpuId, interval_ns: u64, mode: TimerMode) -> Result<(), PlatformError> {
        if cpu >= crate::smp::count() {
            return Err(PlatformError::InvalidCpu);
        }
        let hz = APIC_HZ.load(Ordering::Acquire);
        if hz == 0 {
            return Err(PlatformError::Unavailable);
        }
        let ticks = (u128::from(interval_ns) * u128::from(hz)).div_ceil(1_000_000_000);
        if ticks == 0 || ticks > u128::from(u32::MAX) {
            return Err(PlatformError::InvalidInterval);
        }
        let interval = ns_to_cycles(interval_ns).max(1);
        let next = tsc().saturating_add(interval);
        update_timer(cpu, |state| {
            state.default_quantum = false;
            state.tick = next;
            state.period = if mode == TimerMode::Periodic {
                interval
            } else {
                0
            };
        })
    }
    fn disarm(&self, cpu: CpuId) -> Result<(), PlatformError> {
        update_timer(cpu, |state| {
            state.default_quantum = false;
            state.tick = NEVER;
            state.period = 0;
        })
    }
    fn wake_at(&self, cpu: CpuId, absolute_ns: u64) -> Result<(), PlatformError> {
        let when = deadline_tsc(absolute_ns);
        update_timer(cpu, |state| state.wake = when)
    }
}

pub(crate) struct InterruptOutcome {
    pub quantum: bool,
    pub domain_preempt: bool,
}

pub(crate) fn service(vector: u8) -> InterruptOutcome {
    let cpu = crate::smp::current();
    SERVICING[cpu as usize].0.store(true, Ordering::Relaxed);
    let from_idle = crate::wake::interrupt(cpu, vector);
    if vector == crate::smp::WAKE_VECTOR {
        crate::timing::mark("cpu.wake", crate::smp::current().into(), 0);
    }
    let (tick, wake, scheduler_check) = if vector == TIMER_VECTOR {
        let count = &TIMER_IRQS[cpu as usize].0;
        count.store(count.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
        TIMERS[cpu as usize].with(|state| state.fire(tsc()))
    } else {
        (false, false, false)
    };
    if from_idle {
        scheduler_idle(cpu, false);
    }
    if vector == TIMER_VECTOR {
        crate::timing::mark(
            "cpu.timer",
            cpu.into(),
            u64::from(tick) | (u64::from(wake) << 1),
        );
    } else if vector == crate::smp::TIMER_COMMAND {
        TIMERS[cpu as usize].with(|state| state.program(tsc()));
    }
    let handler = (vector != TIMER_VECTOR || tick)
        .then(|| HANDLERS[usize::from(vector)].get())
        .flatten();
    let irq = Interrupt { cpu, vector };
    if matches!(handler, Some(Handler::Pci)) || (0x50..0x60).contains(&vector) {
        crate::pci::irq::dispatch(vector);
    }
    match handler {
        Some(Handler::Uart) => crate::machine::uart_irq(irq),
        Some(Handler::Virtio) => crate::virtio::handle_irq(irq),
        Some(Handler::Echo(origin)) if origin != cpu => send_ipi(origin, u32::from(vector)),
        Some(Handler::Worker(_)) if (0xd0..0xe0).contains(&vector) => {
            IPI_RECEIPTS[usize::from(vector - 0xd0)].fetch_add(1, Ordering::Release);
        }
        Some(Handler::Echo(_)) => {
            IPI_RECEIPTS[usize::from(vector - 0xd0)].fetch_add(1, Ordering::Release);
        }
        _ => {}
    }
    write(EOI, 0);
    if vector != TIMER_VECTOR || tick || wake {
        observers::post(cpu, vector, matches!(handler, Some(Handler::Worker(_))));
    }
    SERVICING[cpu as usize].0.store(false, Ordering::Relaxed);
    InterruptOutcome {
        quantum: tick,
        // A private scheduling check alone may return straight to user mode.
        // A pending carrier must still be able to preempt a CPU-bound domain.
        domain_preempt: vector == TIMER_VECTOR && (!scheduler_check || tick || wake)
            || crate::wake::carrier_requested(cpu),
    }
}
static SERVICING: [CacheLine<AtomicBool>; crate::smp::MAX_CPUS] =
    [const { CacheLine(AtomicBool::new(false)) }; crate::smp::MAX_CPUS];
pub(crate) fn in_irq(cpu: CpuId) -> bool {
    SERVICING[cpu as usize].0.load(Ordering::Relaxed)
}

mod observers;
pub use observers::{DeferredPoll, observe_interrupts, observe_timer, observe_vectors};
pub(crate) use observers::{network_vector, start_observers};

const NEVER: u64 = u64::MAX;
const DEADLINE_MSR: u32 = 0x6e0;
const TSC_MODE: u32 = 2 << 17;
static TSC_DEADLINE: AtomicBool = AtomicBool::new(false);

pub fn has_tsc_deadline() -> bool {
    TSC_DEADLINE.load(Ordering::Relaxed)
}

fn ns_to_cycles(ns: u64) -> u64 {
    (u128::from(ns) * u128::from(TSC_HZ.load(Ordering::Acquire)))
        .div_ceil(1_000_000_000)
        .min(u128::from(NEVER - 1)) as u64
}

pub(crate) fn deadline_tsc(absolute_ns: u64) -> u64 {
    if absolute_ns == NEVER {
        return NEVER;
    }
    CLOCK
        .get_ref()
        .map_or(0, |clock| clock.epoch_tsc())
        .saturating_add(ns_to_cycles(absolute_ns))
        .min(NEVER - 1)
}

// Parked carrier deadlines share the local one-shot with public timers.
pub(crate) fn wait_timer_at(deadline: u64) {
    if deadline == NEVER {
        return;
    }
    TIMERS[crate::smp::current() as usize].with(|state| {
        if deadline < state.carrier {
            state.carrier = deadline;
            state.program(tsc());
        }
    });
}

struct Timers {
    default_quantum: bool,
    carrier: u64,
    tick: u64,
    period: u64,
    wake: u64,
    scheduler_check: u64,
    armed: u64,
}
static TIMERS: [IrqSpinLock<Timers>; crate::smp::MAX_CPUS] = [const {
    crate::sync::irq_lock!(
        Timers {
            default_quantum: false,
            carrier: NEVER,
            tick: NEVER,
            period: 0,
            wake: NEVER,
            scheduler_check: NEVER,
            armed: NEVER,
        },
        service
    )
}; crate::smp::MAX_CPUS];

static TIMER_IRQS: [CacheLine<AtomicU64>; crate::smp::MAX_CPUS] =
    [const { CacheLine(AtomicU64::new(0)) }; crate::smp::MAX_CPUS];

/// Count vector entries, including private deadlines and spurious timer deliveries.
pub fn timer_interrupts(cpu: CpuId) -> u64 {
    TIMER_IRQS[cpu as usize].0.load(Ordering::Relaxed)
}

fn start_quantum() {
    let cpu = crate::smp::current();
    update_timer(cpu, |state| {
        state.default_quantum = true;
        state.period = TSC_HZ.load(Ordering::Acquire) / 500;
        state.tick = tsc() + state.period;
    })
    .expect("scheduler quantum");
}

/// A halted CPU has no running carrier to preempt. Leave explicit public
/// timers, carrier deadlines and application alarms armed. The BSP also runs
/// the legacy maintenance/predicate poll once a second while otherwise idle.
pub(crate) fn scheduler_idle(cpu: CpuId, idle: bool) {
    TIMERS[cpu as usize].with(|state| {
        let now = tsc();
        let hz = TSC_HZ.load(Ordering::Relaxed);
        if state.default_quantum {
            state.tick = match (idle, cpu) {
                (false, _) => now + state.period,
                (true, 0) => now + hz,
                (true, _) => NEVER,
            };
        }
        if crate::wake::elision_enabled() {
            state.scheduler_check = if idle { NEVER } else { now + hz / 500 };
        }
        state.program(now);
    });
}

impl Timers {
    fn deadline(&self) -> u64 {
        self.tick
            .min(self.wake)
            .min(self.scheduler_check)
            .min(self.carrier)
    }
    fn program(&mut self, now: u64) {
        let next = self.deadline();
        if next == self.armed {
            return;
        }
        self.armed = next;
        if has_tsc_deadline() {
            wrmsr(
                DEADLINE_MSR,
                if next == NEVER {
                    0
                } else {
                    next.max(now.saturating_add(1))
                },
            );
        } else {
            let ticks = if next == NEVER {
                0
            } else {
                let span = next.saturating_sub(now).max(1);
                (u128::from(span) * u128::from(APIC_HZ.load(Ordering::Relaxed)))
                    .div_ceil(u128::from(TSC_HZ.load(Ordering::Relaxed)))
                    .clamp(1, u128::from(u32::MAX)) as u32
            };
            write(INITIAL_COUNT, ticks);
        }
    }
    fn fire(&mut self, now: u64) -> (bool, bool, bool) {
        self.armed = NEVER; // hardware one-shot has expired
        if self.carrier <= now {
            self.carrier = NEVER;
            crate::wake::request_carrier(crate::smp::current());
        }
        let scheduler_check = self.scheduler_check <= now;
        if self.scheduler_check != NEVER {
            self.scheduler_check = now.saturating_add(TSC_HZ.load(Ordering::Relaxed) / 500);
        }
        let tick = self.tick <= now;
        let wake = self.wake <= now;
        if tick {
            self.tick = if self.period == 0 {
                NEVER
            } else {
                let periods = (now - self.tick) / self.period + 1;
                self.tick
                    .saturating_add(periods.saturating_mul(self.period))
            };
        }
        if wake {
            self.wake = NEVER;
        }
        self.program(now);
        (tick, wake, scheduler_check)
    }
}

/// An active CPU can run an arbitrary carrier with its public timer disarmed.
/// Recheck pending work within the normal 2 ms scheduling quantum even then.
/// These private checks never call the public timer handler or its observers.
pub(crate) fn enable_scheduler_checks() {
    let interval = TSC_HZ.load(Ordering::Acquire) / 500;
    for cpu in 0..crate::smp::count() {
        update_timer(cpu, |t| t.scheduler_check = tsc().saturating_add(interval)).unwrap();
    }
}

fn init_timer_mode() {
    write(
        LVT_TIMER,
        u32::from(TIMER_VECTOR) | if has_tsc_deadline() { TSC_MODE } else { 0 },
    );
    // xAPIC MMIO must be visible before writing IA32_TSC_DEADLINE.
    unsafe {
        asm!("mfence", options(nostack));
    }
}
fn update_timer(cpu: CpuId, update: impl FnOnce(&mut Timers)) -> Result<(), PlatformError> {
    if cpu >= crate::smp::count() {
        return Err(PlatformError::InvalidCpu);
    }
    let local = cpu == crate::smp::current();
    let earlier = TIMERS[cpu as usize].with(|timers| {
        let previous = timers.deadline();
        update(timers);
        if local {
            timers.program(tsc());
        }
        timers.deadline() < previous.min(timers.armed)
    });
    if !local && earlier {
        send_ipi(cpu, u32::from(crate::smp::TIMER_COMMAND));
    }
    Ok(())
}

pub(crate) fn send_ipi(cpu: u32, command: u32) {
    let cpu = crate::smp::physical(cpu);
    let _guard = IrqGuard::new();
    if X2APIC.load(Ordering::Relaxed) {
        wrmsr(0x830, (u64::from(cpu) << 32) | u64::from(command));
    } else {
        while read(0x300) & (1 << 12) != 0 {
            core::hint::spin_loop()
        }
        write(0x310, cpu << 24);
        write(0x300, command);
        while read(0x300) & (1 << 12) != 0 {
            core::hint::spin_loop()
        }
    }
}

pub(crate) fn init_secondary() {
    let base = rdmsr(APIC_BASE_MSR);
    wrmsr(
        APIC_BASE_MSR,
        base | (1 << 11) | (u64::from(X2APIC.load(Ordering::Acquire)) << 10),
    );
    write(SVR, (1 << 8) | u32::from(SPURIOUS_VECTOR));
    write(0x80, 0);
    write(DIVIDE, 3);
    init_timer_mode();
    start_quantum();
}
