//! Dense scheduler indices are independent of firmware APIC IDs.
use crate::domain::InvalidationCounts;
use crate::{
    apic,
    memory::{self, Stack},
    traps,
};
use core::{
    arch::asm,
    ptr,
    sync::atomic::{AtomicPtr, AtomicU32, AtomicUsize, Ordering},
};
use iface_platform::Clock;

pub const MAX_CPUS: usize = 32;
pub(crate) const WAKE_VECTOR: u8 = 0xf1;
pub(crate) const TIMER_COMMAND: u8 = 0xf2;
static ONLINE: AtomicU32 = AtomicU32::new(1);
static CPU_COUNT: AtomicU32 = AtomicU32::new(1);
#[unsafe(no_mangle)]
static mut ap_root: usize = 0;
#[unsafe(no_mangle)]
static mut ap_stack: usize = 0;
unsafe extern "C" {
    static boot_stack_bottom: u8;
    static boot_stack_top: u8;
    static ap_stub: u8;
    static ap_stub_end: u8;
}

#[unsafe(export_name = "base_apic_ids")]
static IDS: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(u32::MAX) }; MAX_CPUS];
#[unsafe(export_name = "base_topology_leaf")]
static TOPOLOGY_LEAF: AtomicU32 = AtomicU32::new(1);

fn hardware_id() -> u32 {
    let leaf = TOPOLOGY_LEAF.load(Ordering::Relaxed);
    let id = core::arch::x86_64::__cpuid_count(leaf, 0);
    if leaf == 1 { id.ebx >> 24 } else { id.edx }
}
pub(crate) fn physical(cpu: u32) -> u32 {
    IDS[cpu as usize].load(Ordering::Relaxed)
}
fn logical() -> u32 {
    if IDS[0].load(Ordering::Relaxed) == u32::MAX {
        return 0;
    }
    let id = hardware_id();
    IDS.iter()
        .position(|p| p.load(Ordering::Relaxed) == id)
        .expect("unregistered APIC") as u32
}
pub(crate) fn topology() {
    use core::arch::x86_64::{__cpuid, __cpuid_count};
    let max = __cpuid(0).eax;
    let leaf = [0x1f, 0xb]
        .into_iter()
        .find(|&v| max >= v && __cpuid_count(v, 0).ebx != 0)
        .unwrap_or(1);
    TOPOLOGY_LEAF.store(leaf, Ordering::Relaxed);
    let bsp = hardware_id();
    IDS[0].store(bsp, Ordering::Relaxed);
    let mut n = 1;
    if let Some(p) = crate::acpi::platform().filter(|p| p.count != 0) {
        assert!(p.cpus[..p.count].contains(&bsp), "BSP absent from MADT");
        for &id in &p.cpus[..p.count] {
            if id != bsp {
                IDS[n].store(id, Ordering::Relaxed);
                n += 1;
            }
        }
    } else if bsp == 0 {
        n = crate::fw_cfg::cpus() as usize;
        assert!((1..=MAX_CPUS).contains(&n), "unsupported CPU count");
        for i in 1..n {
            IDS[i].store(i as u32, Ordering::Relaxed);
        }
    }
}
pub(crate) fn identity_apics() -> bool {
    IDS.iter()
        .enumerate()
        .take_while(|(_, id)| id.load(Ordering::Relaxed) != u32::MAX)
        .all(|(cpu, id)| id.load(Ordering::Relaxed) == cpu as u32)
}

