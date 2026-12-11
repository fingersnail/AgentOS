use super::*;
use iface_activity::Activities;
use iface_environment::{Region, Target, TargetKind};
use iface_object::{ObjectData, ObjectId, Objects};
use iface_stream::ProgramStreams;
use stream::Progress;

// Decode the subset emitted for this workload's complete inner loop. An
// unrecognized instruction fails the structural measurement, preventing a new
// template from silently inheriting its predecessor's instruction counts.
fn inspect(mut bytes: &[u8], access: bool, counts: &mut [u64; 5]) {
    while !bytes.is_empty() {
        let (length, category) = match bytes {
            [0x4c, 0x3b, m, 120, ..] if m & 0xc7 == 0x47 => (4, 0), // cmp index,[frame+limit]
            [0x0f, 0x80..=0x8f, _, _, _, _, ..] => (6, 1),
            [0xe9, _, _, _, _, ..] => (5, 1),
            [0x4e, 0x8b, m, sib, ..] if m & 0xc7 == 4 && sib & 0xc7 == 2 => (4, 2),
            [0x4d, 0x01, 0xc0..=0xff, ..] => (3, 3),
            [0x49, 0x81, 0xc0..=0xff, _, _, _, _, ..] => (7, 3),
            [0x80, 0x39, 0, ..] => (3, 3), // timer poll on the taken backward edge
            [0x48, 0x8b, m, _, _, _, _, ..] if m & 0xc7 == 0x86 => (7, 4), // view table
            _ => panic!(
                "unrecognized hot instruction {:02x?}",
                &bytes[..bytes.len().min(12)]
            ),
        };
        if access || category == 4 {
            counts[category] += 1;
        }
        bytes = &bytes[length..];
    }
}

pub(super) fn fast(r: &Registry) {
    let m = Measurement::new(r);
    let cpu = r.require::<fn() -> u32>()();
    let stream = service::<InstalledStreamRuntime>(r);
    let activities = service::<dyn Activities>(r);
    let environments = service::<dyn Environments>(r);
    let env = environments.create().unwrap();
    let seed = u64::from_le_bytes(m.nonce[..8].try_into().unwrap());
    let words: [u64; 8] =
        core::array::from_fn(|i| seed.rotate_left(i as u32).wrapping_add(i as u64));
    let mut bytes = alloc::vec![0xaa; 13];
    bytes.extend(words.iter().flat_map(|w| w.to_le_bytes()));
    let object = service::<dyn Objects>(r)
        .create(
            "environment-region",
            ObjectData {
                bytes,
                references: Vec::new(),
            },
        )
        .unwrap()
        .id;
    let slot = environments
        .declare(&env, "ring", TargetKind::Region, None)
        .unwrap();
    environments
        .bind(
            &env,
            slot,
            Target::Region(Region {
                object,
                offset: 13,
                length: 64,
            }),
        )
        .unwrap();
    let source = format!(
        ".entry start\nstart:\nmov r14,{}\n\
        outer:\nmov r13,0\nmov r8,0\n\
        inner:\nmov r9,[ring+r8]\nadd r10,r9\nadd r8,8\nand r8,63\n\
        add r13,1\ncmp r13,1024\njb inner\n\
        add r15,1\ncmp r15,r14\njb outer\nret",
        m.count
    );
    let batch = stream.open_submission_batch().unwrap();
    let hash = stream.submit_scoped(&batch, &source, &env).unwrap().hash;
    let mut shape = [0; 5];
    for pc in 3..=9 {
        let bytes = stream
            .native_instruction(hash, pc)
            .unwrap()
            .expect("published loop body");
        inspect(&bytes, pc == 3, &mut shape);
        m.serial
            .write(format!("region-fast pc={pc} bytes={bytes:02x?}\n").as_bytes())
            .unwrap();
    }
    let flow = stream.create(hash, &env).unwrap();
    let owner = ObjectId {
        kind: "m8".into(),
        random: u128::from_le_bytes(m.nonce),
    };
    let manual = activities.set_manual_claims(true);
    let activity = stream.start(&flow, &env, &owner, None).unwrap();
    loop {
        assert_eq!(
            activities.next(cpu).expect("scheduled region loop").id,
            activity
        );
        match stream.drive(&activity).unwrap() {
            Progress::Ended => break,
            Progress::Yielded => continue,
            other => panic!("region activity {other:?}"),
        }
    }
    let frame = stream.read_frame(&activity).unwrap();
    let sum = words.iter().copied().fold(0_u64, u64::wrapping_add);
    assert_eq!(
        frame.registers[2],
        sum.wrapping_mul(128).wrapping_mul(m.count as u64)
    );
    assert_eq!(frame.registers[5], 1024);
    assert_eq!(frame.registers[7], m.count as u64);
    activities.set_manual_claims(manual);
    // Each completed outer iteration ran the same inspected inner loop 1,024 times.
    let mut samples = Samples::new(cpu, m.count * shape.len());
    for _ in 0..frame.registers[7] {
        for (field, &value) in shape.iter().enumerate() {
            samples.record(field as u32, value);
        }
    }
    m.finish("m8-region-fast", 5, &[samples]);
}
