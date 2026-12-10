use super::{
    controls::{self, Mode},
    scalar,
};
use crate::{
    apic::{self, rdmsr, wrmsr},
    memory::{HIGH, Stack},
    smp,
    sync::IrqGuard,
    traps::{self, TrapFrame},
};
use core::{
    arch::{asm, global_asm},
    cell::UnsafeCell,
    ptr,
    sync::atomic::{AtomicPtr, Ordering},
};
use iface_domain::{Access, Error, Exit, FINISH, Registers, ScalarGuard, USER_TOP};

global_asm!(include_str!("entry.S"),
    count = const (core::mem::offset_of!(SysSave, scalars) + core::mem::offset_of!(scalar::Table, call_count)),
    guard_count = const (core::mem::offset_of!(SysSave, scalars) + core::mem::offset_of!(scalar::Table, guard_count)),
    calls = const (core::mem::offset_of!(SysSave, scalars) + core::mem::offset_of!(scalar::Table, calls)),
    guards = const (core::mem::offset_of!(SysSave, scalars) + core::mem::offset_of!(scalar::Table, guards)),
    options(att_syntax)
);
const FS_BASE: u32 = 0xc0000100;
const GS_BASE: u32 = 0xc0000101;

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct Fx([u8; 512]);
#[repr(C, align(64))]
struct XState {
    legacy: Fx,
    header: [u64; 8],
}
#[repr(C, align(16))]
struct SysSave {
    destination: *mut XState,
    mode: usize,
    kernel_cr3: usize,
    landing: *mut usize,
    scalars: scalar::Table,
}
const _: () = {
    assert!(size_of::<TrapFrame>() == 176 && core::mem::offset_of!(SysSave, scalars) == 32);
    assert!(core::mem::offset_of!(SysSave, mode) == 8);
    assert!(core::mem::offset_of!(SysSave, kernel_cr3) == 16);
    assert!(core::mem::offset_of!(SysSave, landing) == 24);
    assert!(size_of::<scalar::Call>() == 16 && core::mem::offset_of!(scalar::Call, value) == 8);
    assert!(
        size_of::<scalar::Guard>() == 24 && core::mem::offset_of!(scalar::Guard, expected) == 8
    );
    assert!(core::mem::offset_of!(scalar::Guard, width) == 16);
};
pub(super) struct Saved {
    pub regs: Registers,
    fx: XState,
    last: Option<Exit>,
}
impl Saved {
    pub fn new(regs: Registers) -> Result<Self, Error> {
        let mut fx = Fx([0; 512]);
        fx.0[..2].copy_from_slice(&0x037fu16.to_le_bytes());
        fx.0[24..28].copy_from_slice(&0x1f80u32.to_le_bytes());
        Ok(Self {
            regs: check(regs)?,
            fx: XState {
                legacy: fx,
                header: [0; 8],
            },
            last: None,
        })
    }
    pub fn finished(&self) -> bool {
        matches!(self.last, Some(Exit::Finished { .. }))
    }
}
pub(super) fn check(mut r: Registers) -> Result<Registers, Error> {
    if [r.rip, r.rsp, r.fs_base, r.gs_base]
        .iter()
        .any(|v| *v >= USER_TOP)
    {
        return Err(Error::InvalidRegisters);
    }
    // Fixed bit 1 and IF. Users may supply CF/PF/AF/ZF/SF/DF/OF.
    r.rflags = (r.rflags & 0xcd5) | 0x202;
    Ok(r)
}
fn frame(r: Registers) -> TrapFrame {
    TrapFrame {
        gp: [
            r.r15, r.r14, r.r13, r.r12, r.r11, r.r10, r.r9, r.r8, r.rbp, r.rdi, r.rsi, r.rdx,
            r.rcx, r.rbx, r.rax,
        ],
        vector: 0,
        error: 0,
        rip: r.rip,
        rsp: r.rsp,
        rflags: r.rflags,
        cs: 0x23,
        ss: 0x1b,
    }
}
fn registers(f: &TrapFrame, entered: &Registers) -> Registers {
    let [
        r15,
        r14,
        r13,
        r12,
        r11,
        r10,
        r9,
        r8,
        rbp,
        rdi,
        rsi,
        rdx,
        rcx,
        rbx,
        rax,
    ] = f.gp;
    Registers {
        rip: f.rip,
        rsp: f.rsp,
        rflags: f.rflags,
        rax,
        rbx,
        rcx,
        rdx,
        rsi,
        rdi,
        rbp,
        r8,
        r9,
        r10,
        r11,
        r12,
        r13,
        r14,
        r15,
        // FSGSBASE is off, no LDT is installed, and every user-loadable
        // descriptor has base zero. A zero initial base stays zero in ring 3.
        fs_base: if entered.fs_base == 0 {
            0
        } else {
            rdmsr(FS_BASE)
        },
        gs_base: if entered.gs_base == 0 {
            0
        } else {
            rdmsr(GS_BASE)
        },
    }
}

