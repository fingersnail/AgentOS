//! x86-64 C memory primitives. The freestanding aliases read a feature byte
//! installed by the BSP. Before detection the word path works on every CPU.
core::arch::global_asm!(include_str!("memops.S"));

#[cfg(target_os = "none")]
#[unsafe(no_mangle)]
static BASE_ERMS: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

#[cfg(target_os = "none")]
pub(super) fn init() {
    use core::arch::x86_64::{__cpuid, __cpuid_count};
    let erms = __cpuid(0).eax >= 7 && __cpuid_count(7, 0).ebx & (1 << 9) != 0;
    BASE_ERMS.store(erms.into(), core::sync::atomic::Ordering::Release);
}

#[cfg(target_os = "none")]
core::arch::global_asm!(
    ".macro abi name impl",
    ".section .text.\\name,\"ax\",@progbits",
    ".globl \\name",
    ".type \\name,@function",
    "\\name:",
    "movzx ecx, byte ptr [rip + BASE_ERMS]",
    "jmp \\impl",
    ".size \\name, .-\\name",
    ".endm",
    ".if {plain_fill}",
    "abi memset base_fill",
    ".endif",
    "abi memcpy base_copy",
    "abi memmove base_move",
    plain_fill = const (!cfg!(feature = "workload-trace")) as u8,
);

#[cfg(test)]
mod tests {
    use alloc::vec;

    unsafe extern "C" {
        fn base_fill(d: *mut u8, value: i32, n: usize, erms: u32) -> *mut u8;
        fn base_copy(d: *mut u8, s: *const u8, n: usize, erms: u32) -> *mut u8;
        fn base_move(d: *mut u8, s: *const u8, n: usize, erms: u32) -> *mut u8;
    }

    #[test]
    fn memory_abi_matches_reference_at_boundaries_and_misalignment() {
        let pattern = (0..640)
            .map(|i| (i * 37 + 11) as u8)
            .collect::<alloc::vec::Vec<_>>();
        for erms in [0, 1] {
            for n in 0..=260 {
                for offset in 0..16 {
                    let s = (offset * 7) % 16;
                    let mut actual = pattern.clone();
                    let mut expected = actual.clone();
                    let d = unsafe { actual.as_mut_ptr().add(offset) };
                    expected[offset..offset + n].fill(0xb6);
                    assert_eq!(unsafe { base_fill(d, -74, n, erms) }, d);
                    assert_eq!(actual, expected);
                    expected[offset..offset + n].copy_from_slice(&pattern[s..s + n]);
                    assert_eq!(unsafe { base_copy(d, pattern.as_ptr().add(s), n, erms) }, d);
                    assert_eq!(actual, expected);
                    for delta in [0, 1, 3, 7, 8, 15, 31, 32, 129] {
                        for (from, to) in [(offset, offset + delta), (offset + delta, offset)] {
                            let base = actual.as_mut_ptr();
                            expected.copy_within(from..from + n, to);
                            assert_eq!(
                                unsafe { base_move(base.add(to), base.add(from), n, erms) },
                                unsafe { base.add(to) }
                            );
                            assert_eq!(actual, expected);
                        }
                    }
                }
            }
            for n in [4096, 65536, 2 << 20] {
                let src = (0..n)
                    .map(|i| (i * 73) as u8)
                    .collect::<alloc::vec::Vec<_>>();
                let mut actual = vec![0xa5; n + 32];
                let mut expected = actual.clone();
                let p = actual.as_mut_ptr();
                unsafe { base_fill(p.add(3), 511, n, erms) };
                expected[3..3 + n].fill(255);
                assert_eq!(actual, expected);
                unsafe { base_copy(p.add(5), src.as_ptr(), n, erms) };
                expected[5..5 + n].copy_from_slice(&src);
                assert_eq!(actual, expected);
                unsafe { base_move(p.add(12), p.add(5), n, erms) };
                expected.copy_within(5..5 + n, 12);
                assert_eq!(actual, expected);
            }
        }
    }
}
