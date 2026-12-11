use agent_assembly::Registry;
use alloc::{format, sync::Arc, vec::Vec};
use iface_block::{BlockDevice, ScratchDisk};
use iface_environment::Environments;
use probe_sample_frame::{self as frame, Frame, Tail};
use iface_platform::{BootConfig, MemoryAccounting};
use iface_serial::SerialDevice;
use iface_stream::ProgramStreams;
use stream::InstalledStreamRuntime;

/// Owned by the measuring CPU. Export begins after every producer has finished.
struct Samples {
    cpu: u32,
    values: Vec<(u32, u64)>,
}

impl Samples {
    fn new(cpu: u32, capacity: usize) -> Self {
        assert!(cpu < 8);
        Self {
            cpu,
            values: Vec::with_capacity(capacity),
        }
    }

    fn record(&mut self, field: u32, value: u64) {
        assert!(self.values.len() < self.values.capacity());
        self.values.push((field, value));
    }
}

fn service<T: ?Sized + 'static>(r: &Registry) -> &Arc<T> {
    r.require::<Arc<T>>()
}

pub fn install(r: &mut Registry) {
    r.scenario("m8-translate", translate);
    r.scenario("m8-edge", edge);
    r.scenario("m8-measurement", measurement::run);
    r.scenario("m8-word-call", word_call);
    r.scenario("m8-region-fast", region::fast);
    r.scenario("m8-region-atomic", atomic::run);
    r.scenario("stream-atomic-entry", atomic_entry::run);
}

mod atomic;
mod atomic_entry;
mod measurement;
mod region;

struct Measurement {
    serial: Arc<dyn SerialDevice>,
    count: usize,
    nonce: [u8; 16],
    nonce_text: alloc::string::String,
    disk: Arc<dyn BlockDevice>,
}

impl Measurement {
    fn new(r: &Registry) -> Self {
        let config = service::<dyn BootConfig>(r);
        let supplied = config.get("M8_NONCE").expect("M8_NONCE");
        let nonce = frame::nonce(supplied);
        let count = config
            .get("M8_SAMPLES")
            .expect("M8_SAMPLES")
            .parse()
            .unwrap();
        Self {
            serial: service::<dyn SerialDevice>(r).clone(),
            count,
            nonce,
            nonce_text: supplied.to_ascii_lowercase(),
            disk: r.require::<ScratchDisk>().0.clone(),
        }
    }

    fn finish(&self, name: &str, fields: u32, rings: &[Samples]) {
        let fields = fields as usize;
        let mut counts = alloc::vec![0; fields];
        for ring in rings {
            for &(field, _) in &ring.values {
                counts[field as usize] += 1;
            }
        }
        let capacity = counts.into_iter().max().unwrap_or(0).max(1);
        let mut frame = Frame::new(self.nonce, fields, capacity);
        for ring in rings {
            for &(field, value) in &ring.values {
                frame.push(field as usize, ring.cpu, value);
            }
        }
        let sector = self.disk.block_size();
        let bytes = frame.finish(sector, &[], Tail::None);
        assert!(bytes.len() / sector <= self.disk.block_count() as usize);
        let stride = sector * 16;
        for (i, part) in bytes.chunks(stride).enumerate() {
            self.disk
                .write_blocks((i * 16) as u64, part)
                .expect("M8 scratch write");
        }
        let line = frame::completion(&self.nonce_text, name);
        self.serial.write(line.as_bytes()).expect("M8 serial");
    }
}

