use agent_assembly::Registry;
use agent_base::{machine, storage};
use alloc::sync::Arc;
use iface_block::ScratchDisk;
use iface_measure::BlockQueueEvent;
use iface_platform::BootConfig;

mod batch;
mod benchmark;
mod concurrent;

// Virtio block addresses use 512-byte sectors.
const SECTOR: usize = 512;

pub(super) fn observe(disk: usize, event: BlockQueueEvent) {
    if disk != 1 {
        return;
    }
    match event {
        BlockQueueEvent::Stage { operation, slot } => concurrent::offered(operation, slot),
        BlockQueueEvent::Complete { operation, slot } => concurrent::used(operation, slot),
        BlockQueueEvent::Notify { depth } => benchmark::submitted(depth),
    }
}

pub(super) fn install(r: &mut Registry) {
    if r.get::<ScratchDisk>().is_some() {
        if r.require::<Arc<dyn BootConfig>>().get("PHYSICAL_SCRATCH").is_some() {
            r.scenario("physical-block", verify);
        } else {
            r.scenario("bench-block", benchmark::run);
            r.scenario("bench-block-latency", benchmark::latency);
            r.scenario("block-concurrent", concurrent::run);
            r.scenario("block-batch", batch::run);
            r.scenario("block-slow-read", benchmark::slow_read);
            r.scenario("block-read-error", benchmark::read_error);
        }
    }
}

fn verify(r: &Registry) {
    let d = &r.require::<ScratchDisk>().0;
    let index = r
        .require::<Arc<dyn BootConfig>>()
        .get("PHYSICAL_SCRATCH")
        .unwrap()
        .parse::<usize>()
        .unwrap();
    let disk = &storage::disks()[index];
    let before = disk.interrupts();
    let size = d.block_size();
    let mut header = alloc::vec![0;size];
    d.read_blocks(0, &mut header).expect("scratch identity");
    assert_eq!(&header[..16], b"wAgent DMA test!", "scratch image marker");
    let n = 3 * 1024 * 1024;
    assert!(n % size == 0 && d.block_count() > 2 + (n / size) as u64);
    let src: alloc::vec::Vec<_> = (0..n)
        .map(|i| (i as u8).wrapping_add((i >> 12) as u8))
        .collect();
    d.write_blocks(2, &src).expect("write and Flush");
    let mut dst = alloc::vec![0;n];
    d.read_blocks(2, &mut dst).expect("readback");
    assert!(src == dst, "physical disk readback mismatch");
    if let (Some(a), Some(b)) = (before, disk.interrupts()) {
        let count = b.wrapping_sub(a);
        machine::print(format_args!(
            "physical-block: completion interrupts={count}\n"
        ));
    }
    machine::print(format_args!(
        "physical-block: verified bytes={n} sector={size}\nphysical-block: ok\n"
    ));
}
