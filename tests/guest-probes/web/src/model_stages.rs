//! Optional per-request timestamps for a gateway batch. Only the quiescent serial dump formats
//! records. Request IDs choose independent shards even when the carrier changes across polls.
//! `readable` is the first notification after a blocked HTTP response read. It
//! stays zero when the first read succeeds immediately. A registration that
//! finds bytes already buffered reports when it observes them. `taken` records
//! the owner consuming the completed model result.
use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use alloc::{collections::BTreeMap, format, string::String, sync::Arc, vec::Vec};
use iface_platform::{Clock, Locked};
use iface_serial::SerialDevice;

const COLUMNS: [&str; 17] = [
    "admitted",
    "selected",
    "encoded",
    "sent",
    "first_byte",
    "parsed",
    "committed",
    "published",
    "woken",
    "taken",
    "store_ns",
    "event_ns",
    "attempts",
    "owner_low64",
    "readable",
    "first_read_begin",
    "first_output",
];
type Rows = BTreeMap<u64, [u64; COLUMNS.len()]>;
struct Capture {
    clock: Arc<dyn Clock>,
    shards: Vec<ThreadLock<Rows>>,
}
static CAPTURE: ThreadLock<Option<Arc<Capture>>> = ThreadLock::new(None);

pub(super) fn install(r: &Registry) -> bool {
    let enabled = r.get::<Arc<dyn iface_platform::BootConfig>>()
        .is_some_and(|cfg| cfg.get("MODEL_OBSERVER") == Some("calls"));
    if enabled {
        CAPTURE.with(|p| {
            *p = Some(Arc::new(Capture {
                clock: Arc::clone(r.require()),
                shards: (0..agent_base::smp::count().max(1))
                    .map(|_| ThreadLock::new(Rows::new()))
                    .collect(),
            }))
        });
    }
    enabled
}

pub(super) fn mark(kind: &'static str, id: u64, value: u64) {
    let idx = match kind {
        "model.admitted" => 0,
        "model.selected" => 1,
        "call.encoded" => 2,
        "call.sent" => 3,
        "call.first_byte" => 4,
        "call.parsed" => 5,
        "call.committed" => 6,
        "model.completed" | "model.failed" => 7,
        "model.woken" => 8,
        "model.taken" => 9,
        "call.store_ns" => 10,
        "call.event_ns" => 11,
        "call.readable" => 14,
        "call.first_read_begin" => 15,
        "model.appended" => 16,
        _ => return,
    };
    let capture = CAPTURE.with(|p| p.clone());
    let Some(capture) = capture else { return };
    let now = capture.clock.now_ns();
    capture.shards[(id as usize) % capture.shards.len()].with(|rows| {
        let times = rows.entry(id).or_default();
        if idx == 1 {
            times[12] += 1;
        }
        // The activity trace carries the full ID. Keep the same low word used
        // for requests so a collector can join IDs and detect collisions.
        if matches!(idx, 8 | 9) {
            times[13] = value;
        }
        if matches!(idx, 10 | 11) {
            times[idx] += value;
        } else if times[idx] == 0 || matches!(idx, 5..=7) {
            // The successful socket read reports its entry time after it returns.
            times[idx] = if idx == 15 { value } else { now };
        }
    });
}

pub(super) fn export_gateway(r: &Registry) -> Result<(), String> {
    let capture = CAPTURE
        .with(Option::take)
        .ok_or("gateway call capture missing")?;
    let mut completed = Vec::new();
    let mut pending = 0;
    for shard in &capture.shards {
        for (_, times) in shard.with(core::mem::take) {
            if times[9] == 0 {
                pending += 1;
            } else {
                completed.push([times[0], times[3], times[4], times[9]]);
            }
        }
    }
    r.require::<Arc<dyn SerialDevice>>()
        .write(
            format!(
                "m8 gateway calls completed={} pending={pending}\n",
                completed.len()
            )
            .as_bytes(),
        )
        .map_err(crate::err)?;
    web_agent_m8::samples::gateway(r, &completed);
    Ok(())
}

#[cfg(feature = "scenarios")]
pub(super) fn dump(serial: &dyn SerialDevice) -> Result<(), String> {
    let capture = CAPTURE.with(Option::take);
    let Some(capture) = capture else {
        return Ok(());
    };
    serial
        .write(format!("model-stage-columns {}\n", COLUMNS.join(",")).as_bytes())
        .map_err(crate::err)?;
    for shard in &capture.shards {
        for (id, times) in shard.with(core::mem::take) {
            serial
                .write(format!("model-stage {id:016x} {times:?}\n").as_bytes())
                .map_err(crate::err)?;
        }
    }
    Ok(())
}