#[inline]
pub fn current() -> u32 {
    match ID_SOURCE.load(Ordering::Relaxed) {
        2 => {
            let id: u64;
            unsafe { asm!("rdpid {}", out(reg) id, options(nomem, nostack)) };
            id as u32
        }
        1 => {
            let id: u32;
            unsafe {
                asm!("rdtscp", out("ecx") id, out("eax") _, out("edx") _, options(nomem, nostack))
            };
            id
        }
        _ => logical(),
    }
}
#[unsafe(export_name = "base_cpu_id_source")]
static ID_SOURCE: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
pub(crate) fn init_cpu_id() {
    use core::arch::x86_64::{__cpuid, __cpuid_count};
    let features = __cpuid(1);
    if features.edx & (1 << 13) != 0 {
        let mut cr4: usize;
        unsafe {
            asm!("mov {}, cr4", out(reg) cr4, options(nostack));
            cr4 |= 1 << 7;
            asm!("mov cr4, {}", in(reg) cr4, options(nostack));
        }
    }
    let id = logical();
    let source = if __cpuid(0).eax >= 7 && __cpuid_count(7, 0).ecx & (1 << 22) != 0 {
        2
    } else if __cpuid(0x80000000).eax >= 0x80000001 && __cpuid(0x80000001).edx & (1 << 27) != 0 {
        1
    } else {
        0
    };
    if source != 0 {
        apic::wrmsr(0xc0000103, id.into());
    }
    ID_SOURCE.store(source, Ordering::Release);
    let top = if id == 0 {
        (&raw const boot_stack_top).addr()
    } else {
        unsafe { ap_stack }
    };
    STACKS[id as usize].boot.store(top, Ordering::Relaxed);
    set_running_stack(id as usize, 0, None);
    crate::kvm_wait::init(id);
}

#[repr(align(64))]
struct StackRange {
    slot: AtomicUsize,
    boot: AtomicUsize,
    top: AtomicUsize,
}
static STACKS: [StackRange; MAX_CPUS] = [const {
    StackRange {
        slot: AtomicUsize::new(0),
        boot: AtomicUsize::new(0),
        top: AtomicUsize::new(0),
    }
}; MAX_CPUS];
pub(crate) fn running_slot(cpu: usize) -> usize {
    STACKS[cpu].slot.load(Ordering::Relaxed)
}
pub(crate) fn set_running_stack(cpu: usize, slot: usize, carrier: Option<usize>) {
    let row = &STACKS[cpu];
    row.slot.store(slot, Ordering::Relaxed);
    row.top.store(
        carrier.unwrap_or_else(|| row.boot.load(Ordering::Relaxed)),
        Ordering::Relaxed,
    );
}
pub(crate) fn stack_bounds(cpu: usize) -> core::ops::Range<usize> {
    let top = STACKS[cpu].top.load(Ordering::Relaxed);
    let bottom = if cpu == 0 && top == (&raw const boot_stack_top).addr() {
        (&raw const boot_stack_bottom).addr()
    } else if top != STACKS[cpu].boot.load(Ordering::Relaxed) {
        top.saturating_sub(crate::memory::CarrierStack::USABLE_BYTES)
    } else {
        top.saturating_sub(Stack::USABLE_BYTES)
    };
    bottom..top
}
#[cfg(feature = "heap-callers")]
#[inline(never)]
pub(crate) fn stack_trace<const FRAMES: usize>(cpu: usize) -> [usize; FRAMES] {
    let bounds = stack_bounds(cpu);
    let (mut frame, sp): (usize, usize);
    unsafe {
        core::arch::asm!("mov {}, rbp", "mov {}, rsp", out(reg) frame, out(reg) sp, options(nomem, nostack));
    }
    let mut result = [0; FRAMES];
    if !bounds.contains(&sp) {
        return result;
    }
    for pc in &mut result {
        if frame < sp || frame & 7 != 0 || frame > bounds.end.saturating_sub(16) {
            break;
        }
        // Only follows naturally aligned frame records inside this live kernel
        // stack. Symbolic call chains require frame pointers in the measured ELF.
        let (next, address): (usize, usize);
        unsafe {
            core::arch::asm!("mov {address}, [{frame} + 8]", "mov {next}, [{frame}]",
            frame=in(reg) frame, address=out(reg) address, next=out(reg) next, options(readonly, nostack));
        }
        if address == 0 {
            break;
        }
        *pc = address - 1;
        if next <= frame {
            break;
        }
        frame = next;
    }
    result
}

