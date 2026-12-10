#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;
#[cfg(all(target_os = "none", feature = "queue-trace"))]
mod queue_trace;
mod recorder;
pub use recorder::Recorder;
use alloc::{format, string::String};
use core::fmt::Write;
use iface_measure::{Measurements, Record};
use iface_serial::{SerialDevice, SerialError};

fn hex(out: &mut String, text: &str) {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    for b in text.bytes() {
        out.push(char::from(DIGITS[(b >> 4) as usize]));
        out.push(char::from(DIGITS[(b & 15) as usize]));
    }
}

fn export_record(
    serial: &dyn SerialDevice,
    line: &mut String,
    r: &Record,
) -> Result<(), SerialError> {
    line.clear();
    write!(line, "measure record {} {} x", r.time_ns, r.cpu).unwrap();
    hex(line, &r.kind);
    for id in [&r.object, &r.activity, &r.cause] {
        line.push(' ');
        if let Some(id) = id {
            hex(line, &id.kind);
            write!(line, ".{:032x}", id.random).unwrap();
        } else {
            line.push('-');
        }
    }
    writeln!(line, " {}", r.value).unwrap();
    serial.write(line.as_bytes())
}

/// Export frozen rings in per-CPU FIFO order. The end record gives the host
/// the expected total, so a partial capture is distinguishable from success.
pub fn export(
    measure: &dyn Measurements,
    serial: &dyn SerialDevice,
    cpus: u32,
) -> Result<(), SerialError> {
    serial.write(b"measure begin\n")?;
    let mut count = 0;
    let mut line = String::new();
    for cpu in 0..cpus {
        loop {
            let batch = measure.drain(cpu, 64);
            if batch.lost != 0 {
                serial.write(format!("measure lost {cpu} {}\n", batch.lost).as_bytes())?;
            }
            if batch.records.is_empty() {
                break;
            }
            for r in batch.records {
                export_record(serial, &mut line, &r)?;
                count += 1;
            }
        }
        if let Some(stats) = measure.cpu_counters(cpu) {
            for (kind, value) in [
                ("cpu.measure_ns", stats.sample_ns - stats.window_start_ns),
                ("cpu.halt_ns", stats.halt_ns),
                ("cpu.halt_count", stats.halt_count),
                ("cpu.carrier_switches", stats.carrier_switches),
            ] {
                export_record(
                    serial,
                    &mut line,
                    &Record {
                        time_ns: stats.sample_ns,
                        cpu,
                        kind: kind.into(),
                        value,
                        object: None,
                        activity: None,
                        cause: None,
                    },
                )?;
                count += 1;
            }
        }
    }
    serial.write(format!("measure end {count}\n").as_bytes())
}
#[cfg(target_os = "none")]
pub fn install(r: &mut agent_assembly::Registry) {
    use alloc::sync::Arc;
    use iface_platform::BootConfig;
    let config = r.require::<Arc<dyn BootConfig>>();
    #[cfg(feature = "queue-trace")]
    let trace_queue =
        config.get("BASE_WAKE_TRACE") == Some("1") && config.get("BASE_QUEUE_TRACE") == Some("1");
    let capacity = match config.get("MEASURE_RING_CAPACITY") {
        Some(value) => value.parse::<usize>().ok().filter(|&n| (1..=32768).contains(&n))
            .expect("MEASURE_RING_CAPACITY must be between 1 and 32768"),
        None if cfg!(feature = "queue-trace") && config.get("BASE_WAKE_TRACE") == Some("1") => 32768,
        None => 2048,
    };
    let recorder = Recorder::new(agent_base::smp::count(), capacity);
    #[cfg(feature = "queue-trace")]
    let measurements: Arc<dyn Measurements> = if trace_queue {
        Arc::new(queue_trace::QueueTrace(recorder))
    } else {
        Arc::new(recorder)
    };
    #[cfg(not(feature = "queue-trace"))]
    let measurements: Arc<dyn Measurements> = Arc::new(recorder);
    r.provide(measurements);
}
#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use iface_measure::{FixedRecord, TraceId};

    #[test]
    fn drain_values_keeps_cpu_order_and_reports_overflow() {
        let recorder = Recorder::new(2, 2);
        let first = FixedRecord {
            time_ns: 11, cpu: 1, kind: "first", object: None,
            activity: None, cause: None, value: 42,
        };
        recorder.enable(true);
        recorder.record_fixed(first);
        recorder.record(FixedRecord { kind: "last", value: 23, ..first }.into());
        recorder.record_fixed(first);
        recorder.enable(false);

        let mut received = alloc::vec::Vec::new();
        let mut visit = |kind, value| received.push((kind, value));
        assert_eq!(recorder.drain_values(0, 2, &mut visit), 0);
        assert_eq!(recorder.drain_values(1, 1, &mut visit), 1);
        assert_eq!(recorder.drain_values(1, 2, &mut visit), 0);
        assert_eq!(received, [("first", 42), ("last", 23)]);
    }

    #[test]
    fn freezing_waits_for_admitted_writes_and_keeps_cpu_order() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        let recorder = Arc::new(Recorder::new(2, 512));
        let start = Arc::new(Barrier::new(3));
        recorder.enable(true);
        let handles = [0, 1].map(|cpu| {
            let recorder = recorder.clone();
            let start = start.clone();
            thread::spawn(move || {
                for value in 0..512 {
                    recorder.record_fixed(FixedRecord {
                        time_ns: value, cpu, kind: "sample", object: None,
                        activity: None, cause: None, value,
                    });
                    if value == 0 {
                        start.wait();
                    }
                }
            })
        });
        start.wait();
        recorder.enable(false);
        for cpu in 0..2 {
            let batch = recorder.drain(cpu, 512);
            assert_eq!(batch.lost, 0);
            assert!(!batch.records.is_empty());
            assert!(batch.records.iter().enumerate().all(|(i, r)| r.cpu == cpu && r.value == i as u64));
        }
        for handle in handles { handle.join().unwrap(); }
        assert!(recorder.drain(0, 512).records.is_empty());
        assert!(recorder.drain(1, 512).records.is_empty());
    }

    #[test]
    fn fixed_and_owned_inputs_share_order_window_and_full_type_identity() {
        let recorder = Recorder::new(2, 2);
        let dynamic = String::from("custom-type-α-with-a-complete-untruncated-name");
        let kind = iface_measure::names::register(&dynamic);
        let object = TraceId { kind, random: u128::MAX };
        let activity = TraceId { kind: "activity", random: 1 };
        let cause = TraceId { kind: "custom-event", random: u128::MAX - 1 };
        let row = FixedRecord {
            time_ns: 21, cpu: 1, kind: "event.delivered", object: Some(object),
            activity: Some(activity), cause: Some(cause), value: 3,
        };
        drop(dynamic);
        let original = Record::from(row);
        assert_eq!(TraceId::registered(original.object.as_ref().unwrap()), Some(object));
        recorder.enable(true);
        recorder.record(original.clone());
        recorder.record_fixed(row);
        recorder.record_fixed(FixedRecord { value: 99, ..row });
        recorder.enable(false);
        recorder.record_fixed(row);
        assert!(recorder.drain(0, 8).records.is_empty());
        let first = recorder.drain(1, 1);
        assert_eq!(first.lost, 1);
        assert_eq!(first.records.as_slice(), core::slice::from_ref(&original));
        recorder.enable(true);
        let second = FixedRecord { time_ns: 22, value: 4, ..row };
        recorder.record_fixed(second);
        let rest = recorder.drain(1, 8);
        assert_eq!(rest.lost, 0);
        assert_eq!(rest.records, [original, second.into()]);
    }
    #[test]
    fn disabled_wrap_partial_drain_and_cpu_isolation() {
        let recorder = Recorder::new(2, 2);
        let write = |cpu, value| {
            recorder.record(Record {
                time_ns: value,
                cpu,
                kind: "event.matched".into(),
                object: None,
                activity: None,
                cause: None,
                value,
            })
        };
        write(0, 0);
        recorder.enable(true);
        write(0, 1);
        write(1, 7);
        write(0, 2);
        write(0, 3);
        recorder.enable(false);
        write(1, 8);
        let batch = recorder.drain(0, 1);
        assert_eq!((batch.lost, batch.records[0].value), (1, 1));
        let batch = recorder.drain(0, 99);
        assert_eq!((batch.lost, batch.records[0].value), (0, 2));
        assert_eq!(recorder.drain(1, 99).records.len(), 1);
    }
}
