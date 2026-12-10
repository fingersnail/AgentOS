use core::{
    arch::{asm, global_asm},
    mem::size_of,
};

global_asm!(include_str!("traps.S"), options(att_syntax));

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct Gate {
    low: u16,
    selector: u16,
    ist: u8,
    flags: u8,
    middle: u16,
    high: u32,
    reserved: u32,
}

const EMPTY: Gate = Gate {
    low: 0,
    selector: 0,
    ist: 0,
    flags: 0,
    middle: 0,
    high: 0,
    reserved: 0,
};
static mut IDT: [Gate; 256] = [EMPTY; 256];
static mut DOMAIN_IDT: [Gate; 256] = [EMPTY; 256];

#[repr(C, packed)]
struct Descriptor {
    limit: u16,
    address: u64,
}

unsafe extern "C" {
    static trap_table: [usize; 256];
    static domain_vectors: [usize; 256];
}

pub(crate) unsafe fn install() {
    unsafe {
        let gates = (&raw mut IDT).cast::<Gate>();
        for (n, &addr) in trap_table.iter().enumerate() {
            gates.add(n).write(Gate {
                low: addr as u16,
                selector: 8,
                ist: 0,
                flags: 0x8e,
                middle: (addr >> 16) as u16,
                high: (addr >> 32) as u32,
                reserved: 0,
            });
            let high = domain_vectors[n] + crate::memory::HIGH;
            (&raw mut DOMAIN_IDT).cast::<Gate>().add(n).write(Gate {
                low: high as u16,
                middle: (high >> 16) as u16,
                high: (high >> 32) as u32,
                selector: 8,
                ist: match n {
                    2 => 1,
                    8 | 18 => 2,
                    _ => 0,
                },
                flags: if matches!(n, 3 | 4 | 0x80) {
                    0xee
                } else {
                    0x8e
                },
                reserved: 0,
            });
        }
        load_idt();
    }
}

pub(crate) unsafe fn load_idt() {
    unsafe {
        let desc = Descriptor {
            limit: (size_of::<[Gate; 256]>() - 1) as u16,
            address: (&raw const IDT).addr() as u64,
        };
        asm!("lidt [{}]", in(reg) &desc, options(nostack, readonly));
    }
}

pub(crate) unsafe fn load_domain_idt() {
    let desc = Descriptor {
        limit: (size_of::<[Gate; 256]>() - 1) as u16,
        address: ((&raw const DOMAIN_IDT).addr() + crate::memory::HIGH) as u64,
    };
    unsafe {
        asm!("lidt [{}]", in(reg) &desc, options(nostack,readonly));
    }
}

#[repr(C)]
pub(crate) struct TrapFrame {
    pub(crate) gp: [u64; 15],
    pub(crate) vector: u64,
    pub(crate) error: u64,
    pub(crate) rip: u64,
    pub(crate) cs: u64,
    pub(crate) rflags: u64,
    pub(crate) rsp: u64,
    pub(crate) ss: u64,
}

// Incremented alongside each hardware-IRQ FXSAVE in trap_common.
#[unsafe(no_mangle)]
pub(crate) static BASE_IRQ_FX_SAVES: [core::sync::atomic::AtomicU64; 256] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 256];

#[unsafe(no_mangle)]
pub(crate) extern "C" fn base_trap(frame: &mut TrapFrame) -> *mut TrapFrame {
    let vector = frame.vector as u8;
    if vector == 2 {
        crate::smp::service_invalidation(false);
        return frame;
    }
    if vector == crate::apic::SWITCH_VECTOR {
        if !crate::sync::admit_switch(vector) || crate::native::request_checkpoint() {
            return frame;
        }
        return crate::carriers::switch(frame);
    }
    if vector == crate::apic::SPURIOUS_VECTOR {
        return frame;
    }
    if vector >= 32 {
        let irq = crate::apic::service(vector);
        return if (irq.quantum || crate::wake::carrier_requested(crate::smp::current()))
            && crate::sync::admit_switch(vector)
            && !crate::native::request_checkpoint()
        {
            crate::carriers::switch(frame)
        } else {
            frame
        };
    }
    let address: usize;
    unsafe {
        asm!("mov {}, cr2", out(reg) address, options(nomem, nostack));
    }
    if crate::native::recover(frame, address) {
        return frame;
    }
    if vector == 8 {
        let stack = crate::smp::stack_bounds(crate::smp::current() as usize);
        if (stack.start.saturating_sub(crate::frames::PAGE)..stack.start).contains(&address) {
            panic!(
                "kernel stack guard: cpu={} rsp={:#x} usable={:#x}..{:#x} rip={:#x} cr2={:#x}",
                crate::smp::current(),
                frame.rsp,
                stack.start,
                stack.end,
                frame.rip,
                address
            );
        }
    }
    panic!(
        "exception vector={} error={:#x} rip={:#x} cr2={:#x}",
        frame.vector, frame.error, frame.rip, address
    )
}

#[cfg(feature = "diagnostics")]
pub fn exercise_invalid_opcode() -> ! {
    unsafe {
        asm!("ud2", options(noreturn));
    }
}
