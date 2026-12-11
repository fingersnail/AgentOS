//! Time the actual linked ABI entry points, with warm memory and no allocation
//! in the timed interval. Use opaque slice operations to retain the linked calls.
use agent_assembly::Registry;
use agent_base::{apic, machine};
use alloc::vec;
use core::hint::black_box;

#[inline(never)]
fn fill(dst: &mut [u8], value: u8) {
    dst.fill(value);
}
#[inline(never)]
fn copy(dst: &mut [u8], src: &[u8]) {
    dst.copy_from_slice(src);
}
#[inline(never)]
fn move_back(buf: &mut [u8], len: usize) {
    buf.copy_within(..len, 7);
}
pub(crate) fn run(_: &Registry) {
    let mut dest = vec![0u8; (2 << 20) + 16];
    let source = vec![0x6du8; 2 << 20];
    for len in [4096, 65536, 2 << 20] {
        for name in ["fill", "copy", "move-back"] {
            let mut ns = [0; 101];
            for (i, sample) in ns.iter_mut().enumerate() {
                let start = apic::tsc();
                match name {
                    "fill" => black_box(fill)(&mut dest[..len], i as u8),
                    "copy" => black_box(copy)(&mut dest[..len], &source[..len]),
                    _ => black_box(move_back)(&mut dest[..len + 7], len),
                }
                *sample = apic::cycles_ns(apic::tsc().wrapping_sub(start));
            }
            ns.sort_unstable();
            machine::print(format_args!(
                "mem-bench {name} {len} {} {}\n",
                ns[50], ns[99]
            ));
        }
    }
}

#[cfg(target_os = "none")]
pub(crate) fn install(r: &mut agent_assembly::Registry) {
    r.scenario("bench-memory-ops", run);
}
