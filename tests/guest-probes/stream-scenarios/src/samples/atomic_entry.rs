//! Exercise the verified native shared-word entry on actual pinned CPUs.
use super::*;
use agent_assembly::RunUntilIdle;
use alloc::boxed::Box;
use core::mem::{size_of, size_of_val};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use iface_platform::Carriers;
use iface_stream::{ExecuteError, View};
use stream::{
    NativeFrame, NativeStop,
    direct::{Backend, Executor},
    translate, verify,
};

const LANES: usize = 8;
const TOTAL: u64 = 10_000;
const WORDS_PER_LINE: usize = 64 / size_of::<u64>();

#[repr(align(64))]
struct Words([AtomicU64; LANES * WORDS_PER_LINE]);

struct Wave {
    words: Words,
    arrived: AtomicU32,
    old_sum: AtomicU64,
}

fn publish(r: &Registry, source: &str) -> Arc<Executor> {
    let proof = verify(source, &[]).unwrap();
    let image = Arc::new(translate(&proof).unwrap());
    (r.require::<Backend>().publish)(image, &proof).unwrap().0
}

fn wave(r: &Registry, code: &Arc<Executor>, cpus: usize, stride: usize) {
    let wave = Arc::new(Wave {
        words: Words(core::array::from_fn(|_| AtomicU64::new(0))),
        arrived: AtomicU32::new(0),
        old_sum: AtomicU64::new(0),
    });
    let current_cpu = *r.require::<fn() -> u32>();
    let per_lane = TOTAL / cpus as u64;
    let all_cpus = (1 << cpus) - 1;
    let run = |cpu: usize| {
        let wave = wave.clone();
        let code = code.clone();
        move || {
            let actual = current_cpu() as usize;
            assert_eq!(actual, cpu);
            let mut frame = NativeFrame::default();
            frame.words[0] = (actual * stride * size_of::<u64>()) as u64;
            frame.words[4] = per_lane;
            let words = &wave.words.0;
            let view = View::Region {
                buffer: 0,
                offset: 0,
                length: size_of_val(words),
            };
            wave.arrived.fetch_or(1 << actual, Ordering::AcqRel);
            while wave.arrived.load(Ordering::Acquire) != all_cpus {
                core::hint::spin_loop();
            }
            let mut pc = 0;
            loop {
                match code
                    .enter_atomic_words(pc, &mut frame, &[words], &[view])
                    .unwrap()
                {
                    NativeStop::Yield(next) => pc = next,
                    NativeStop::Return(_) => break,
                    stop => panic!("atomic loop stopped at {stop:?}"),
                }
            }
            assert_eq!(frame.words[2], per_lane);
            wave.old_sum.fetch_add(frame.words[3], Ordering::Relaxed);
        }
    };
    let carriers = service::<dyn Carriers>(r);
    for cpu in 1..cpus {
        carriers.dispatch(cpu as u32, Box::new(run(cpu))).unwrap();
    }
    run(0)();
    (r.require::<RunUntilIdle>().0)();
    let mut old_sum = 0;
    for (i, word) in wave.words.0.iter().enumerate() {
        let increments = if i == 0 && stride == 0 {
            TOTAL
        } else if stride != 0 && i % stride == 0 && i / stride < cpus {
            per_lane
        } else {
            0
        };
        assert_eq!(word.load(Ordering::SeqCst), increments);
        old_sum += increments * increments.saturating_sub(1) / 2;
    }
    assert_eq!(wave.old_sum.load(Ordering::Acquire), old_sum);
    service::<dyn SerialDevice>(r).write(
        format!("atomic entry cpus={cpus} mask={all_cpus:#x} stride_words={stride} increments={TOTAL} old_sum={old_sum}\n").as_bytes()
    ).unwrap();
}

