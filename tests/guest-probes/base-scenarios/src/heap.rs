use crate::samples::{Clock, record};
use agent_assembly::Registry;
use agent_base::{
    machine,
    memory::{Pages, frame_availability},
};
use alloc::{boxed::Box, vec::Vec};
use core::hint::black_box;

pub(super) struct Fragmented {
    _held: Vec<Pages>,
    pub(super) bytes: usize,
    page: usize,
}

pub(super) fn fragment() -> Fragmented {
    const STRIPE: usize = 256;
    let capacity = frame_availability().capacity_pages;
    let mut held = Vec::with_capacity(capacity / STRIPE + 2);
    let mut holes = Vec::with_capacity(capacity / STRIPE + 2);
    let before = frame_availability();
    let target = capacity.div_ceil(4);
    let mut to_hold = before.free_pages.checked_sub(target).unwrap();
    // Interleave occupied and temporary extents. Drop the temporary extents
    // only when all pins are in place, preserving separated physical holes.
    while to_hold != 0 {
        let n = to_hold.min(STRIPE);
        held.push(Pages::allocate(n).expect("physical pressure extent"));
        to_hold -= n;
        if held.len() % 3 == 0 && (holes.len() + 4) * STRIPE < target {
            holes.push(Pages::allocate(STRIPE).expect("physical hole"));
        }
    }
    drop(holes);
    let after = frame_availability();
    assert_eq!(
        after.free_pages, target,
        "physical free pages after fragmentation"
    );
    assert!(after.largest_run < capacity / 8);
    machine::print(format_args!(
        "m8 heap capacity_pages={} free_pages={} largest_run={} page_bytes={}\n",
        capacity, after.free_pages, after.largest_run, after.page_bytes
    ));
    Fragmented {
        _held: held,
        bytes: capacity * after.page_bytes / 8,
        page: after.page_bytes,
    }
}

pub fn run(r: &Registry) {
    let clock = Clock::calibrate();
    record::<2>(r, |rows| {
        let state = fragment();
        // Keep the same physical pressure for both operations. Time the
        // local allocate/free sequence on its own, then exercise each page
        // of the capacity-sized allocations in a separate pass.
        for row in &mut *rows {
            row[0] = clock.measure(|| {
                let mut object = Box::<[u8; 64]>::new_uninit();
                black_box(&mut *object);
                drop(object);
            });
        }
        for row in rows {
            let mut large = Vec::<u8>::new();
            let ok = large.try_reserve_exact(state.bytes).is_ok();
            if ok {
                let memory = &mut large.spare_capacity_mut()[..state.bytes];
                for (i, page) in memory.chunks_mut(state.page).enumerate() {
                    black_box(page[0].write(i as u8));
                }
                black_box(memory.last_mut().unwrap().write(0x5a));
            }
            row[1] = u64::from(ok);
        }

        // A physical request of the same size forces the unused virtual
        // extent through reclaim. DMA still requires a contiguous run.
        assert!(Pages::allocate(state.bytes.div_ceil(state.page)).is_none());
        let recovered = frame_availability();
        let leaf_tables = state.bytes.div_ceil(state.page * 512);
        assert!(recovered.free_pages + leaf_tables + 2 >= recovered.capacity_pages / 4);
        // Reuse the released virtual addresses and check that separate pages
        // really have independent backing after the TLB barrier.
        let mut words = alloc::vec![0u32; state.bytes.div_ceil(4)];
        let stride = state.page / 4;
        for (i, word) in words.iter_mut().step_by(stride).enumerate() {
            *word = i as u32;
        }
        for (i, word) in black_box(&words).iter().step_by(stride).enumerate() {
            assert_eq!(*word, i as u32);
        }
    });
}

#[cfg(target_os = "none")]
pub(crate) fn install(r: &mut agent_assembly::Registry) {
    r.scenario("m8-heap", run);
    r.scenario("heap-allocation-snapshot", allocation_snapshot);
    r.scenario("heap-resize", resize);
}

fn resize(_: &Registry) {
    const HALF: usize = 16 * 1024 * 1024;
    let mut bytes = alloc::vec![0x5au8; 2 * HALF];
    let original = bytes.as_ptr();
    bytes.truncate(HALF);
    bytes.shrink_to_fit();
    assert_eq!(bytes.capacity(), HALF);
    assert_eq!(bytes.as_ptr(), original);
    bytes.try_reserve_exact(HALF).expect("reuse adjacent heap space");
    assert_eq!(bytes.as_ptr(), original);
    assert!(bytes.iter().all(|&b| b == 0x5a));
    bytes.resize(2 * HALF, 0xa7);
    assert_eq!(bytes[2 * HALF - 1], 0xa7);
    machine::print(format_args!("heap-resize: 32 MiB shrank and regrew in place\n"));
}

fn allocation_snapshot(r: &Registry) {
    let meter = r.require::<iface_measure::AllocationMeter>();
    let cpu = agent_base::smp::current() as usize;
    let before = meter.snapshot();
    let buffer = black_box(Box::new([0u8; 64]));
    let live = meter.snapshot();
    drop(buffer);
    let after = meter.snapshot();
    assert_eq!(before.per_cpu().len(), agent_base::smp::count() as usize);
    let allocated = live.per_cpu()[cpu].allocations - before.per_cpu()[cpu].allocations;
    let freed = after.per_cpu()[cpu].frees - live.per_cpu()[cpu].frees;
    assert!(allocated >= 1 && freed >= 1);
    machine::print(format_args!(
        "heap-allocation-snapshot: cpu={cpu} allocations={allocated} frees={freed} cpus={}\n",
        after.per_cpu().len()
    ));
}
