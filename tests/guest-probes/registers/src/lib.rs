#![no_std]

// The probe kernel uses the soft-float target. Keep the register operations
// together so Rust never uses an FP register between sampling and marking it.
core::arch::global_asm!(
    ".text",
    ".type d52_registers,@function",
    "d52_registers:",
    "fnstcw [rdi]",
    "stmxcsr [rdi + 4]",
    "movdqu [rdi + 8], xmm15",
    "mov [rdi + 24], rsp",
    "test esi, esi",
    "jz 1f",
    "fldcw [rip + 2f]",
    "ldmxcsr [rip + 3f]",
    "pcmpeqd xmm15, xmm15",
    "1: ret",
    ".balign 4",
    "2: .long 0x077f",
    "3: .long 0x3f80",
);
unsafe extern "C" {
    fn d52_registers(out: *mut Snapshot, mark: u32);
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Snapshot {
    pub x87: u16,
    padding: u16,
    pub mxcsr: u32,
    pub xmm15: [u8; 16],
    pub sp: usize,
}

pub fn sample(mark: bool) -> Snapshot {
    let mut value = Snapshot::default();
    // Writes only into this live repr(C) object. The marker selects valid
    // rounding modes and changes one caller-saved SIMD register.
    unsafe { d52_registers(&mut value, u32::from(mark)) }
    value
}
