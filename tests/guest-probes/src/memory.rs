use super::{LANES, parallel, rendezvous};
use agent_assembly::Registry;
use agent_base::{machine::print, smp, sync::ThreadLock};
use alloc::{sync::Arc, vec};
use core::{hint::black_box, sync::atomic::AtomicUsize};
use iface_platform::{Locked, MemoryAccounting};

const BLOCKS: [usize; 10] = [1, 15, 64, 96, 255, 513, 1024, 2049, 4096, 8193];

pub fn heap(r: &Registry) {
    let memory = r.require::<Arc<dyn MemoryAccounting>>().clone();
    let samples = Arc::new(ThreadLock::new([None; 3]));
    let readings = samples.clone();
    let arrivals = AtomicUsize::new(0);
    parallel(r, move |cpu| {
        assert_eq!(smp::current() as usize, cpu);
        // Hold all carrier stacks and probe state alive across all three snapshots.
        if cpu == 0 {
            readings.with(|s| s[0] = Some(memory.snapshot()));
        }
        rendezvous(&arrivals, LANES);
        let blocks: [_; BLOCKS.len()] = core::array::from_fn(|i| {
            let size = BLOCKS[(i + cpu) % BLOCKS.len()];
            vec![(cpu * BLOCKS.len() + i) as u8; size]
        });
        rendezvous(&arrivals, 2 * LANES);
        if cpu == 0 {
            readings.with(|s| s[1] = Some(memory.snapshot()));
        }
        rendezvous(&arrivals, 3 * LANES);
        for (i, block) in blocks.iter().enumerate() {
            assert!(
                black_box(block)
                    .iter()
                    .all(|&b| b == (cpu * BLOCKS.len() + i) as u8)
            );
        }
        drop(blocks);
        rendezvous(&arrivals, 4 * LANES);
        if cpu == 0 {
            readings.with(|s| s[2] = Some(memory.snapshot()));
        }
        rendezvous(&arrivals, 5 * LANES);
    });
    let requested: usize = LANES * BLOCKS.iter().sum::<usize>();
    for (phase, sample) in ["before", "live", "after"]
        .into_iter()
        .zip(samples.with(|s| *s))
    {
        let s = sample.unwrap();
        print(format_args!(
            "heap-balance {phase} {} {} {} {}\n",
            s.heap_allocated_bytes, s.frame_bytes, s.used_bytes, s.heap_reserved_bytes
        ));
    }
    print(format_args!(
        "heap-end {LANES} {} {requested}\n",
        BLOCKS.len()
    ));
}

const LENGTHS: [usize; 8] = [0, 1, 63, 64, 4095, 4096, 65537, 2 << 20];
const OFFSETS: [(usize, usize); 4] = [(0, 0), (1, 7), (63, 1), (7, 63)];
const GUARD: usize = 4096;

#[inline(never)]
fn fill(buffer: &mut [u8], value: u8) {
    buffer.fill(value);
}
#[inline(never)]
fn copy(to: &mut [u8], from: &[u8]) {
    to.copy_from_slice(from);
}

// Start on a page boundary so offsets describe actual guest addresses.
fn aligned(buffer: &mut [u8], len: usize) -> &mut [u8] {
    let offset = buffer.as_ptr().align_offset(4096);
    &mut buffer[offset..offset + len + 3 * GUARD]
}

pub fn bytes(_: &Registry) {
    let capacity = LENGTHS[7] + 3 * GUARD + 4096;
    let mut src = vec![0u8; capacity];
    let mut dst = vec![0u8; capacity];
    for len in LENGTHS {
        let source = aligned(&mut src, len);
        let target = aligned(&mut dst, len);
        for (input, output) in OFFSETS {
            let start = GUARD + output;
            let source_start = GUARD + input;
            let range = start..start + len;
            let src_range = source_start..source_start + len;
            fill(target, 0x76);
            fill(&mut target[range.clone()], 0xc5);
            for (i, &b) in black_box(&*target).iter().enumerate() {
                assert_eq!(
                    b,
                    if range.contains(&i) { 0xc5 } else { 0x76 },
                    "fill {len} {output} byte {i}"
                );
            }
            let pattern = |i: usize| (i * 37 + (i >> 8) + input) as u8;
            for (i, byte) in source.iter_mut().enumerate() {
                *byte = pattern(i);
            }
            copy(&mut target[range.clone()], &source[src_range]);
            for (i, &b) in black_box(&*target).iter().enumerate() {
                let want = if range.contains(&i) {
                    pattern(source_start + i - start)
                } else {
                    0x76
                };
                assert_eq!(b, want, "copy {len} {input}/{output} byte {i}");
            }
        }
        print(format_args!("memory-bytes {len} {}\n", OFFSETS.len()));
    }
}
