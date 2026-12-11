use super::SECTOR;
use agent_assembly::Registry;
use agent_base::{apic::LocalCpu, machine};
use alloc::sync::Arc;
use alloc::{vec, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use iface_block::ScratchDisk;
use iface_platform::{BootConfig, Clock};

static MEASURING: AtomicBool = AtomicBool::new(false);
static PEAK: AtomicUsize = AtomicUsize::new(0);
pub(super) fn start_depth() {
    PEAK.store(0, Relaxed);
    MEASURING.store(true, Relaxed);
}
pub(super) fn finish_depth() -> usize {
    MEASURING.store(false, Relaxed);
    PEAK.load(Relaxed)
}
pub(super) fn submitted(depth: usize) {
    if MEASURING.load(Relaxed) {
        PEAK.fetch_max(depth, Relaxed);
    }
}

// Drain earlier output before the first timestamp and the marker before the
// second so the host UART write lies inside the recorded guest clock window.
fn clock_brackets() {
    for _ in 0..8 {
        machine::flush_console();
        let begin = LocalCpu.now_ns();
        machine::print(format_args!("~"));
        machine::flush_console();
        let end = LocalCpu.now_ns();
        machine::print(format_args!("blk-clock {begin} {end}\n"));
    }
}

pub(super) fn latency(r: &Registry) {
    let disk = &r.require::<ScratchDisk>().0;
    let config = r.require::<Arc<dyn BootConfig>>();
    let samples = config
        .get("BLOCK_SAMPLES")
        .unwrap_or("32")
        .parse::<usize>()
        .unwrap();
    assert!((1..=256).contains(&samples));
    let trace = config.get("BLOCK_TRACE") == Some("1");
    let mut data = vec![0x96; 256 * SECTOR];
    // Prepopulate the exact extents on each medium. Allocation of a sparse
    // extent is outside the repeated read/write window.
    for slot in 0..24 {
        disk.write_blocks(4096 + slot * 256, &data).unwrap();
    }
    let mut readback = vec![0; data.len()];
    let mut rows = Vec::with_capacity(3 * samples);
    if trace {
        clock_brackets();
        agent_base::timing::start(2048 + 128 * samples);
    }
    for sample in 0..samples {
        for (group, blocks) in [1, 16, 256].into_iter().enumerate() {
            let first = 4096 + ((group * 8 + sample % 8) * 256) as u64;
            data[0] = sample as u8;
            let begin = LocalCpu.now_ns();
            disk.write_blocks(first, &data[..blocks * SECTOR]).unwrap();
            let written = LocalCpu.now_ns();
            let readback = &mut readback[..blocks * SECTOR];
            disk.read_blocks(first, readback).unwrap();
            let end = LocalCpu.now_ns();
            assert_eq!(readback, &data[..blocks * SECTOR]);
            rows.push((sample, blocks, first, begin, written, end));
        }
    }
    if trace {
        let (events, dropped) = agent_base::timing::finish();
        assert_eq!(dropped, 0);
        clock_brackets();
        for e in events
            .into_iter()
            .filter(|e| e.name.starts_with("blk.") || e.name.starts_with("block.irq"))
        {
            machine::print(format_args!(
                "blk-event {} {} {} {}\n",
                e.ns, e.name, e.a, e.b
            ));
        }
    }
    for (sample, blocks, first, begin, written, end) in rows {
        machine::print(format_args!(
            "blk-sample {sample} {blocks} {first} {begin} {written} {end}\n"
        ));
    }
    machine::print(format_args!("bench-block-latency: ok\n"));
}

pub(super) fn run(r: &Registry) {
    let disk = &r.require::<ScratchDisk>().0;
    const BYTES: usize = 8 << 20;
    assert!(disk.block_count() >= (BYTES / SECTOR) as u64 && disk.block_size() == SECTOR);
    for (access, size, salt) in [("sequential", 512 << 10, 91u8), ("random", 4096, 173)] {
        let mut order: Vec<_> = (0..BYTES / size).collect();
        if access == "random" {
            let mut seed = 17u32;
            for i in (1..order.len()).rev() {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                order.swap(i, seed as usize % (i + 1));
            }
        }
        let source: Vec<u8> = (0..BYTES)
            .map(|i| ((i ^ (i >> 9) ^ (i >> 17)) as u8).wrapping_mul(salt))
            .collect();
        let mut received = vec![0; BYTES];
        for op in ["write", "read"] {
            start_depth();
            let begin = LocalCpu.now_ns();
            for &index in &order {
                let start = size * index;
                let first = (start / SECTOR) as u64;
                if op == "write" {
                    disk.write_blocks(first, &source[start..start + size])
                        .expect("scratch write");
                } else {
                    disk.read_blocks(first, &mut received[start..start + size])
                        .expect("scratch read");
                }
            }
            let elapsed = LocalCpu.now_ns() - begin;
            let depth = finish_depth();
            machine::print(format_args!(
                "block-rate {access} {op} {size} {BYTES} {elapsed} {depth}\n"
            ));
        }
        assert_eq!(source.as_slice(), received.as_slice(), "scratch readback");
    }
    machine::print(format_args!("bench-block: ok\n"));
}

// The host runner initializes these sectors on a disposable scratch image.
pub(super) fn slow_read(r: &Registry) {
    let disk = &r.require::<ScratchDisk>().0;
    let mut bytes = [0; 4096];
    let start = LocalCpu.now_ns();
    for sector in [64, 72] {
        let result = disk.read_blocks(sector, &mut bytes);
        machine::flush_console();
        result.unwrap();
        assert!(bytes.iter().all(|byte| *byte == sector as u8));
    }
    let elapsed = LocalCpu.now_ns() - start;
    assert!(elapsed > 2_000_000_000);
    agent_base::machine::print(format_args!("block-slow-read: {elapsed} ns, ok\n"));
}

pub(super) fn read_error(r: &Registry) {
    let disk = &r.require::<ScratchDisk>().0;
    let mut bytes = [0; 512];
    assert_eq!(disk.read_blocks(64, &mut bytes), Err(iface_block::BlockError::Io));
    disk.read_blocks(64, &mut bytes).unwrap();
    assert!(bytes.iter().all(|byte| *byte == 64));
    agent_base::machine::print(format_args!("block-read-error: Io then ok\n"));
}