fn translate(r: &Registry) {
    use stream::SubmissionEvent;
    let stream = service::<InstalledStreamRuntime>(r);
    let batch = stream.open_submission_batch().unwrap();
    let m = Measurement::new(r);
    let memory = service::<dyn MemoryAccounting>(r);
    let clock = service::<dyn iface_platform::Clock>(r);
    let mut stages = Vec::with_capacity(m.count);
    let env = service::<dyn Environments>(r).create().unwrap();
    let mut samples = Samples::new(r.require::<fn() -> u32>()(), m.count * 4);
    let pairs: Vec<_> = (0..64)
        .map(|i| {
            [
                format!(".entry a\na:\nmov r8,{}\nsub r8,r9\nret", 2 * i),
                format!(".entry b\nb:\nadd r9,{}\nimul r9,r8\nret", 2 * i + 1),
            ]
        })
        .collect();
    stream.reclaim_code_cache();
    for index in 0..m.count {
        let pair = &pairs[index % pairs.len()];
        let mut published = None;
        let mut ticks = [0; 7];
        stream
            .observe_submissions(&batch, &env, &mut |event| match event {
                SubmissionEvent::Translation { elapsed_ns, batch_size } => {
                    samples.record(0, elapsed_ns);
                    published = Some(batch_size);
                }
                SubmissionEvent::Publication(stage) => ticks[stage as usize] = clock.now_ns(),
                SubmissionEvent::CacheHit(_) => {}
            })
            .expect("submission batch")
            .submit_batch(&[&pair[0], &pair[1]])
            .expect("translate and seal");
        if let Some(count) = published {
            samples.record(1, count as u64);
            if ticks[0] != 0 && ticks.windows(2).all(|w| w[0] <= w[1]) {
                stages.push(ticks);
            }
        }
        let before = memory.snapshot().frame_bytes;
        stream.reclaim_code_cache();
        let after = memory.snapshot().frame_bytes;
        samples.record(2, before.saturating_sub(after));
    }
    for (i, phase) in ["emit", "stage", "allocate", "copy", "seal", "install"]
        .iter()
        .enumerate()
    {
        let mut times: Vec<_> = stages.iter().map(|t| t[i + 1] - t[i]).collect();
        if !times.is_empty() {
            times.sort_unstable();
            let n = times.len();
            let percentile = |p: usize| times[(n * p).div_ceil(100) - 1];
            m.serial
                .write(
                    format!(
                        "translate phase={phase} n={n} p50_ns={} p99_ns={}\n",
                        percentile(50),
                        percentile(99)
                    )
                    .as_bytes(),
                )
                .unwrap();
        }
    }
    m.finish("m8-translate", 3, &[samples]);
}

fn edge(r: &Registry) {
    use iface_activity::Activities;
    use iface_object::ObjectId;
    use iface_stream::{Edit, Exit};
    use stream::Progress;

    let m = Measurement::new(r);
    let cpu = r.require::<fn() -> u32>()();
    let stream = service::<InstalledStreamRuntime>(r);
    let batch = stream.open_submission_batch().unwrap();
    let activities = service::<dyn Activities>(r);
    let env = service::<dyn Environments>(r).create().unwrap();
    let owner = ObjectId {
        kind: "m8".into(),
        random: u128::from_le_bytes(m.nonce),
    };
    let iterations = m.count.div_ceil(2) + 1;
    let first = stream
        .submit_scoped(&batch, ".entry a\n.exit next\na:\nadd r8,1\nexit next", &env)
        .unwrap()
        .hash;
    let last = stream.submit_scoped(&batch, &format!(".entry b\n.exit again\nb:\ncmp r8,{iterations}\njb repeat\nret\nrepeat:\nexit again"), &env).unwrap().hash;
    let flow = stream.create(first, &env).unwrap();
    for (from, to) in [(first, last), (last, first)] {
        stream
            .edit(
                &flow,
                Edit::Append {
                    edge: Exit {
                        fragment: from,
                        number: 0,
                    },
                    fragment: to,
                },
            )
            .unwrap();
    }
    let manual = activities.set_manual_claims(true);
    let activity = stream.start(&flow, &env, &owner, None).unwrap();
    assert_eq!(
        activities.next(cpu).expect("scheduled edge activity").id,
        activity
    );
    // This first boundary publishes the two edits. The measured flow thereafter
    // has no staged edits or observation points.
    assert_eq!(
        stream.step(&activity).unwrap(),
        Progress::Boundary(Exit {
            fragment: first,
            number: 0
        })
    );
    let expected = (iterations - 1) * 2;
    let mut samples = Samples::new(cpu, expected * 2);
    let mut edges = 0;
    loop {
        let result = stream
            .drive_observing_transfers(
                &activity,
                Some(&mut |sample| {
                    if let Some(ns) = sample.ns {
                        samples.record(0, ns);
                    }
                    samples.record(1, u64::from(!sample.native));
                    edges += 1;
                }),
            )
            .expect("drive edge activity");
        match result {
            Progress::Ended => break,
            Progress::Yielded => assert_eq!(
                activities.next(cpu).expect("resume edge activity").id,
                activity
            ),
            other => panic!("edge activity {other:?}"),
        }
    }
    assert_eq!(
        stream.read_frame(&activity).unwrap().registers[0],
        iterations as u64
    );
    assert_eq!(edges, expected);
    activities.set_manual_claims(manual);
    m.finish("m8-edge", 2, &[samples]);
}