#[repr(C, packed)]
struct Descriptor {
    limit: u16,
    base: u64,
}
struct Tables {
    gdt: [u64; 7],
    tss: [u8; 104],
    stacks: Option<[Stack; 3]>,
    top: usize,
    configured: bool,
}
struct Cpu {
    tables: UnsafeCell<Tables>,
    landing: UnsafeCell<usize>,
    active: AtomicPtr<Saved>,
}
// Each CPU initializes and uses its own permanent descriptors and landing word.
// Only the synchronous user-exit path borrows the registered Saved pointer.
unsafe impl Sync for Cpu {}
static CPUS: [Cpu; smp::MAX_CPUS] = [const {
    Cpu {
        tables: UnsafeCell::new(Tables {
            gdt: [0; 7],
            tss: [0; 104],
            stacks: None,
            top: 0,
            configured: false,
        }),
        landing: UnsafeCell::new(0),
        active: AtomicPtr::new(ptr::null_mut()),
    }
}; smp::MAX_CPUS];
unsafe extern "C" {
    static domain_syscalls: [usize; smp::MAX_CPUS];
    static mut domain_sys_slots: [[usize; 2]; smp::MAX_CPUS];
    fn domain_enter(
        frame: usize,
        fx: *mut XState,
        root: usize,
        landing: *mut usize,
        sysret: usize,
        fpu: usize,
    ) -> *const TrapFrame;
}

pub(crate) fn in_user(cpu: u32) -> bool {
    !CPUS[cpu as usize].active.load(Ordering::Acquire).is_null()
}

pub(crate) unsafe fn init_cpu() {
    let _irq = IrqGuard::new();
    let id = smp::current() as usize;
    // Called once on this CPU at bootstrap. Descriptors and their backing stacks
    // remain live for the full CPU lifetime, including asynchronous NMIs.
    let t = unsafe { &mut *CPUS[id].tables.get() };
    assert!(t.stacks.is_none());
    let stacks = core::array::from_fn(|_| Stack::allocate().expect("CPU privilege stack"));
    let [entry, nmi, fault] = stacks.each_ref().map(|s| s.top() + HIGH);
    // A syscall always returns on this stack. Its fixed metadata stays above
    // every hardware/software frame, including a nested NMI on the other IST.
    let entry = entry - size_of::<SysSave>();
    t.top = entry;
    t.stacks = Some(stacks);
    t.tss[4..12].copy_from_slice(&entry.to_le_bytes());
    t.tss[36..44].copy_from_slice(&nmi.to_le_bytes());
    t.tss[44..52].copy_from_slice(&fault.to_le_bytes());
    t.tss[102..104].copy_from_slice(&104u16.to_le_bytes()); // I/O bitmap outside segment
    let base = (t.tss.as_ptr().addr() + HIGH) as u64;
    let desc = 103 | ((base & 0xffffff) << 16) | (0x89 << 40) | (((base >> 24) & 255) << 56);
    t.gdt = [
        0,
        0x00af9b000000ffff,
        0x00cf93000000ffff,
        0x00cff3000000ffff,
        0x00affb000000ffff,
        desc,
        base >> 32,
    ];
    let gdtr = Descriptor {
        limit: 55,
        base: (t.gdt.as_ptr().addr() + HIGH) as u64,
    };
    unsafe {
        // Long-mode DS/ES are flat. This readable/writable descriptor is
        // usable at either CPL; privilege still comes from CS/SS and paging.
        asm!("lgdt [{}]", "ltr ax", "mov ds, cx", "mov es, cx", "mov fs, dx", "mov gs, dx", in(reg) &gdtr,
             in("ax") 40u16, in("cx") 0x1bu16, in("dx") 0u16, options(nostack));
        (&raw mut domain_sys_slots)
            .cast::<[usize; 2]>()
            .add(id)
            .write([entry, 0]);
        // All CPUs begin untagged, with FSGSBASE off. Select common hardware
        // features once the other CPUs have reported at bootstrap.
        let mut cr4: usize;
        asm!("mov {}, cr4",out(reg) cr4,options(nostack));
        cr4 &= !((1 << 16) | (1 << 17) | (1 << 18));
        asm!("mov cr4, {}",in(reg) cr4,options(nostack));
        controls::discover();
        wrmsr(FS_BASE, 0);
        wrmsr(GS_BASE, 0);
        wrmsr(0xc0000081, (0x10u64 << 48) | (8u64 << 32));
        wrmsr(0xc0000082, (domain_syscalls[id] + HIGH) as u64);
        wrmsr(0xc0000084, 0xffff_ffff);
        if core::arch::x86_64::__cpuid(1).edx & (1 << 11) != 0 {
            wrmsr(0x174, 0); // disable the legacy SYSENTER syscall gate
        }
        wrmsr(0xc0000080, (rdmsr(0xc0000080) & !(1 << 14)) | 1);
    }
}