// An atomic must not request a private page, even on the first access. The
// crossing ordinary store must request both pages before it changes either.
#[cfg(target_os = "none")]
fn mixed_entry(r: &Registry) {
    use iface_object::{AtomicOperand, PAGE_SIZE};
    use iface_stream::mixed::MixedAccess;
    use stream::mixed::{MixedPages, SharedWrites};

    let code = publish(
        r,
        ".entry start\nstart:\nxadd [data+r8],r9\nmov [data+r10],r11\nmovb [data+r10],r12\nmov r13,[data+r10]\ncmpxchg [data+r14],r15,r9\nret",
    );
    assert!(code.supports_mixed());
    let bytes = 3 * PAGE_SIZE;
    let words: Vec<_> = (0..bytes / 8).map(|_| AtomicU64::new(0)).collect();
    let operand = AtomicOperand::new(&words, true);
    let views = [View::Region {
        buffer: 0,
        offset: 0,
        length: bytes,
    }; 5];
    let mut frame = NativeFrame::default();
    frame.words = [
        0,
        3,
        (2 * PAGE_SIZE - 4) as u64,
        0xaabb_ccdd_1122_3344,
        0x99,
        0,
        PAGE_SIZE as u64,
        123,
    ];
    let mut pages = MixedPages::default();
    let mut written = SharedWrites::default();
    written.prepare([bytes].into_iter());
    let mut ticks = iface_stream::mixed::RetryTicks::default();
    let started = agent_base::apic::tsc();
    let mut enter = |pc, pages: &mut MixedPages, retry| {
        ticks.retry = retry;
        let mut access = MixedAccess {
            operands: &[operand], views: &views, pages, written: &mut written,
            timing: Some(&mut ticks), missing: None,
        };
        let stop = code.enter_mixed(pc, &mut frame, &mut access).unwrap();
        (stop, access.missing)
    };
    let (stop, missing) = enter(0, &mut pages, false);
    let NativeStop::PrivatePage(pc) = stop else {
        panic!("expected first-write stop: {stop:?}")
    };
    assert_eq!(missing, Some((0, 2 * PAGE_SIZE - 4, 8)));
    assert_eq!(words[0].load(Ordering::SeqCst), 3);
    assert_eq!(pages.prepare_store(0, 2 * PAGE_SIZE - 4, 8), Ok(2));
    let (stop, missing) = enter(pc, &mut pages, true);
    let ended = agent_base::apic::tsc();
    assert!(matches!(stop, NativeStop::Return(_)));
    assert_eq!(missing, None);
    let hz = agent_base::apic::timer_rates_hz().0;
    let ns = |ticks: u64| u128::from(ticks) * 1_000_000_000 / u128::from(hz);
    assert!(started < ticks.stopped && ticks.stopped < ticks.resumed && ticks.resumed < ended);
    service::<dyn SerialDevice>(r)
        .write(
            format!(
                "mixed entry stops=1 pages=2 retry_ns={} whole_ns={} bitmap_bytes={}\n",
                ns(ticks.resumed - ticks.stopped),
                ns(ended - started),
                written.heap_bytes()
            )
            .as_bytes(),
        )
        .unwrap();
    assert_eq!(frame.words[5], 0xaabb_ccdd_1122_3399);
    assert_eq!(frame.words[7], 0);
    let mut dirty = Vec::new();
    written.drain(|buffer, page| dirty.push((buffer, page)));
    assert_eq!(dirty, [(0, 0)]);
    assert_eq!(words[2 * PAGE_SIZE / 8 - 1].load(Ordering::SeqCst), 0);
    pages
        .publish(&[operand], |buffer, page| dirty.push((buffer, page)))
        .unwrap();
    assert_eq!(dirty, [(0, 0), (0, 1), (0, 2)]);
    assert_eq!(
        words[2 * PAGE_SIZE / 8 - 1].load(Ordering::SeqCst),
        0x1122_3399_0000_0000
    );
    assert_eq!(words[2 * PAGE_SIZE / 8].load(Ordering::SeqCst), 0xaabb_ccdd);
}

fn mixed_peers(r: &Registry) {
    use iface_object::{AtomicOperand, PAGE_SIZE};
    use iface_stream::mixed::MixedAccess;
    use stream::mixed::{MixedPages, SharedWrites};

    let code = publish(
        r,
        ".entry e\ne:\nmovb [data+r8],r9\nmovb [data+r10],r9\nmov r11,[data+r8]\nxadd [data+r8],r12\nret",
    );
    let bytes = 2 * PAGE_SIZE;
    let words: Arc<Vec<_>> = Arc::new((0..bytes / 8).map(|_| AtomicU64::new(0)).collect());
    let ready = Arc::new(AtomicU32::new(0));
    let previous = Arc::new([AtomicU64::new(0), AtomicU64::new(0)]);
    let run = |lane: usize| {
        let (code, words, ready, previous) =
            (code.clone(), words.clone(), ready.clone(), previous.clone());
        move || {
            let byte = lane as u64 + 1;
            let operand = AtomicOperand::new(&words, true);
            let mut frame = NativeFrame::default();
            frame.words[1] = byte;
            frame.words[2] = (PAGE_SIZE + lane) as u64;
            frame.words[4] = 256;
            let mut pages = MixedPages::default();
            let mut dirty = SharedWrites::default();
            dirty.prepare([bytes].into_iter());
            pages.prepare_store(0, 0, 1).unwrap();
            let mut enter = |pc, pages: &mut MixedPages| {
                let mut access = MixedAccess {
                    operands: &[operand],
                    views: &[View::Region { buffer: 0, offset: 0, length: bytes }; 4],
                    pages, written: &mut dirty, timing: None, missing: None,
                };
                code.enter_mixed(pc, &mut frame, &mut access)
            };
            let Ok(NativeStop::PrivatePage(pc)) = enter(0, &mut pages)
            else {
                panic!("expected a private second page")
            };
            assert_eq!(words[0].load(Ordering::SeqCst), 0);
            pages.prepare_store(0, PAGE_SIZE + lane, 1).unwrap();
            ready.fetch_add(1, Ordering::AcqRel);
            while ready.load(Ordering::Acquire) != 2 {
                core::hint::spin_loop();
            }
            assert!(matches!(
                enter(pc, &mut pages),
                Ok(NativeStop::Return(_))
            ));
            assert_eq!(frame.words[3] & 255, byte);
            assert_eq!(frame.words[4] & 255, byte);
            previous[lane].store(frame.words[4], Ordering::Release);
            let mut marked = Vec::new();
            dirty.drain(|buffer, page| marked.push((buffer, page)));
            pages
                .publish(&[operand], |buffer, page| marked.push((buffer, page)))
                .unwrap();
            assert_eq!(marked, [(0, 0), (0, 1)]);
        }
    };
    service::<dyn Carriers>(r)
        .dispatch(1, Box::new(run(1)))
        .unwrap();
    run(0)();
    (r.require::<RunUntilIdle>().0)();
    let old = [
        previous[0].load(Ordering::Acquire),
        previous[1].load(Ordering::Acquire),
    ];
    let last = match old {
        [1, 258] => 2,
        [257, 2] => 1,
        _ => panic!("nonserial RMWs {old:?}"),
    };
    assert_eq!(words[0].load(Ordering::Acquire), 512 + last);
    assert_eq!(words[PAGE_SIZE / 8].load(Ordering::Acquire), 0x0201);
}

