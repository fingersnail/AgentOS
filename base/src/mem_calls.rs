//! The workload-trace kernel counts C ABI fills at the actual entry point.
//! Older measurement builds using --wrap=memset enter through the same code.
use crate::{machine, smp, sync::IrqSpinLock};
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
use iface_platform::Locked;

#[unsafe(no_mangle)]
static BASE_COUNT_MEMSET: AtomicBool = AtomicBool::new(false);

core::arch::global_asm!(
    ".section .text.memset,\"ax\",@progbits",
    ".global memset",
    ".type memset,@function",
    ".global __wrap_memset",
    ".type __wrap_memset,@function",
    "__wrap_memset:",
    "memset:",
    "cmp byte ptr [rip + BASE_COUNT_MEMSET], 0",
    "je 2f",
    "push rdi",
    "push rsi",
    "push rdx",
    "mov rdi, [rsp + 24]", // original caller's return PC
    "call {observe}",
    "pop rdx",
    "pop rsi",
    "pop rdi",
    "2: movzx ecx, byte ptr [rip + BASE_ERMS]",
    "jmp base_fill",
    ".size memset, .-memset",
    ".size __wrap_memset, .-__wrap_memset",
    observe = sym observe,
);

#[derive(Clone, Copy)]
struct Site {
    pc: usize,
    bin: u32,
    zero: bool,
    count: u64,
    bytes: u64,
    min: usize,
    max: usize,
}
const EMPTY: Site = Site {
    pc: 0,
    bin: 0,
    zero: false,
    count: 0,
    bytes: 0,
    min: usize::MAX,
    max: 0,
};
const SLOTS: usize = 1024;
static ROWS: [IrqSpinLock<([Site; SLOTS], u64)>; smp::MAX_CPUS] = [const {
    crate::sync::irq_lock!(([EMPTY; SLOTS], 0), crate::traps::base_trap)
}; smp::MAX_CPUS];

pub(crate) fn start() {
    BASE_COUNT_MEMSET.store(true, Relaxed);
}
extern "C" fn observe(ret: usize, value: i32, len: usize) {
    let pc = ret - 1;
    let zero = value as u8 == 0;
    let bin = usize::BITS - len.saturating_sub(1).leading_zeros();
    let hash = (pc ^ pc.rotate_right(10) ^ (bin as usize * 37)) & (SLOTS - 1);
    ROWS[smp::current() as usize].with(|(sites, lost)| {
        for i in 0..SLOTS {
            let s = &mut sites[(hash + i) & (SLOTS - 1)];
            if s.pc == 0 || (s.pc == pc && s.bin == bin && s.zero == zero) {
                s.pc = pc;
                s.bin = bin;
                s.zero = zero;
                s.count += 1;
                s.bytes += len as u64;
                s.min = s.min.min(len);
                s.max = s.max.max(len);
                return;
            }
        }
        *lost += 1;
    });
}
pub(crate) fn finish() {
    if !BASE_COUNT_MEMSET.swap(false, Relaxed) {
        return;
    }
    for cpu in 0..smp::count() as usize {
        ROWS[cpu].with(|(sites, lost)| {
            for s in sites.iter().filter(|s| s.count != 0) {
                machine::print(format_args!(
                    "mem-call {cpu} {:x} {} {} {} {} {}\n",
                    s.pc, s.zero as u8, s.min, s.max, s.count, s.bytes
                ));
            }
            machine::print(format_args!("mem-call-lost {cpu} {lost}\n"));
        });
    }
}