#[inline]
fn restore_selectors() {
    // User code may have changed any selector. A normal syscall leaves all
    // four canonical, so only the exceptional path reloads the descriptors.
    unsafe {
        let (ds, es, fs, gs): (u16, u16, u16, u16);
        asm!("mov {d:x}, ds", "mov {e:x}, es", "mov {f:x}, fs", "mov {g:x}, gs",
             d=out(reg) ds, e=out(reg) es, f=out(reg) fs, g=out(reg) gs, options(nostack, nomem, preserves_flags));
        if ds != 0x1b {
            asm!("mov ds, ax", in("ax") 0x1bu16, options(nostack));
        }
        if es != 0x1b {
            asm!("mov es, ax", in("ax") 0x1bu16, options(nostack));
        }
        if fs != 0 {
            asm!("mov fs, ax", in("ax") 0u16, options(nostack));
        }
        if gs != 0 {
            asm!("mov gs, ax", in("ax") 0u16, options(nostack));
        }
    }
}

#[inline]
fn bases(fs: Option<u64>, gs: Option<u64>) {
    if let Some(base) = fs {
        wrmsr(FS_BASE, base);
    }
    if let Some(base) = gs {
        wrmsr(GS_BASE, base);
    }
}

pub(super) fn run(
    state: &mut Saved,
    (root, generation, pcid): (usize, u64, u16),
    irq: &IrqGuard,
    calls: &[(u64, u64)],
    guards: &[ScalarGuard<'_>],
) -> Result<Exit, Error> {
    if !irq.was_enabled() {
        return Err(Error::Busy);
    }
    let regs = check(state.regs)?;
    let id = smp::current();
    let cpu = &CPUS[id as usize];
    // Only this CPU publishes its pointer, with interrupts masked. NMI
    // handlers never change it, including while a global shootdown is pending.
    if !cpu.active.load(Ordering::Acquire).is_null() {
        return Err(Error::Busy);
    }
    // IF stays masked until user entry. A request after this check delivers
    // its WAKE IPI in user mode, including on the direct syscall return path.
    if crate::wake::take_preempt(id) {
        return Ok(Exit::Preempted);
    }
    cpu.active.store(state, Ordering::Release);
    let sysret = matches!(state.last, Some(Exit::Syscall { .. }))
        && regs.rcx == regs.rip
        && regs.r11 == regs.rflags;
    // TSS.rsp0 is a private, guarded stack in the supervisor alias. Write the
    // outbound frame through its identity address before switching CR3.
    let mode = Mode::selected();
    unsafe {
        let t = &mut *cpu.tables.get();
        // The fixed landing metadata is supervisor-only in both roots. The
        // per-CPU configuration outlives every run; only the save area moves.
        let metadata = (t.top - HIGH) as *mut SysSave;
        if !t.configured {
            mode.enable_local();
            (*metadata).mode = mode.fpu();
            (*metadata).kernel_cr3 =
                crate::memory::root_address() | (usize::from(mode.pcid()) << 63);
            (*metadata).landing = cpu.landing.get();
            (&raw mut (*metadata).scalars).write(scalar::Table::default());
            if mode.shared_idt() {
                traps::load_domain_idt();
            }
            t.configured = true;
        }
        let cr3 = if mode.pcid() {
            super::controls::user_cr3(root, pcid, generation)
        } else {
            root
        };
        #[cfg(feature = "diagnostics")]
        super::edit_witness::entered(id, generation, cr3 & (1usize << 63) == 0);
        let sp = t.top - size_of::<TrapFrame>();
        let destination = &raw mut state.fx;
        (*metadata).destination = destination;
        (*metadata)
            .scalars
            .install(calls, guards, crate::memory::supervisor_alias);
        ((sp - HIGH) as *mut TrapFrame).write(frame(regs));
        bases(
            (regs.fs_base != 0).then_some(regs.fs_base),
            (regs.gs_base != 0).then_some(regs.gs_base),
        );
        if !mode.shared_idt() {
            traps::load_domain_idt();
        }
        let returned = domain_enter(
            sp,
            destination,
            cr3,
            cpu.landing.get(),
            usize::from(sysret),
            mode.fpu(),
        );
        // Guard borrows expire on return to the runtime. A subsequent entry,
        // including a different execution or a migrated carrier, starts fresh.
        (*metadata).scalars.call_count = 0;
        // The direct syscall path has already saved the user's FP state and
        // restored the kernel's. IF is still masked and NMIs use their own IST,
        // so the fixed entry frame remains ours until this copy is complete.
        if let Some(f) = returned.as_ref() {
            state.regs = registers(f, &state.regs);
            state.last = Some(syscall_exit(f));
        }
        restore_selectors();
        bases(
            (state.regs.fs_base != 0).then_some(0),
            (state.regs.gs_base != 0).then_some(0),
        );
        if !mode.shared_idt() {
            traps::load_idt();
        }
    }
    cpu.active.store(ptr::null_mut(), Ordering::Release);
    Ok(state.last.expect("missing domain exit"))
}

#[inline]
fn syscall_exit(f: &TrapFrame) -> Exit {
    if f.gp[14] == FINISH {
        Exit::Finished { status: f.gp[9] }
    } else {
        Exit::Syscall {
            number: f.gp[14],
            args: [f.gp[9], f.gp[10], f.gp[11], f.gp[5], f.gp[7], f.gp[6]],
        }
    }
}

// SysV returns these two machine words in RAX/RDX. Assembly saves live
// user FP state directly into the destination only when leaving the domain.
#[repr(C)]
struct TrapReturn {
    landing: usize,
    destination: *mut Fx,
}
impl TrapReturn {
    const RESUME: Self = Self {
        landing: 0,
        destination: core::ptr::null_mut(),
    };
}

#[unsafe(no_mangle)]
extern "C" fn domain_handle(f: &TrapFrame) -> TrapReturn {
    if f.vector == 2 {
        smp::service_invalidation(f.cs & 3 == 3);
        return TrapReturn::RESUME;
    }
    assert_eq!(
        f.cs & 3,
        3,
        "exception in privileged domain entry vector={} rip={:#x}",
        f.vector,
        f.rip
    );
    let exit = match f.vector {
        256 => syscall_exit(f),
        0x80 => Exit::UnsupportedInt80,
        14 => {
            let address: u64;
            unsafe {
                asm!("mov {}, cr2",out(reg) address,options(nostack,nomem));
            }
            let access = if f.error & 16 != 0 {
                Access::Execute
            } else if f.error & 2 != 0 {
                Access::Write
            } else {
                Access::Read
            };
            Exit::PageFault {
                address,
                access,
                present: f.error & 1 != 0,
            }
        }
        v if v < 32 => Exit::Exception {
            vector: v as u8,
            error: f.error,
        },
        v if v == apic::SPURIOUS_VECTOR as u64 => return TrapReturn::RESUME,
        v => {
            #[cfg(feature = "diagnostics")]
            super::edit_witness::interrupt();
            let irq = apic::service(v as u8);
            let requested =
                v == u64::from(smp::WAKE_VECTOR) && crate::wake::take_preempt(smp::current());
            if !irq.domain_preempt && !requested {
                return TrapReturn::RESUME;
            }
            Exit::Preempted
        }
    };
    let cpu = &CPUS[smp::current() as usize];
    let saved = cpu.active.load(Ordering::Acquire);
    assert!(!saved.is_null());
    // The synchronous enter call lent this pointer on this CPU with IRQs masked.
    // A nested NMI only acknowledges invalidations and never borrows Saved.
    unsafe {
        (*saved).regs = registers(f, &(*saved).regs);
        (*saved).fx.header[0] = 3;
        (*saved).last = Some(exit);
        TrapReturn {
            landing: *cpu.landing.get(),
            destination: &raw mut (*saved).fx.legacy,
        }
    }
}