fn mixed_drive(r: &Registry) {
    use iface_activity::Activities;
    use iface_environment::{Region, Target, TargetKind};
    use iface_object::{ObjectData, Objects, PAGE_SIZE};
    use iface_stream::ProgramStreams;
    let envs = service::<dyn Environments>(r);
    let env = envs.create().unwrap();
    let objects = service::<dyn Objects>(r);
    let bytes = 2 * PAGE_SIZE;
    let original = objects
        .create(
            "environment-region",
            ObjectData {
                bytes: alloc::vec![0; bytes],
                references: Vec::new(),
            },
        )
        .unwrap();
    let slot = envs
        .declare(&env, "data", TargetKind::Region, None)
        .unwrap();
    envs.bind(
        &env,
        slot,
        Target::Region(Region {
            object: original.id.clone(),
            offset: 0,
            length: bytes as u64,
        }),
    )
    .unwrap();
    let stream = service::<InstalledStreamRuntime>(r);
    let batch = stream.open_submission_batch().unwrap();
    let proof = stream.submit_scoped(&batch, ".entry e\ne:\nmov r8,2\nxadd [data+0],r8\nmov r9,9\nmov [data+4092],r9\nmov r10,[data+4092]\nret", &env).unwrap();
    let flow = stream.create(proof.hash, &env).unwrap();
    let activities = service::<dyn Activities>(r);
    let manual = activities.set_manual_claims(true);
    let activity = stream.start(&flow, &env, &flow, None).unwrap();
    let cpu = r.require::<fn() -> u32>()();
    let counts = stream.execution_counts();
    assert_eq!(activities.next(cpu).unwrap().id, activity);
    assert_eq!(stream.drive(&activity).unwrap(), stream::Progress::Ended);
    let after = stream.execution_counts();
    activities.set_manual_claims(manual);
    assert_eq!((after.0 - counts.0, after.1 - counts.1), (1, 0));
    assert_eq!(stream.read_frame(&activity).unwrap().registers[2], 9);
    let record = objects.read(&original.id, None).unwrap();
    let mut expected = alloc::vec![0; bytes];
    expected[0] = 2;
    expected[4092] = 9;
    assert_eq!(record.data.bytes, expected);
}

pub(super) fn run(r: &Registry) {
    let code = publish(
        r,
        ".entry again\nagain:\nmov r9,1\nxadd [counter+r8],r9\nadd r11,r9\nadd r10,1\ncmp r10,r12\njb again\nret",
    );
    let mixed = publish(
        r,
        ".entry start\nstart:\nxadd [counter+r8],r9\nmov r9,[counter+r8]\nret",
    );
    let words = [AtomicU64::new(42)];
    let mut frame = NativeFrame::default();
    let view = View::Region {
        buffer: 0,
        offset: 0,
        length: 8,
    };
    assert_eq!(
        mixed.enter_atomic_words(0, &mut frame, &[&words], &[view; 2]),
        Err(ExecuteError::InvalidView)
    );
    let overflow = View::Region {
        buffer: 0,
        offset: usize::MAX - 3,
        length: 8,
    };
    assert_eq!(
        code.enter_atomic_words(0, &mut frame, &[&words], &[overflow]),
        Err(ExecuteError::InvalidView)
    );
    let two = [AtomicU64::new(0), AtomicU64::new(0)];
    let misaligned = View::Region {
        buffer: 0,
        offset: 1,
        length: 8,
    };
    assert_eq!(
        code.enter_atomic_words(0, &mut frame, &[&two], &[misaligned]),
        Ok(NativeStop::Unaligned(1))
    );
    assert_eq!(words[0].load(Ordering::SeqCst), 42);
    #[cfg(target_os = "none")]
    mixed_entry(r);
    mixed_peers(r);
    mixed_drive(r);
    wave(r, &code, 1, 0);
    wave(r, &code, LANES, 0);
    wave(r, &code, LANES, WORDS_PER_LINE);
}
