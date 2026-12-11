use super::*;
use agent_base::sync::ThreadLock;
use alloc::vec;
use core::sync::atomic::{AtomicBool, Ordering};
use iface_block::BlockError;
use iface_serial::SerialError;

struct Disk {
    bytes: ThreadLock<Vec<u8>>,
    fail_write: AtomicBool,
}

impl Disk {
    fn new(blocks: usize) -> Arc<Self> {
        Arc::new(Self {
            bytes: ThreadLock::new(vec![0xa5; blocks * 512]),
            fail_write: AtomicBool::new(false),
        })
    }
}
impl BlockDevice for Disk {
    fn block_size(&self) -> usize {
        512
    }
    fn block_count(&self) -> u64 {
        self.bytes.with(|b| (b.len() / 512) as u64)
    }
    fn read_blocks(&self, _: u64, _: &mut [u8]) -> Result<(), BlockError> {
        unreachable!()
    }
    fn write_blocks(&self, first: u64, src: &[u8]) -> Result<(), BlockError> {
        if self.fail_write.load(Ordering::Relaxed) {
            return Err(BlockError::Io);
        }
        assert_eq!(src.len() % 512, 0);
        self.bytes.with(|b| {
            let start = first as usize * 512;
            b.get_mut(start..start + src.len())
                .ok_or(BlockError::Bounds)?
                .copy_from_slice(src);
            Ok(())
        })
    }
}
struct Serial(ThreadLock<Vec<u8>>);
impl Serial {
    fn new() -> Arc<Self> {
        Arc::new(Self(ThreadLock::new(Vec::new())))
    }
}
impl SerialDevice for Serial {
    fn write(&self, bytes: &[u8]) -> Result<(), SerialError> {
        self.0.with(|out| out.extend_from_slice(bytes));
        Ok(())
    }
    fn try_read(&self) -> Result<Option<u8>, SerialError> {
        Ok(None)
    }
}

#[test]
fn typed_rings_preserve_cpu_order_report_overflow_and_close_once() {
    let serial = Serial::new();
    let trace = Exporter::with_cpus(None, serial.clone(), true, 2);
    let sample = TraceSample {
        time_ns: 11,
        kind: "work",
        object: Some(iface_measure::TraceId {
            kind: "agent",
            random: 3,
        }),
        activity: None,
        value: 0,
    };
    for value in 0..64 {
        trace
            .record_sample(0, TraceSample { value, ..sample })
            .unwrap();
    }
    assert_eq!(trace.record_sample(0, sample), Err(TraceError::Full));
    trace.record_sample(1, sample).unwrap();
    serial.0.with(|s| assert!(s.is_empty()));
    trace.drain_samples(1);
    let summary = trace.finish();
    assert_eq!((summary.count, summary.lost), (65, 1));
    assert_eq!(trace.finish(), summary);
    assert_eq!(trace.record_sample(1, sample), Err(TraceError::Finished));
    serial.0.with(|bytes| {
        let mut rows = core::str::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str::<Value>(s.strip_prefix("m5 record ").unwrap()).unwrap());
        let first = rows.next().unwrap();
        assert_eq!(first["cpu"], 1);
        assert_eq!(first["object"], "agent_00000000000000000000000000000003");
        for (i, row) in rows.enumerate() {
            assert_eq!(row["cpu"], 0);
            assert_eq!(row["value"], i);
        }
    });
}

#[test]
fn batches_are_jsonl_with_committed_length_and_no_serial_payload() {
    let disk = Disk::new(2048);
    let serial = Serial::new();
    let trace = Exporter::new(Some(disk.clone()), serial.clone(), false);
    let mut expected = Vec::new();
    for i in 0..10001 {
        let value = json!({"kind":"wake", "time_ns":i, "label":"多行\n值"});
        trace.record(&value).unwrap();
        expected.extend(serde_json::to_vec(&value).unwrap());
        expected.push(b'\n');
    }
    disk.bytes.with(|b| assert_eq!(&b[..HEADER], &[0; HEADER]));
    let summary = trace.finish();
    assert_eq!(
        summary,
        TraceSummary {
            channel: "disk",
            count: 10001,
            lost: 0
        }
    );
    assert_eq!(trace.finish(), summary);
    assert_eq!(
        trace.record(&json!({"kind":"late"})),
        Err(TraceError::Finished)
    );
    disk.bytes.with(|b| {
        assert_eq!(&b[..8], MAGIC);
        assert_eq!(
            u64::from_le_bytes(b[8..16].try_into().unwrap()),
            expected.len() as u64
        );
        assert_eq!(&b[16..16 + expected.len()], &expected);
    });
    serial.0.with(|b| assert!(b.is_empty()));
}

#[test]
fn short_disk_drops_whole_records_and_uncertain_writes_count_as_lost() {
    let disk = Disk::new(1);
    let trace = Exporter::new(Some(disk.clone()), Serial::new(), false);
    let small = json!({"kind":"ok"});
    trace.record(&small).unwrap();
    assert_eq!(
        trace.record(&json!({"kind":"long","data":"x".repeat(512)})),
        Err(TraceError::Full)
    );
    assert_eq!(
        trace.record(&json!({"time_ns":1})),
        Err(TraceError::InvalidRecord)
    );
    assert_eq!(
        trace.finish(),
        TraceSummary {
            channel: "disk",
            count: 1,
            lost: 2
        }
    );
    let expected = alloc::format!("{small}\n");
    disk.bytes
        .with(|b| assert_eq!(&b[16..16 + expected.len()], expected.as_bytes()));

    let again = Exporter::new(Some(disk.clone()), Serial::new(), false);
    again.record(&small).unwrap();
    disk.fail_write.store(true, Ordering::Relaxed);
    assert_eq!(
        again.finish(),
        TraceSummary {
            channel: "disk",
            count: 0,
            lost: 1
        }
    );
    disk.bytes.with(|b| assert_eq!(&b[..16], &[0; 16]));
}

#[test]
fn serial_fallback_and_explicit_override_match_and_clear_stale_header() {
    let disk = Disk::new(1);
    for (device, force) in [
        (None, false),
        (Some(disk.clone() as Arc<dyn BlockDevice>), true),
    ] {
        let serial = Serial::new();
        let trace = Exporter::new(device, serial.clone(), force);
        trace
            .record(&json!({"kind":"sample","time_ns":17}))
            .unwrap();
        assert_eq!(
            trace.finish(),
            TraceSummary {
                channel: "serial",
                count: 1,
                lost: 0
            }
        );
        serial
            .0
            .with(|b| assert_eq!(b, b"m5 record {\"kind\":\"sample\",\"time_ns\":17}\n"));
    }
    disk.bytes.with(|b| assert_eq!(&b[..16], &[0; 16]));
}

#[test]
fn frozen_rings_preserve_wrap_loss_and_late_drains_leave_the_snapshot_stable() {
    let trace = Exporter::new(None, Serial::new(), false);
    let ring = agent_measure::Recorder::new(1, 1);
    let fill = || {
        ring.enable(true);
        for i in 0..2 {
            ring.record(iface_measure::Record {
                cpu: 0,
                time_ns: i,
                kind: "event.test".into(),
                value: i,
                object: None,
                activity: None,
                cause: None,
            });
        }
        ring.enable(false);
    };
    fill();
    trace.drain_cpu(&ring, 0);
    let done = trace.finish();
    assert_eq!((done.count, done.lost), (1, 1));
    fill();
    trace.drain_cpu(&ring, 0);
    assert_eq!(trace.finish(), done);
    let remaining = ring.drain(0, 2);
    assert_eq!((remaining.records.len(), remaining.lost), (1, 1));
}