fn word_call(r: &Registry) {
    use iface_activity::Activities;
    use iface_environment::Builtins;
    use iface_object::ObjectId;
    use iface_platform::Clock;
    use stream::Progress;

    let m = Measurement::new(r);
    let cpu = r.require::<fn() -> u32>()();
    let stream = service::<InstalledStreamRuntime>(r);
    let batch = stream.open_submission_batch().unwrap();
    let activities = service::<dyn Activities>(r);
    let env = service::<dyn Environments>(r).create().unwrap();
    let owner = ObjectId {
        kind: "m8".into(),
        random: u128::from_le_bytes(m.nonce),
    };
    let names = service::<dyn Builtins>(r).word_interfaces();
    let mut covered = alloc::vec![false; names.len()];
    let code = format!(
        ".entry again\n.interface clock.now () -> (u64)\nagain:\n\
         call clock.now () -> (r15)\ncmp r15,r13\njb failed\nmov r13,r15\n\
         add r14,1\ncmp r14,{}\njb again\nret\nfailed:\nmov r12,1\nret",
        m.count
    );
    let hash = stream.submit_scoped(&batch, &code, &env).expect("submit clock loop").hash;
    let flow = stream.create(hash, &env).unwrap();
    let manual = activities.set_manual_claims(true);
    let activity = stream.start(&flow, &env, &owner, None).unwrap();
    let clock = service::<dyn Clock>(r);
    let mut samples = Samples::new(cpu, m.count * 3);
    let mut calls = 0;
    let before = clock.now_ns();
    loop {
        assert_eq!(
            activities.next(cpu).expect("scheduled word caller").id,
            activity
        );
        let progress = stream
            .drive_observing_transfers(
                &activity,
                Some(&mut |sample| {
                    let Some(interface) = sample.interface else {
                        return;
                    };
                    if let Some(ns) = sample.ns {
                        samples.record(0, ns);
                    }
                    samples.record(1, u64::from(!sample.native));
                    let index = names
                        .iter()
                        .position(|n| n == interface)
                        .expect("installed word provider");
                    covered[index] |= sample.native;
                    calls += 1;
                }),
            )
            .unwrap();
        match progress {
            Progress::Ended => break,
            Progress::Yielded => continue,
            other => panic!("word activity {other:?}"),
        }
    }
    let after = clock.now_ns();
    let frame = stream.read_frame(&activity).unwrap();
    assert_eq!(frame.registers[4], 0, "clock went backwards");
    assert_eq!(frame.registers[6], m.count as u64);
    assert!((before..=after).contains(&frame.registers[7]));
    assert_eq!(calls, m.count);
    let missing: Vec<_> = names
        .iter()
        .zip(&covered)
        .filter_map(|(n, c)| (!c).then_some(n))
        .collect();
    for _ in 0..calls {
        samples.record(2, missing.len() as u64);
    }
    m.serial
        .write(format!("word interfaces {names:?}, uncovered {missing:?}\n").as_bytes())
        .expect("word interface report");
    activities.set_manual_claims(manual);
    m.finish("m8-word-call", 3, &[samples]);
}
