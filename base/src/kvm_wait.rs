//! KVM updates an aligned, identity-mapped steal-time record for each vCPU.
#[cfg(feature = "diagnostics")]
use core::sync::atomic::AtomicU64;
use core::{
    arch::{asm, x86_64::__cpuid},
    cell::UnsafeCell,
    sync::atomic::{AtomicBool, AtomicU8, Ordering::Relaxed},
};

#[repr(align(64))]
struct Steal(UnsafeCell<[u8; 64]>);
// KVM owns the contents. The guest only samples the single preemption byte.
unsafe impl Sync for Steal {}
static RECORDS: [Steal; crate::smp::MAX_CPUS] =
    [const { Steal(UnsafeCell::new([0; 64])) }; crate::smp::MAX_CPUS];
static OPCODE: AtomicU8 = AtomicU8::new(0);
static STEAL: AtomicBool = AtomicBool::new(false);
static PV_IPI: AtomicBool = AtomicBool::new(false);
static PV_YIELD: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "diagnostics")]
static YIELDS: [AtomicU64; crate::smp::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::smp::MAX_CPUS];

pub(super) fn init(cpu: u32) {
    let features = crate::kvm_clock::features();
    if features & (1 << 5) != 0 {
        let slot = &RECORDS[cpu as usize];
        crate::apic::wrmsr(0x4b56_4d03, slot.0.get().addr() as u64 | 1);
        STEAL.store(true, Relaxed);
    }
    if features & ((1 << 11) | (1 << 13)) == 0 {
        return;
    }
    let vendor = __cpuid(0);
    let opcode = match &vendor.ebx.to_le_bytes() {
        b"Genu" => 1,           // Intel
        b"Auth" | b"Hygo" => 2, // AMD or Hygon
        _ => return,
    };
    OPCODE.store(opcode, Relaxed);
    PV_IPI.store(features & (1 << 11) != 0 && crate::smp::identity_apics(), Relaxed);
    PV_YIELD.store(features & (1 << 13) != 0, Relaxed);
}

pub fn enabled() -> bool {
    STEAL.load(Relaxed) && PV_YIELD.load(Relaxed)
}

pub(super) fn has_pv_ipi() -> bool {
    PV_IPI.load(Relaxed)
}

// KVM takes arguments in RBX/RCX/RDX/RSI. LLVM reserves RBX, so save and
// restore it in the same instruction block as the hypercall.
fn hypercall(number: u64, arg: u64, icr: u64) -> i64 {
    let result: i64;
    unsafe {
        if OPCODE.load(Relaxed) == 1 {
            asm!("xchg rbx, {arg}", "vmcall", "xchg rbx, {arg}", arg=inout(reg) arg=>_,
                 inlateout("rax") number=>result, in("rcx") 0u64, in("rdx") 0u64, in("rsi") icr, options(nostack));
        } else {
            asm!("xchg rbx, {arg}", "vmmcall", "xchg rbx, {arg}", arg=inout(reg) arg=>_,
                 inlateout("rax") number=>result, in("rcx") 0u64, in("rdx") 0u64, in("rsi") icr, options(nostack));
        }
    }
    result
}

pub(super) fn send_ipi(mask: u32, vector: u8) -> bool {
    has_pv_ipi() && hypercall(10, mask.into(), vector.into()) == i64::from(mask.count_ones())
}
#[cfg(feature = "diagnostics")]
pub fn yields(cpu: usize) -> u64 {
    YIELDS[cpu].load(Relaxed)
}

#[cfg(feature = "diagnostics")]
pub(super) fn steal_ns(cpu: u32) -> Option<u64> {
    if !STEAL.load(Relaxed) {
        return None;
    }
    let base = RECORDS[cpu as usize].0.get().cast::<u8>();
    // KVM publishes an even sequence around a stable cumulative stolen time.
    loop {
        let version = unsafe { base.add(8).cast::<u32>().read_volatile() };
        core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
        let ns = unsafe { base.cast::<u64>().read_volatile() };
        core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
        if version & 1 == 0 && version == unsafe { base.add(8).cast::<u32>().read_volatile() } {
            return Some(ns);
        }
    }
}

fn holder_cpu(marker: usize) -> Option<u32> {
    (0..crate::smp::count()).find(|&cpu| crate::smp::stack_bounds(cpu as usize).contains(&marker))
}

pub(super) fn yield_to_stack(marker: usize) {
    if let Some(cpu) = holder_cpu(marker) {
        yield_to(cpu);
    }
}

pub(super) fn yield_to_owner(marker: usize) {
    if enabled()
        && let Some(cpu) = holder_cpu(marker)
        && preempted(cpu)
    {
        do_yield(cpu);
        #[cfg(feature = "diagnostics")]
        crate::wake::record_owner_yield();
    }
}

pub(super) fn yield_to(cpu: u32) {
    if enabled() && preempted(cpu) {
        do_yield(cpu);
    }
}

fn preempted(cpu: u32) -> bool {
    let slot = &RECORDS[cpu as usize];
    // A stale hint may donate a timeslice unnecessarily. Lock ownership is
    // transferred solely by the queue's release/acquire operations.
    unsafe { slot.0.get().cast::<u8>().add(16).read_volatile() & 1 != 0 }
}

fn do_yield(cpu: u32) {
    hypercall(11, crate::smp::physical(cpu).into(), 0);
    #[cfg(feature = "diagnostics")]
    YIELDS[crate::smp::current() as usize].fetch_add(1, Relaxed);
}