pub fn count() -> u32 {
    CPU_COUNT.load(Ordering::Acquire)
}

fn delay(ns: u64) {
    let until = apic::LocalCpu.now_ns() + ns;
    while apic::LocalCpu.now_ns() < until {
        core::hint::spin_loop()
    }
}

pub(crate) unsafe fn start() {
    unsafe {
        let n = IDS
            .iter()
            .take_while(|id| id.load(Ordering::Relaxed) != u32::MAX)
            .count() as u32;
        CPU_COUNT.store(n, Ordering::Release);
        if n == 1 {
            return;
        }
        let start = &raw const ap_stub;
        let len = (&raw const ap_stub_end).addr() - start.addr();
        assert!(len < 4096);
        let trampoline = crate::boot::efi().map_or(0x8000, |h| h.trampoline);
        assert!((0x1000..0x100000).contains(&trampoline) && trampoline % 4096 == 0);
        core::ptr::copy_nonoverlapping(start, trampoline as *mut u8, len);
        let sipi = 0x600 | (trampoline as u32 >> 12);
        for cpu in 1..n {
            ap_root = memory::prepare_cpu_root(cpu as usize);
            let stack = Stack::allocate().expect("AP boot stack");
            ap_stack = stack.top();
            core::mem::forget(stack);
            apic::send_ipi(cpu, 0xc500);
            delay(10_000_000);
            apic::send_ipi(cpu, 0x8500);
            apic::send_ipi(cpu, sipi);
            delay(200_000);
            if ONLINE.load(Ordering::Acquire) & (1 << cpu) == 0 {
                apic::send_ipi(cpu, sipi);
            }
            // The boot clock includes time when KVM has scheduled neither vCPU.
            // Read the clock before the flag so a delayed BSP observes an AP
            // that finished while it was off CPU. Keep a bounded boot watchdog.
            let limit = apic::LocalCpu.now_ns() + 10_000_000_000;
            loop {
                let now = apic::LocalCpu.now_ns();
                if ONLINE.load(Ordering::Acquire) & (1 << cpu) != 0 {
                    break;
                }
                assert!(now < limit, "AP {cpu} failed to start");
                core::hint::spin_loop();
            }
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn base_ap() -> ! {
    init_cpu_id();
    unsafe {
        traps::load_idt();
    }
    apic::init_secondary();
    unsafe {
        crate::domain::init_cpu();
    }
    ONLINE.fetch_or(1 << current(), Ordering::Release);
    loop {
        let _irq = crate::sync::IrqGuard::new();
        #[cfg(feature = "diagnostics")]
        crate::diagnostics::idle_gate(current());
        crate::wake::idle(current(), crate::wake::IdleSite::Secondary, || false);
    }
}

#[derive(Clone, Copy)]
enum Mapping {
    Direct,
    User { pcid: u16, old: u64, new: u64 },
}

#[derive(Clone, Copy)]
struct Invalidation {
    start: usize,
    len: usize,
    mapping: Mapping,
}

impl Invalidation {
    fn apply(self) -> u32 {
        match self.mapping {
            Mapping::User { pcid, old, new } => {
                crate::domain::invalidate_tagged(pcid, self.start, self.len, old, new)
            }
            Mapping::Direct => {
                // The low alias belongs to kernel CR3 (used by both NMI
                // trampolines); the identical high alias is global under PGE.
                for addr in (self.start..self.start + self.len).step_by(crate::frames::PAGE) {
                    unsafe {
                        asm!("invlpg [{}]", "invlpg [{}]", in(reg) addr, in(reg) memory::HIGH + addr, options(nostack));
                    }
                }
                0
            }
        }
    }
}

struct Request {
    range: Invalidation,
    pending: AtomicU32,
    user_acks: AtomicU32,
    next: [AtomicPtr<Request>; MAX_CPUS],
}

#[repr(align(64))]
struct Inbox(AtomicPtr<Request>);
static INBOXES: [Inbox; MAX_CPUS] = [const { Inbox(AtomicPtr::new(ptr::null_mut())) }; MAX_CPUS];

// Read only during a timing window. A local delta measures requests caused by
// an operation, including requests with no active remote runners.
static USER_EDITS: [AtomicUsize; MAX_CPUS] = [const { AtomicUsize::new(0) }; MAX_CPUS];
static USER_NMIS: [AtomicUsize; MAX_CPUS] = [const { AtomicUsize::new(0) }; MAX_CPUS];
static BROADCASTS: [AtomicUsize; MAX_CPUS] = [const { AtomicUsize::new(0) }; MAX_CPUS];
#[inline]
pub(crate) fn measure_user_edits() -> bool {
    #[cfg(feature = "diagnostics")]
    {
        crate::timing::active() || crate::domain::mapping_stats::active()
    }
    #[cfg(not(feature = "diagnostics"))]
    {
        false
    }
}
#[cfg(feature = "diagnostics")]
pub(crate) fn user_edits() -> (usize, usize) {
    let cpu = current() as usize;
    (
        USER_EDITS[cpu].load(Ordering::Relaxed),
        USER_NMIS[cpu].load(Ordering::Relaxed),
    )
}
pub(crate) fn broadcasts() -> usize {
    BROADCASTS[current() as usize].load(Ordering::Relaxed)
}

pub(crate) fn invalidate_user(
    active: u32,
    pcid: u16,
    start: usize,
    len: usize,
    old: u64,
    new: u64,
) -> InvalidationCounts {
    #[cfg(feature = "diagnostics")]
    crate::domain::edit_witness::editing(start, len, new);
    if measure_user_edits() {
        USER_EDITS[current() as usize].fetch_add(1, Ordering::Relaxed);
    }
    // The initiating carrier normally edits mappings from kernel CR3. Its
    // previous user translations can still be cached under the same PCID.
    let local = 1 << current();
    let targets = if active & local == 0 && crate::domain::retains_tag(pcid, old) {
        active | local
    } else {
        active
    };
    if targets != 0 {
        shootdown(
            Invalidation {
                start,
                len,
                mapping: Mapping::User { pcid, old, new },
            },
            targets,
        )
    } else {
        InvalidationCounts::default()
    }
}

// Per issuing CPU. Each target acknowledgement counts once, including when
// two requests share an NMI. Destination counts advance only at a real send.
struct DirectCounts {
    targets: AtomicUsize,
    sent: [AtomicUsize; MAX_CPUS],
}
static DIRECT: [crate::sync::CacheLine<DirectCounts>; MAX_CPUS] = [const {
    crate::sync::CacheLine(DirectCounts {
        targets: AtomicUsize::new(0),
        sent: [const { AtomicUsize::new(0) }; MAX_CPUS],
    })
}; MAX_CPUS];

pub fn direct_invalidations() -> (usize, [usize; MAX_CPUS]) {
    let row = &DIRECT[current() as usize].0;
    (
        row.targets.load(Ordering::Relaxed),
        core::array::from_fn(|i| row.sent[i].load(Ordering::Relaxed)),
    )
}

pub(crate) fn invalidate_direct(start: usize, len: usize) {
    invalidate_direct_on(start, len, u32::MAX)
}

pub(crate) fn invalidate_direct_on(start: usize, len: usize, interested: u32) {
    if interested == 0 {
        return;
    }
    shootdown(
        Invalidation {
            start,
            len,
            mapping: Mapping::Direct,
        },
        interested,
    );
}

fn shootdown(range: Invalidation, interested: u32) -> InvalidationCounts {
    // A running kernel carrier stays on its CPU. NMIs can drain an inbox even
    // when the receiver is publishing an independent request with IRQs masked.
    let local = 1 << current();
    let targets = interested & ONLINE.load(Ordering::Acquire) & !local;
    let direct = if targets != 0 && matches!(range.mapping, Mapping::Direct) {
        let row = &DIRECT[current() as usize].0;
        row.targets
            .fetch_add(targets.count_ones() as usize, Ordering::Relaxed);
        Some(row)
    } else {
        None
    };
    let trace = crate::timing::active();
    if trace && targets != 0 && (targets | local) == ONLINE.load(Ordering::Acquire) {
        BROADCASTS[current() as usize].fetch_add(1, Ordering::Relaxed);
    }
    let start = trace.then(|| apic::LocalCpu.now_ns());
    let local_tagged_pages = if interested & local != 0 {
        range.apply()
    } else {
        0
    };
    let (sent, user_acks) = if targets == 0 {
        (0, 0)
    } else {
        // Only a remote target can publish a pointer to this stack request.
        let request = Request {
            range,
            pending: AtomicU32::new(targets),
            user_acks: AtomicU32::new(0),
            next: [const { AtomicPtr::new(ptr::null_mut()) }; MAX_CPUS],
        };
        let sent = invalidate_others(&request, targets, direct);
        (sent, request.user_acks.load(Ordering::Relaxed))
    };
    if let Some(start) = start {
        crate::timing::mark(
            "tlb.wait",
            u64::from(targets),
            apic::LocalCpu.now_ns().saturating_sub(start),
        );
        if let Mapping::User { .. } = range.mapping {
            crate::timing::mark("tlb.ack", u64::from(targets | local), u64::from(user_acks));
        }
    }
    InvalidationCounts {
        remote_ipis: sent,
        local_tagged_pages,
    }
}

// The instruction trace counts one entry per nonempty remote target mask
// on the issuing CPU, regardless of the number of pages or resulting NMIs.
#[cfg_attr(feature = "workload-trace", inline(never))]
fn invalidate_others(request: &Request, targets: u32, direct: Option<&DirectCounts>) -> u32 {
    let mut sent = 0;
    let mut mask = targets;
    while mask != 0 {
        let cpu = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        // The first publisher owes this CPU an NMI. A carrier switch between
        // linking and sending could park that publisher behind another
        // shootdown that joined the same inbox and is waiting with IRQs off.
        // Restore the incoming IRQ state between targets and before waiting.
        let _publish = crate::sync::IrqGuard::new();
        let inbox = &INBOXES[cpu].0;
        let mut head = inbox.load(Ordering::Acquire);
        loop {
            request.next[cpu].store(head, Ordering::Relaxed);
            match inbox.compare_exchange_weak(
                head,
                ptr::from_ref(request).cast_mut(),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => head = actual,
            }
        }
        #[cfg(feature = "diagnostics")]
        if let Mapping::User { new, .. } = request.range.mapping {
            crate::domain::edit_witness::enqueued(cpu, new);
        }
        if head.is_null() {
            if let Some(row) = direct {
                row.sent[cpu].fetch_add(1, Ordering::Relaxed);
            }
            if matches!(request.range.mapping, Mapping::User { .. }) && measure_user_edits() {
                USER_NMIS[current() as usize].fetch_add(1, Ordering::Relaxed);
            }
            apic::send_ipi(cpu as u32, 0x400);
            sent += 1;
        }
    }
    while request.pending.load(Ordering::Acquire) != 0 {
        core::hint::spin_loop();
    }
    sent
}

pub(crate) fn service_invalidation(from_user: bool) {
    let cpu = current() as usize;
    let bit = 1 << cpu;
    let mut head = INBOXES[cpu].0.swap(ptr::null_mut(), Ordering::Acquire);
    while !head.is_null() {
        // The initiating stack owns its request until every remote CPU has
        // released its bit. Read the list successor before releasing ours.
        let req = unsafe { &*head };
        head = req.next[cpu].load(Ordering::Relaxed);
        req.range.apply();
        #[cfg(feature = "diagnostics")]
        if let Mapping::User { new, .. } = req.range.mapping {
            crate::domain::edit_witness::acknowledged(cpu, new);
        }
        if from_user {
            req.user_acks.fetch_or(bit, Ordering::Relaxed);
        }
        req.pending.fetch_and(!bit, Ordering::AcqRel);
    }
}
