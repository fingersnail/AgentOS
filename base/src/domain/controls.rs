//! Boot-wide choices common to every CPU an execution can migrate to.
use crate::smp;
use core::{
    arch::{
        asm,
        x86_64::{__cpuid, __cpuid_count},
    },
    sync::atomic::{AtomicU8, AtomicU32, Ordering},
};
use iface_platform::BootConfig;

use core::sync::atomic::AtomicU64;

const PCID: u8 = 1;
const SHARED_IDT: u8 = 2;
const DIRECT: u8 = 4;
const XSAVEOPT: u8 = 8;
static AVAILABLE: AtomicU8 = AtomicU8::new(PCID | XSAVEOPT);
static SELECTED: AtomicU8 = AtomicU8::new(0);
static TAGGED_CPUS: AtomicU32 = AtomicU32::new(0);

pub(super) fn discover() {
    let maximum = __cpuid(0).eax;
    let features = __cpuid(1).ecx;
    let mut local = 0;
    if __cpuid(1).edx & (1 << 13) != 0
        && features & (1 << 17) != 0
        && maximum >= 7
        && __cpuid_count(7, 0).ebx & (1 << 10) != 0
    {
        local |= PCID;
    }
    if features & (1 << 26) != 0 && maximum >= 13 && __cpuid_count(13, 1).eax & 1 != 0 {
        local |= XSAVEOPT;
    }
    AVAILABLE.fetch_and(local, Ordering::AcqRel);
}

pub(super) fn configure(config: &dyn BootConfig) {
    let hardware = AVAILABLE.load(Ordering::Acquire);
    let pcid = match config.get("DOMAIN_PCID") {
        None | Some("1") => hardware & PCID,
        Some("0") => 0,
        _ => panic!("unknown DOMAIN_PCID"),
    };
    let idt = match config.get("DOMAIN_IDT") {
        None | Some("shared") => SHARED_IDT,
        Some("reload") => 0,
        _ => panic!("unknown DOMAIN_IDT"),
    };
    let fpu = match config.get("DOMAIN_FPU") {
        Some("xsaveopt") => DIRECT | (hardware & XSAVEOPT),
        None | Some("direct") => DIRECT,
        Some("copy") => 0,
        _ => panic!("unknown DOMAIN_FPU"),
    };
    SELECTED.store(pcid | idt | fpu, Ordering::Release);
}

#[derive(Clone, Copy)]
pub(super) struct Mode(u8);

impl Mode {
    pub fn selected() -> Self {
        Self(SELECTED.load(Ordering::Acquire))
    }
    pub fn pcid(self) -> bool {
        self.0 & PCID != 0
    }
    pub fn shared_idt(self) -> bool {
        self.0 & SHARED_IDT != 0
    }
    /// Assembly ABI: 0 copies a legacy image, 1 saves directly, 2 uses XSAVEOPT.
    pub fn fpu(self) -> usize {
        if self.0 & XSAVEOPT != 0 {
            2
        } else {
            usize::from(self.0 & DIRECT != 0)
        }
    }
    pub unsafe fn enable_local(self) {
        // First use on this CPU, with IRQs masked and an aligned, untagged kernel CR3.
        let mut cr4: usize;
        unsafe {
            asm!("mov {}, cr4", out(reg) cr4, options(nostack));
            cr4 |= (usize::from(self.pcid()) << 17) | (usize::from(self.fpu() == 2) << 18);
            asm!("mov cr4, {}", in(reg) cr4, options(nostack));
            if self.fpu() == 2 {
                // Kernel, syscall and IRQ images all cover exactly x87 and SSE.
                asm!("xsetbv", in("ecx") 0u32, in("eax") 3u32, in("edx") 0u32, options(nostack));
            }
        }
        if self.pcid() {
            TAGGED_CPUS.fetch_or(1 << smp::current(), Ordering::Release);
        }
    }
}

// The cache is private to each CPU except for its own asynchronous NMI handler.
// Map generations are globally distinct across both edits and PCID recycling.
static GENERATIONS: [[AtomicU64; 4096]; smp::MAX_CPUS] =
    [const { [const { AtomicU64::new(0) }; 4096] }; smp::MAX_CPUS];

pub(super) fn user_cr3(root: usize, pcid: u16, generation: u64) -> usize {
    let cached = &GENERATIONS[smp::current() as usize][usize::from(pcid)];
    let retain = cached.swap(generation, Ordering::Relaxed) == generation;
    root | usize::from(pcid) | (usize::from(retain) << 63)
}

pub(crate) fn retains_tag(pcid: u16, generation: u64) -> bool {
    GENERATIONS[smp::current() as usize][usize::from(pcid)].load(Ordering::Relaxed) == generation
}

pub(crate) fn invalidate_tagged(pcid: u16, start: usize, len: usize, old: u64, new: u64) -> u32 {
    let cpu = smp::current() as usize;
    if TAGGED_CPUS.load(Ordering::Acquire) & (1 << cpu) == 0 {
        // Untagged entry and return from the supervisor's NMI trampoline
        // reload CR3, flushing the user's non-global translations.
        return 0;
    }
    #[repr(C, align(16))]
    struct Descriptor {
        pcid: usize,
        address: usize,
    }
    let invalidate = |kind: usize, address: usize| {
        let desc = Descriptor {
            pcid: usize::from(pcid),
            address,
        };
        unsafe {
            asm!("invpcid {kind}, [{desc}]", kind = in(reg) kind, desc = in(reg) &desc, options(nostack));
        }
    };
    let pages = len.div_ceil(crate::frames::PAGE);
    let individual = if pages > 32 {
        // User mappings are non-global. A single-context flush bounds time
        // spent in the remote NMI even for a gigabyte unmap.
        invalidate(1, 0);
        0
    } else {
        for address in (start..start + len).step_by(crate::frames::PAGE) {
            invalidate(0, address);
        }
        pages as u32
    };
    #[cfg(feature = "diagnostics")]
    super::mapping_stats::invalidated(cpu, if pages > 32 { 1 } else { pages }, pages > 32);
    // A CPU that missed a previous edit must still flush this tag on entry.
    let _ = GENERATIONS[cpu][usize::from(pcid)].compare_exchange(
        old,
        new,
        Ordering::Relaxed,
        Ordering::Relaxed,
    );
    individual
}
