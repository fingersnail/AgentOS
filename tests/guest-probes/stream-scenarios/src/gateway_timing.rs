//! Opt-in observation of the ordinary web gateway. A short carrier drains the
//! production scheduler rings. Metadata lookup and serial export follow the
//! last reply, so a burst of transitions cannot block behind serial writes.
use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use alloc::{boxed::Box, collections::BTreeMap, format, string::ToString, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use iface_activity::{Activities, ResumeState};
use iface_measure::Measurements;
use iface_object::ObjectId;
use iface_platform::{Carriers, Clock, Interrupt, Locked};
use iface_serial::SerialDevice;
use serde_json::json;

static OBSERVER: ThreadLock<Option<Arc<Observer>>> = ThreadLock::new(None);
const PERIOD_NS: u64 = 4_000_000;

#[derive(Default)]
struct Changes {
    ready: Vec<[u64; 2]>,
    leaving: Vec<[u64; 2]>,
}

#[derive(Default)]
struct Samples {
    activities: BTreeMap<ObjectId, Changes>,
    requests: Vec<(ObjectId, u64)>,
    lost: u64,
}

struct Observer {
    source: Arc<dyn Measurements>,
    activities: Arc<dyn Activities>,
    clock: Arc<dyn Clock>,
    carriers: Arc<dyn Carriers>,
    serial: Arc<dyn SerialDevice>,
    queued: AtomicBool,
    next: AtomicU64,
    samples: ThreadLock<Samples>,
}

impl Observer {
    fn drain(&self) -> bool {
        let mut received = false;
        for cpu in 0..agent_base::smp::count() {
            let batch = self.source.drain(cpu, 2048);
            received |= !batch.records.is_empty();
            self.samples.with(|s| {
                s.lost += batch.lost;
                for r in batch.records {
                    if r.kind == "model.request" {
                        if let Some(id) = r.object {
                            s.requests.push((id, r.time_ns));
                        }
                    } else if r.kind.starts_with("activity.state.")
                        && let Some(id) = r.activity
                    {
                        let changes = s.activities.entry(id).or_default();
                        let interval = [r.time_ns.saturating_sub(r.value), r.time_ns];
                        if r.kind == "activity.state.running" {
                            changes.ready.push(interval);
                        } else {
                            changes.leaving.push(interval);
                        }
                    }
                }
            });
        }
        received
    }

    fn export(&self) {
        let samples = self.samples.with(core::mem::take);
        // Emit outside recorder and scheduler locks. Input/environment identify
        // child Linux and stream activities even if the parent is suspended.
        for (id, spans) in samples.activities {
            let activity = self.activities.get_shared(&id).ok();
            let native = activity
                .as_ref()
                .is_some_and(|a| !matches!(a.start.resume, ResumeState::System { .. }));
            if spans.ready.is_empty() && !native {
                continue;
            }
            let meta = activity.as_ref().map(|a| {
                let class = match a.start.resume {
                    ResumeState::System { .. } => "system",
                    ResumeState::Stream { .. } => "stream",
                    ResumeState::Linux { .. } => "linux",
                };
                (
                    class,
                    a.start.environment.to_string(),
                    a.start.input.as_ref().map(ToString::to_string),
                    a.start.parent.as_ref().map(ToString::to_string),
                    a.start.agent.to_string(),
                )
            });
            // A completed tool job can be reaped before export. Its stamped
            // transitions still belong to its ID even when metadata has expired.
            self.write(json!({"activity": id.to_string(), "meta": meta, "ready": spans.ready, "leaving": spans.leaving}));
        }
        for chunk in samples.requests.chunks(128) {
            let requests: Vec<_> = chunk.iter().map(|(id, ns)| (id.to_string(), ns)).collect();
            self.write(json!({"requests": requests}));
        }
        self.write(json!({"lost": samples.lost}));
    }

    fn write(&self, value: serde_json::Value) {
        self.serial
            .write(format!("terminal-timing {value}\n").as_bytes())
            .unwrap();
    }
}

fn tick(irq: Interrupt) {
    let Some(obs) = OBSERVER.with(|slot| slot.clone()) else {
        return;
    };
    let now = obs.clock.now_ns();
    if now < obs.next.load(Ordering::Relaxed) || obs.queued.swap(true, Ordering::AcqRel) {
        return;
    }
    obs.next.store(now + PERIOD_NS, Ordering::Relaxed);
    let work = obs.clone();
    if obs
        .carriers
        .dispatch(
            irq.cpu,
            Box::new(move || {
                work.drain();
                work.queued.store(false, Ordering::Release);
            }),
        )
        .is_err()
    {
        obs.queued.store(false, Ordering::Release);
    }
}

pub fn run(r: &Registry) {
    let obs = Arc::new(Observer {
        source: r.require::<Arc<dyn Measurements>>().clone(),
        activities: r.require::<Arc<dyn Activities>>().clone(),
        clock: r.require::<Arc<dyn Clock>>().clone(),
        carriers: r.require::<Arc<dyn Carriers>>().clone(),
        serial: r.require::<Arc<dyn SerialDevice>>().clone(),
        queued: AtomicBool::new(false),
        next: AtomicU64::new(0),
        samples: ThreadLock::new(Samples::default()),
    });
    OBSERVER.with(|slot| *slot = Some(obs.clone()));
    obs.source.enable(true);
    agent_base::apic::observe_timer(tick).expect("gateway timing observer");
    r.run("m4-demo");
    OBSERVER.with(|slot| *slot = None);
    obs.source.enable(false);
    // Once detached, only timer callbacks and their sampling jobs hold a clone.
    while Arc::strong_count(&obs) != 1 {
        agent_base::carriers::yield_now();
    }
    // The frozen rings can contain more than one periodic batch per CPU.
    while obs.drain() {}
    obs.export();
}
