use super::*;
use agent_base::sync::ThreadLock;
use alloc::collections::BTreeMap;
use iface_activity::Activities;
use iface_environment::{Region, Target, TargetKind};
use iface_measure::{AllocationMeter, Measurements, sampler_locks};
use iface_object::{ObjectData, ObjectId, Objects};
use iface_platform::Locked;
use iface_stream::{Edit, Exit, ProgramStreams};
use stream::{Progress, SamplingAudit, SamplingCost, SamplingMode, TransferProfile};

#[derive(Default)]
struct Iteration {
    // A region edge executed in a native group has an admitted page view.
    paths: [u64; 5],
    cost: SamplingCost,
    lost: u64,
}

fn witness(rows: &[Iteration]) -> alloc::string::String {
    let mut n = [0; 5];
    for row in rows {
        for (total, count) in n.iter_mut().zip(row.paths) {
            *total += count;
        }
    }
    format!(
        "{{\"direct_edge\":{},\"dispatch_edge\":{},\"direct_word\":{},\"dispatch_word\":{},\"direct_region_edge\":{}}}",
        n[0], n[1], n[2], n[3], n[4]
    )
}

pub(super) fn run(r: &Registry) {
    let m = Measurement::new(r);
    let cpu = r.require::<fn() -> u32>()();
    let stream = service::<InstalledStreamRuntime>(r);
    let activities = service::<dyn Activities>(r);
    let environments = service::<dyn Environments>(r);
    let metrics = service::<dyn Measurements>(r);
    let allocs = r.require::<AllocationMeter>().cpu(cpu);
    let previous = metrics.enabled();
    metrics.enable(false);

    // Check the allocator and the sampler's lock counter on this CPU.
    let start = allocs.read().allocations;
    drop(core::hint::black_box(alloc::boxed::Box::new(m.count)));
    assert!(allocs.read().allocations > start);
    let before = sampler_locks::count(cpu);
    {
        let _window = sampler_locks::Window::open(cpu);
        drop(metrics.drain(cpu, 0));
        assert_eq!(
            sampler_locks::count(cpu),
            before,
            "empty per-CPU drain took a lock"
        );
        // Disabling the measurement window acquires the recorder's control lock.
        metrics.enable(false);
        assert_eq!(sampler_locks::count(cpu) - before, 1);
    }
    sampler_locks::acquiring(cpu);
    assert_eq!(sampler_locks::count(cpu) - before, 1);

    let env = environments.create().unwrap();
    let seed = u64::from_le_bytes(m.nonce[..8].try_into().unwrap()) | 1;
    let word = service::<dyn Objects>(r)
        .create(
            "environment-region",
            ObjectData {
                bytes: seed.to_le_bytes().to_vec(),
                references: Vec::new(),
            },
        )
        .unwrap()
        .id;
    let slot = environments
        .declare(&env, "word", TargetKind::Region, None)
        .unwrap();
    environments
        .bind(
            &env,
            slot,
            Target::Region(Region {
                object: word,
                offset: 0,
                length: 8,
            }),
        )
        .unwrap();
    let iterations = m.count + 1;
    let code = format!(
        ".entry pass\n.interface clock.now () -> (u64)\n.exit again\npass:\n\
        cmp r14,{iterations}\njae done\nmov r8,[word+0]\nadd r10,r8\n\
        call clock.now () -> (r15)\ncmp r15,r13\njb failed\nmov r13,r15\n\
        add r14,1\nexit again\ndone:\nret\nfailed:\nmov r12,1\nret"
    );
    let batch = stream.open_submission_batch().unwrap();
    let hash = stream.submit_scoped(&batch, &code, &env).unwrap().hash;
    let flow = stream.create(hash, &env).unwrap();
    let edge = Exit {
        fragment: hash,
        number: 0,
    };
    stream
        .edit(
            &flow,
            Edit::Append {
                edge,
                fragment: hash,
            },
        )
        .unwrap();
    let owner = ObjectId {
        kind: "m8".into(),
        random: u128::from_le_bytes(m.nonce),
    };
    let manual = activities.set_manual_claims(true);
    // Base builds the page descriptors inside Graph::enter in both native routines.
    // Pair their gross allocator counts by the actual admitted graph before attributing
    // extra work to sampling. Subsequent phases are charged in full.
    // The allocator counts every carrier on this CPU. The private thread lock defers
    // carrier handoff for each resident driver slice while hardware interrupts stay
    // enabled. Release it between slices and before a scheduler claim.
    let lane = ThreadLock::new(());
    let mut plain_entries = BTreeMap::new();
    let mut execute = |mode| {
        let id = stream.start(&flow, &env, &owner, None).unwrap();
        assert_eq!(activities.next(cpu).unwrap().id, id);
        // Publish the edit and admit the binding frame before the measured laps.
        loop {
            match stream.step(&id).unwrap() {
                Progress::Continue => {}
                Progress::Boundary(e) if e == edge => break,
                other => panic!("measurement warmup {other:?}"),
            }
        }
        let audit = SamplingAudit::new(cpu, allocs);
        let mut profile = TransferProfile::new(cpu, mode, 2 * m.count, 6 * m.count + 8);
        metrics.enable(mode != SamplingMode::Off);
        loop {
            let progress = lane.with(|_| stream.step_profiled(&id, &mut profile, &audit)).unwrap();
            match progress {
                Progress::Continue | Progress::Boundary(_) => {}
                Progress::Ended => break,
                Progress::Yielded => assert_eq!(activities.next(cpu).unwrap().id, id),
                other => panic!("measurement drive {other:?}"),
            }
        }
        metrics.enable(false);
        assert_eq!(profile.dropped(), 0);
        let frame = stream.read_frame(&id).unwrap();
        assert_eq!(frame.registers[4], 0, "business clock went backwards");
        assert_ne!(frame.registers[7], 0);
        assert_eq!(frame.registers[6], iterations as u64);
        assert_eq!(frame.registers[2], seed.wrapping_mul(iterations as u64));
        let stamps = profile.paths().iter().filter(|p| p.ns.is_some()).count();
        match mode {
            SamplingMode::Timed => {
                assert!(stamps > 0);
                assert!(
                    profile
                        .metrics()
                        .iter()
                        .any(|&(kind, stamp, _)| kind == "kernel.call" && stamp != 0)
                );
            }
            _ => {
                assert_eq!(stamps, 0);
                assert!(profile.metrics().is_empty());
            }
        }

        let mut rows = Vec::with_capacity(m.count);
        let mut row = Iteration::default();
        let mut prev = SamplingCost::default();
        let mut lost = 0;
        for path in profile.paths() {
            let index = usize::from(path.word) * 2 + usize::from(!path.native);
            row.paths[index] += 1;
            if path.word {
                continue;
            }
            row.paths[4] += u64::from(path.region);
            row.cost.allocations = path.cost.allocations - prev.allocations;
            row.cost.locks = path.cost.locks - prev.locks;
            row.lost = path.lost - lost;
            rows.push(core::mem::take(&mut row));
            prev = path.cost;
            lost = path.lost;
        }
        let mut pos = 0;
        let mut lap = 0;
        let mut gross = 0;
        for entry in profile.native_entries() {
            for path in &profile.paths()[pos..entry.after_paths] {
                lap += usize::from(!path.word);
            }
            pos = entry.after_paths;
            let shape = (entry.fragment, entry.blocks, entry.regions, entry.bytes);
            if mode == SamplingMode::Off {
                let baseline = plain_entries.entry(shape).or_insert(entry.allocations);
                assert_eq!(*baseline, entry.allocations, "unstable plain native entry");
            } else {
                let baseline = plain_entries.get(&shape).expect("unmatched native entry");
                rows[lap.min(m.count - 1)].cost.allocations +=
                    entry.allocations.abs_diff(*baseline);
            }
            gross += entry.allocations;
        }
        assert!(!profile.native_entries().is_empty());
        m.serial.write(format!("measurement native entries={} gross_allocations={} locks={} sampling_allocations={} valid_timestamps={} lost={}\n",
            profile.native_entries().len(), gross, audit.cost().locks, audit.cost().allocations, stamps, profile.lost_stamps()).as_bytes()).unwrap();
        assert_eq!(rows.len(), m.count);
        assert_eq!(row.paths, [0; 5]);
        let last = rows.last_mut().unwrap();
        last.cost.allocations += audit.cost().allocations - prev.allocations;
        last.cost.locks += audit.cost().locks - prev.locks;
        last.lost += profile.lost_stamps() - lost;
        rows
    };
    let off = execute(SamplingMode::Off);
    assert!(
        off.iter()
            .any(|r| r.paths[0] != 0 && r.paths[2] != 0 && r.paths[4] != 0)
    );
    let on = execute(SamplingMode::Timed);
    let lost = execute(SamplingMode::MissingClock);
    activities.set_manual_claims(manual);
    metrics.enable(previous);
    let mut samples = Samples::new(cpu, m.count * 6);
    for ((a, b), c) in off.iter().zip(&on).zip(&lost) {
        samples.record(
            0,
            a.paths
                .iter()
                .zip(b.paths)
                .filter(|(x, y)| **x != *y)
                .count() as u64,
        );
        samples.record(
            1,
            a.paths
                .iter()
                .zip(c.paths)
                .filter(|(x, y)| **x != *y)
                .count() as u64,
        );
        samples.record(2, b.cost.locks + c.cost.locks);
        samples.record(3, b.cost.allocations + c.cost.allocations);
        samples.record(4, a.paths.iter().filter(|n| **n != 0).count() as u64);
        samples.record(5, c.lost);
    }
    m.serial
        .write(
            format!(
                "m8 witness {} m8-measurement {{\"off\":{},\"on\":{},\"lost\":{}}}\n",
                m.nonce_text,
                witness(&off),
                witness(&on),
                witness(&lost)
            )
            .as_bytes(),
        )
        .unwrap();
    m.finish("m8-measurement", 6, &[samples]);
}
