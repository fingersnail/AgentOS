//! Sample KVM's pvclock TSC scale once on the boot CPU.
use core::{
    arch::x86_64::__cpuid,
    ptr,
    sync::atomic::{Ordering, compiler_fence},
};

const SYSTEM_TIME: u32 = 0x4b56_4d01;

// KVM pvclock_vcpu_time_info. Alignment keeps the 32-byte ABI within one page.
#[repr(C, align(64))]
#[derive(Default)]
struct TimeInfo {
    version: u32,
    padding: u32,
    tsc: u64,
    ns: u64,
    multiplier: u32,
    shift: i8,
    flags: u8,
    reserved: [u8; 2],
}

pub(super) fn features() -> u32 {
    if __cpuid(1).ecx & (1 << 31) == 0 {
        return 0;
    }
    let id = __cpuid(0x4000_0000);
    if id.ebx.to_le_bytes() != *b"KVMK"
        || id.ecx.to_le_bytes() != *b"VMKV"
        || id.edx.to_le_bytes() != *b"M\0\0\0"
        || id.eax < 0x4000_0001
    {
        return 0;
    }
    __cpuid(0x4000_0001).eax
}

pub(super) fn tsc_hz() -> Option<u64> {
    if features() & (1 << 3) == 0 {
        return None;
    }
    let mut info = TimeInfo::default();
    let data = &raw mut info;
    // Boot stack is identity mapped. Disable updates before returning its slot.
    super::apic::wrmsr(SYSTEM_TIME, data as u64 | 1);
    let mut rate = None;
    for _ in 0..64 {
        unsafe {
            let version = ptr::read_volatile(&raw const (*data).version);
            compiler_fence(Ordering::Acquire);
            let mul = ptr::read_volatile(&raw const (*data).multiplier);
            let shift = ptr::read_volatile(&raw const (*data).shift);
            compiler_fence(Ordering::SeqCst);
            if version & 1 == 0
                && version == ptr::read_volatile(&raw const (*data).version)
                && mul != 0
                && (-31..=31).contains(&shift)
            {
                // ns = (TSC delta scaled by 2^shift) * multiplier / 2^32.
                let numerator = (1_000_000_000_u128 << 32) << (-i32::from(shift)).max(0);
                let denominator = u128::from(mul) << i32::from(shift).max(0);
                rate = u64::try_from((numerator + denominator / 2) / denominator)
                    .ok()
                    .filter(|hz| *hz > 0);
                break;
            }
        }
        core::hint::spin_loop();
    }
    super::apic::wrmsr(SYSTEM_TIME, 0);
    rate
}
