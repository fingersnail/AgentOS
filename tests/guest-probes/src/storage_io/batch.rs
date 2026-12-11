use super::{SECTOR, benchmark};
use agent_assembly::Registry;
use agent_base::{apic::LocalCpu, machine};
use alloc::{vec, vec::Vec};
use iface_block::{BlockDevice, BlockError, BlockWrite, ScratchDisk};
use iface_platform::Clock;

const START: u64 = 4096;
const PARTS: usize = 64;

fn sector(i: usize) -> u64 {
    START + (i * 17 % PARTS * 2) as u64
}

pub(super) fn run(r: &Registry) {
    let disk = &r.require::<ScratchDisk>().0;
    let mut data = vec![0u8; PARTS * SECTOR];
    let mut rows = Vec::new();
    for trial in 0..=32 {
        for batch in [trial % 2 == 0, trial % 2 != 0] {
            for (i, buf) in data.chunks_exact_mut(SECTOR).enumerate() {
                buf.fill((trial + i + usize::from(batch)) as u8);
            }
            let writes: Vec<_> = data
                .chunks_exact(SECTOR)
                .enumerate()
                .map(|(i, bytes)| BlockWrite {
                    first: sector(i),
                    bytes,
                })
                .collect();
            benchmark::start_depth();
            let begin = LocalCpu.now_ns();
            if batch {
                disk.write_batch(&writes).unwrap();
            } else {
                for span in &writes {
                    disk.write_blocks(span.first, span.bytes).unwrap();
                }
            }
            let elapsed = LocalCpu.now_ns() - begin;
            let depth = benchmark::finish_depth();
            if trial > 0 {
                rows.push((trial, batch, elapsed, depth));
            }
        }
    }
    let mut check = [0; SECTOR];
    for i in 0..PARTS {
        disk.read_blocks(sector(i), &mut check).unwrap();
        assert_eq!(&check, &data[i * SECTOR..(i + 1) * SECTOR]);
    }
    let first = [0xa1; 3 * SECTOR];
    let last = [0xb2; 2 * SECTOR];
    disk.write_batch(&[
        BlockWrite {
            first: START + 4,
            bytes: &first,
        },
        BlockWrite {
            first: START + 5,
            bytes: &last,
        },
    ])
    .unwrap();
    disk.write_batch(&[]).unwrap();
    assert_eq!(
        disk.write_batch(&[BlockWrite {
            first: disk.block_count(),
            bytes: &last
        }]),
        Err(BlockError::Bounds)
    );
    verify(disk.as_ref());
    for (trial, batch, ns, depth) in rows {
        machine::print(format_args!(
            "block-batch-time {trial} {} {ns} {depth}\n",
            if batch { "batch" } else { "serial" }
        ));
    }
    machine::print(format_args!("block-batch: ok\n"));
}

fn verify(disk: &dyn BlockDevice) {
    let mut actual = [0; 4 * SECTOR];
    disk.read_blocks(START + 3, &mut actual).unwrap();
    assert!(actual[..SECTOR].iter().all(|&b| b == 0));
    assert!(actual[SECTOR..2 * SECTOR].iter().all(|&b| b == 0xa1));
    assert!(actual[2 * SECTOR..].iter().all(|&b| b == 0xb2));
}
