use agent_assembly::Registry;
use agent_base::sha256::{Digest, Sha256};
use alloc::{format, sync::Arc, vec, vec::Vec};
use iface_activity::{Activities, State};
use iface_environment::{Builtins, Environments};
use iface_environment::{Region, Target, TargetKind};
use iface_kernel::{Call, CallOutcome, Value};
use iface_object::{ObjectData, Objects};
use iface_platform::BootFiles;
use iface_platform::{BootConfig, Clock};

pub(super) fn getpid(r: &Registry) {
    run(
        r,
        "getpid",
        include_bytes!(concat!(env!("OUT_DIR"), "/getpid")),
    );
}
pub(super) fn file_read(r: &Registry) {
    run(
        r,
        "file-read",
        include_bytes!(concat!(env!("OUT_DIR"), "/file-read")),
    );
}
pub(super) fn fork(r: &Registry) {
    run(r, "fork", include_bytes!(concat!(env!("OUT_DIR"), "/fork")));
}
fn run(r: &Registry, case: &str, elf: &[u8]) {
    let config = r.require::<Arc<dyn BootConfig>>();
    let count: usize = config.get("M8_SAMPLES").unwrap().parse().unwrap();
    assert!((1..=1_000_000).contains(&count));
    let env = r.require::<Arc<dyn Environments>>().create().unwrap();
    if case == "file-read" {
        let files = r.require::<Arc<dyn BootFiles>>();
        let bytes = files.get("m8-ro.bin").unwrap();
        assert_eq!(bytes.len(), 4096);
        let object = r
            .require::<Arc<dyn Objects>>()
            .create(
                "linux-readonly-file",
                ObjectData {
                    bytes: bytes.to_vec(),
                    references: vec![],
                },
            )
            .unwrap()
            .id;
        let envs = r.require::<Arc<dyn Environments>>();
        let slot = envs
            .declare(&env, "m8-ro", TargetKind::Region, Some("/m8-ro.bin"))
            .unwrap();
        envs.bind(
            &env,
            slot,
            Target::Region(Region {
                object,
                offset: 0,
                length: 4096,
            }),
        )
        .unwrap();
    }
    let caller = super::caller(r, &env, iface_context::SegmentKind::System).0;
    let activities = r.require::<Arc<dyn Activities>>();
    let invoke = |name: &str, arguments: Vec<Value>| {
        let CallOutcome::Returned(out) = r
            .require::<Arc<dyn Builtins>>()
            .invoke(
                &caller,
                Call {
                    name: name.into(),
                    arguments,
                },
            )
            .unwrap()
        else {
            panic!("pending {name}")
        };
        out
    };
    let program = invoke("linux.import", vec![Value::Bytes(elf.to_vec())]);
    let [Value::Object(program)] = program.as_slice() else {
        panic!("expected program")
    };
    let nonce = crate::samples::nonce(r);
    let tag = u64::from_le_bytes(nonce[..8].try_into().unwrap());
    let argv = if case == "fork" {
        format!(r#"["fork","{count}","{tag:016x}"]"#)
    } else {
        format!(r#"["{case}","{count}"]"#)
    };
    let window = (case == "fork").then(|| super::devices::Window::start(r));
    let started = invoke(
        "linux.run",
        vec![
            Value::Object(env),
            Value::Text(format!("{program}")),
            Value::Text(argv),
            Value::Text("[]".into()),
            Value::Bool(false),
        ],
    );
    let [Value::Object(child)] = started.as_slice() else {
        panic!("expected child")
    };
    activities.delegate_to_executor(child);
    while !matches!(activities.get_shared(child).unwrap().state, State::Ended(_)) {
        agent_base::carriers::yield_to_ready();
    }
    let result = invoke("linux.result", vec![Value::Object(child.clone())]);
    let [Value::I64(0), Value::Object(output)] = result.as_slice() else {
        panic!("{case} failed: {result:?}")
    };
    let samples = r
        .require::<Arc<dyn Objects>>()
        .read(output, None)
        .unwrap()
        .data
        .bytes;

    let hz = r
        .require::<Arc<dyn Clock>>()
        .tsc_parameters()
        .unwrap()
        .frequency_hz()
        .get();
    let fields = match case {
        "file-read" => 5,
        "fork" => 7,
        _ => 1,
    };
    let mut frame = crate::samples::Frame::new(r, fields, count);
    let mut emit = |field, cpu: u64, value| frame.push(field, u32::try_from(cpu).unwrap(), value);
    let word = |bytes: &[u8]| u64::from_le_bytes(bytes[..8].try_into().unwrap());
    let ns = |ticks: u64| (u128::from(ticks) * 1_000_000_000 / u128::from(hz)) as u64;
    if case == "file-read" {
        assert_eq!(samples.len(), 4104 + count * 48);
        let tag = word(&Sha256::digest(&samples[..4096]));
        let ready = word(&samples[4096..]);
        let (single, parallel) = samples[4104..].split_at(count * 24);
        for (a, b) in single.chunks_exact(24).zip(parallel.chunks_exact(24)) {
            let cpu = word(&b[8..]);
            emit(0, word(&a[8..]), ns(word(a)));
            emit(1, cpu, ns(word(b)));
            emit(2, cpu, ready);
            emit(3, cpu, word(&a[16..]) + word(&b[16..]));
            emit(4, cpu, tag);
        }
    } else if case == "fork" {
        let [swap, scratch] = window.unwrap().end(r, "fork");
        let operations = swap.reads + swap.writes + scratch.reads + scratch.writes;
        assert_eq!(samples.len(), count * (16 + 40));
        let (captured, rows) = samples.split_at(16 * count);
        let expected = format!("{tag:016x}");
        for (stdout, row) in captured.chunks_exact(16).zip(rows.chunks_exact(40)) {
            let cpu = word(&row[8..]);
            let status = word(&row[16..]);
            let observed = word(&row[24..]);
            emit(0, cpu, ns(word(row)));
            emit(1, cpu, u64::from(status != u64::from(1 + nonce[0] % 125)));
            emit(
                2,
                cpu,
                u64::from(word(&row[32..]) != 0 || stdout != expected.as_bytes()),
            );
            emit(5, cpu, status);
            emit(6, cpu, observed);
            if operations == 0 {
                emit(3, cpu, operations);
                emit(4, cpu, operations);
            }
        }
        // A zero device delta proves zero for each contained fork and write.
        // If there was traffic, retain the window evidence without attributing
        // a shared submission to either operation.
        if operations == 0 {
            frame.finish();
        } else {
            frame.finish_missing(&[3, 4]);
        }
        return;
    } else {
        assert_eq!(samples.len(), count * 16);
        for sample in samples.chunks_exact(16) {
            emit(0, word(&sample[8..]), ns(word(sample)));
        }
    }
    frame.finish();
}
