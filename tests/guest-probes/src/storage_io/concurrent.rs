use super::{SECTOR, benchmark};
use agent_assembly::Registry;
use agent_base::{apic::LocalCpu, carriers, machine, sync::ThreadLock};
use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use iface_block::{BlockDevice, BlockError, BlockRead, ScratchDisk};
use iface_platform::{Carriers, Clock, Locked};

const PAGE: usize = 4096;
const BASE: u64 = 512;
const PAGES: usize = 256;
const OPS: usize = 2048;
static TRACING: AtomicBool = AtomicBool::new(false);
static STARTS: [AtomicU64; 32] = [const { AtomicU64::new(0) }; 32];
static LATENCIES: ThreadLock<Vec<u64>> = ThreadLock::new(Vec::new());
static WRITES: AtomicUsize = AtomicUsize::new(0);

pub(super) fn offered(op: u32, slot: usize) {
    if TRACING.load(Ordering::Relaxed) {
        match op {
            0 => STARTS[slot].store(LocalCpu.now_ns(), Ordering::Relaxed),
            1 => {
                WRITES.fetch_add(1, Ordering::Release);
            }
            _ => {}
        }
    }
}

pub(super) fn used(op: u32, slot: usize) {
    if op == 0 && TRACING.load(Ordering::Relaxed) {
        let ns = LocalCpu.now_ns() - STARTS[slot].load(Ordering::Relaxed);
        LATENCIES.with(|v| v.push(ns));
    }
}

fn sector(page: usize) -> u64 {
    BASE + (page * (PAGE / SECTOR)) as u64
}

fn random_reads(disk: &dyn BlockDevice, depth: usize) {
    let mut data = vec![0; OPS * PAGE];
    let mut state: u32 = 17;
    let mut reads: Vec<_> = data
        .chunks_exact_mut(PAGE)
        .map(|bytes| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            BlockRead {
                first: sector(state as usize % PAGES),
                bytes,
            }
        })
        .collect();
    LATENCIES.with(|v| {
        v.clear();
        v.reserve(OPS);
    });
    benchmark::start_depth();
    let start = LocalCpu.now_ns();
    disk.read_batch(&mut reads, depth.try_into().unwrap())
        .unwrap();
    let elapsed = LocalCpu.now_ns() - start;
    let peak = benchmark::finish_depth();
    for read in &reads {
        let page = (read.first - BASE) as usize / (PAGE / SECTOR);
        assert!(read.bytes.iter().all(|&b| b == page as u8));
    }
    LATENCIES.with(|v| {
        assert_eq!(v.len(), OPS);
        v.sort_unstable();
        machine::print(format_args!(
            "blk-reads {depth} {OPS} {elapsed} {peak} {} {}\n",
            v[OPS / 2],
            v[OPS * 99 / 100]
        ));
    });
}

// Include admission wait in the caller latency.
fn retry(mut f: impl FnMut() -> Result<(), BlockError>) {
    loop {
        match f() {
            Err(BlockError::NotReady) => core::hint::spin_loop(),
            result => return result.unwrap(),
        }
    }
}

pub(super) fn run(r: &Registry) {
    let disk = &r.require::<ScratchDisk>().0;
    let dispatch = r.require::<Arc<dyn Carriers>>();
    let mut image = vec![0; PAGES * PAGE];
    for (i, page) in image.chunks_exact_mut(PAGE).enumerate() {
        page.fill(i as u8);
    }
    disk.write_blocks(BASE, &image).unwrap();
    TRACING.store(true, Ordering::Release);
    for depth in [1, 8, 32] {
        random_reads(disk.as_ref(), depth);
    }

    // The second writer submits after the first descriptor of a multi-chunk
    // call, and overlaps its last chunk. Check both the old and new ranges.
    let peer = disk.clone();
    let seq = WRITES.load(Ordering::Acquire);
    let first = sector(PAGES);
    dispatch
        .dispatch(
            1,
            Box::new(move || {
                let data = vec![37; 4 * 1024 * 1024];
                retry(|| peer.write_blocks(first, &data));
            }),
        )
        .unwrap();
    while WRITES.load(Ordering::Acquire) == seq {
        core::hint::spin_loop();
    }
    let mut page = [0; PAGE];
    retry(|| disk.read_blocks(sector(19), &mut page));
    assert!(page.iter().all(|&b| b == 19));
    let last = first + (4 * 1024 * 1024 / SECTOR) as u64 - 1;
    retry(|| disk.write_blocks(last, &[71; SECTOR]));
    carriers::run_until_idle();
    let mut check = [0; 2 * SECTOR];
    disk.read_blocks(last - 1, &mut check).unwrap();
    assert!(check[..SECTOR].iter().all(|&b| b == 37));
    assert!(check[SECTOR..].iter().all(|&b| b == 71));
    TRACING.store(false, Ordering::Release);
    machine::print(format_args!("block-concurrent: ok\n"));
}
