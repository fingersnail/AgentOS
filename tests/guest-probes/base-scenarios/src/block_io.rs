use agent_assembly::Registry;
use agent_base::machine;
use iface_block::ScratchDisk;
use iface_measure::{BlockIoCounts, BlockIoMeter};

/// One request in each direction, with no other scratch-disk clients.
fn check_request(before: BlockIoCounts, after: BlockIoCounts, bytes: u64) -> u64 {
    assert_eq!(after.submissions - before.submissions, 1);
    assert_eq!(after.completions - before.completions, 1);
    assert_eq!(after.submitted_bytes - before.submitted_bytes, bytes);
    assert_eq!(after.completed_bytes - before.completed_bytes, bytes);
    let waits = after.waits - before.waits;
    // The device may already have completed when the owner checks the ring.
    assert!(waits <= 1);
    waits
}

pub(crate) fn run(r: &Registry) {
    let meter = r.require::<BlockIoMeter>();
    let disk = &r.require::<ScratchDisk>().0;
    let mut saved = [0; 512];
    let mut readback = [0; 512];
    assert_eq!(disk.block_size(), saved.len());
    let sector = disk.block_count().checked_sub(1).expect("scratch sector");
    disk.read_blocks(sector, &mut saved).unwrap();
    let pattern = saved.map(|byte| !byte);
    let before = meter.snapshot();
    disk.write_blocks(sector, &pattern).unwrap();
    let written = meter.snapshot();
    disk.read_blocks(sector, &mut readback).unwrap();
    let after = meter.snapshot();
    disk.write_blocks(sector, &saved).unwrap();

    assert_eq!(pattern, readback);
    assert!(before[0].is_some());
    assert_eq!(before[0], after[0]);
    let before = before[1].expect("scratch counters");
    let written = written[1].unwrap();
    let after = after[1].unwrap();
    assert_eq!(before.reads, written.reads);
    assert_eq!(written.writes, after.writes);
    let size = saved.len() as u64;
    let write_waits = check_request(before.writes, written.writes, size);
    let read_waits = check_request(written.reads, after.reads, size);
    machine::print(format_args!(
        "block-io-snapshot: device=1 read_bytes={size} write_bytes={size} read_waits={read_waits} write_waits={write_waits}\nblock-io-snapshot: ok\n"
    ));
}
