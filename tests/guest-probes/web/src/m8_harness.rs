//! One installed model Harness wake, from input submission to terminal activity.
use web_agent_assembly::{Dispatch, MountedAgent};
use agent_assembly::Registry;
use agent_base::carriers::Event;
use agent_base::sync::ThreadLock;
use alloc::{collections::BTreeMap, string::String, sync::Arc};
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
use iface_activity::{
    Activities, ActivityError, EndState, ReclamationResult, State, WaitCondition,
};
use iface_harness::{Continuation, Harness, HarnessHost, Input, Step};
use iface_kernel::{CallContext, Value};
use iface_object::ObjectId;
use iface_platform::{BootConfig, Clock, Locked};
use model_harness::{Config, ModelHarness, Notice, Observer, Services};
use web_agent_m8::{devices::Window, samples::Frame};

#[derive(Default)]
struct Wait {
    returned: Option<u64>,
    ready: Option<u64>,
}

struct Probe {
    clock: Arc<dyn Clock>,
    waits: ThreadLock<BTreeMap<u64, Wait>>,
    finished: ThreadLock<Option<(ObjectId, Arc<dyn ReclamationResult>)>>,
    completion: Event,
    calls: AtomicU64,
    dirty: AtomicU64,
    publications: AtomicU64,
}

static ACTIVE: ThreadLock<Option<Arc<Probe>>> = ThreadLock::new(None);

pub(super) fn mark(kind: &'static str, request: u64, _: u64) {
    if kind == "model.result_ready" {
        let probe = ACTIVE.with(|p| p.clone()).expect("missing Harness probe");
        let now = probe.clock.now_ns();
        probe.waits.with(|waits| {
            assert!(
                waits
                    .entry(request)
                    .or_default()
                    .ready
                    .replace(now)
                    .is_none()
            );
        });
    }
}

impl Observer for Probe {
    fn dirty_step(&self, _: &ObjectId) {
        self.dirty.fetch_add(1, Relaxed);
    }
    fn snapshot_published(&self, _: &ObjectId) {
        self.publications.fetch_add(1, Relaxed);
    }
    fn observe(&self, _: &CallContext, _: &ObjectId, notice: Notice<'_>) -> Result<(), String> {
        match notice {
            Notice::Request {
                round: 1, tools, ..
            } => assert!(tools.iter().any(|t| t.name == "clock.now")),
            Notice::Result {
                id,
                name,
                success,
                values,
                ..
            } => {
                assert!(
                    success
                        && id == "m8-clock"
                        && name == "clock.now"
                        && matches!(values, [Value::U64(n)] if *n > 0)
                );
                self.calls.fetch_add(1, Relaxed);
            }
            Notice::Finished(text) => assert_eq!(text, "done"),
            Notice::Failed(reason) => panic!("Harness failed: {reason}"),
            _ => {}
        }
        Ok(())
    }
}

struct TimedHarness {
    inner: ModelHarness,
    probe: Arc<Probe>,
    activities: Arc<dyn Activities>,
}

impl Harness for TimedHarness {
    fn supports_event_batch(&self) -> bool {
        self.inner.supports_event_batch()
    }
    fn step(&self, input: Input) -> Result<Step, String> {
        let activity = input.caller.activity.clone();
        let p = &self.probe;
        let before = (p.dirty.load(Relaxed), p.publications.load(Relaxed));
        let step = self.inner.step(input)?;
        let returned = p.clock.now_ns();
        let dirty = p.dirty.load(Relaxed) - before.0;
        assert!(dirty <= 1 && dirty == p.publications.load(Relaxed) - before.1);
        match &step.continuation {
            Continuation::Wait(WaitCondition::Model(id)) => p.waits.with(|waits| {
                waits
                    .entry(id.random as u64)
                    .or_default()
                    .returned
                    .get_or_insert(returned);
            }),
            Continuation::Finished => {
                // Register before the executor can commit or reclaim this last step.
                let watch = self
                    .activities
                    .watch_reclamation(&activity)
                    .map_err(|_| "cannot watch Harness activity")?
                    .ok_or("missing Harness terminal clock")?;
                p.finished
                    .with(|slot| *slot = Some((activity, watch.result)));
                p.completion.signal();
            }
            _ => {}
        }
        Ok(step)
    }
}

pub(super) fn run(r: &Registry) {
    let clock = r.require::<Arc<dyn Clock>>();
    let activities = r.require::<Arc<dyn Activities>>();
    let probe = Arc::new(Probe {
        clock: clock.clone(),
        waits: ThreadLock::new(BTreeMap::new()),
        finished: ThreadLock::new(None),
        completion: Event::new(),
        calls: 0.into(),
        dirty: 0.into(),
        publications: 0.into(),
    });
    let model = r
        .require::<Arc<dyn BootConfig>>()
        .get("MODEL_NAME")
        .unwrap();
    let inner = ModelHarness::new(
        Services {
            activities: activities.clone(),
            contexts: Arc::clone(r.require()),
            environments: Arc::clone(r.require()),
            model: Arc::clone(r.require()),
        },
        Config::new(model.into()),
        probe.clone(),
    )
    .with_objects(Arc::clone(r.require()))
    .with_dispatch(Arc::clone(r.require()));
    let agent = MountedAgent::attach(
        r,
        "generic.model",
        Arc::new(TimedHarness {
            inner,
            probe: probe.clone(),
            activities: activities.clone(),
        }),
        |_| "Call the local clock once and return the result.".into(),
    )
    .unwrap();
    ACTIVE.with(|slot| *slot = Some(probe.clone()));
    let window = Window::start(r);
    let host = r.require::<Arc<dyn HarnessHost>>();
    let start = clock.now_ns();
    host.send(
        &agent.context,
        &agent.owner,
        None,
        Value::Text("Read the clock.".into()),
    )
    .unwrap();
    let deadline = start.saturating_add(30_000_000_000);
    // Event starts at generation zero for this one turn. A finish that raced
    // with host.send is already visible, even if the root has been reclaimed.
    while probe.completion.generation() == 0 {
        let remaining = deadline.saturating_sub(clock.now_ns());
        if remaining == 0 {
            r.require::<Dispatch>()
                .take_error()
                .unwrap();
            panic!("Harness turn timed out");
        }
        probe
            .completion
            .wait_for_ms(0, remaining.div_ceil(1_000_000) as u32);
    }
    let (activity, watch) = probe.finished.with(Option::take).unwrap();
    // The final Harness return can precede the dispatcher transition on a
    // different CPU. Park while it commits. Only its timestamp enters gross.
    let generation = probe.completion.generation();
    let end = loop {
        if let Some(end) = watch.ended_at_ns() {
            break end;
        }
        assert!(clock.now_ns() < deadline, "Harness activity did not finish");
        probe.completion.wait_for_ms(generation, 1);
    };
    let status = match activities.get_shared(&activity) {
        Ok(row) => Some(row.state.clone()),
        Err(ActivityError::Unknown) => watch.terminal().map(State::Ended),
        Err(error) => panic!("activity lookup: {error:?}"),
    };
    assert!(
        matches!(status, Some(State::Ended(EndState::Completed(_)))),
        "unexpected end: {status:?}"
    );
    r.require::<Dispatch>()
        .take_error()
        .unwrap();
    let gross = end.checked_sub(start).expect("non-monotonic Harness clock");
    let [swap, device] = window.end(r, "harness-tool");
    ACTIVE.with(Option::take);
    let waited: u64 = probe.waits.with(|waits| {
        assert_eq!(waits.len(), 2);
        waits
            .values()
            .map(|w| w.ready.unwrap().saturating_sub(w.returned.unwrap()))
            .sum()
    });
    let dirty = probe.dirty.load(Relaxed);
    let published = probe.publications.load(Relaxed);
    assert!(dirty > 0 && waited <= gross);
    let fields = [
        gross - waited,
        probe.calls.load(Relaxed),
        device.reads + device.writes,
        0,
        published / dirty,
        gross,
        waited,
        published,
        dirty,
        swap.reads + swap.writes,
    ];
    let cpu = r.require::<fn() -> u32>()();
    let mut frame = Frame::new(r, fields.len(), 1);
    for (i, value) in fields.into_iter().enumerate() {
        if i != 3 || device.writes == 0 {
            frame.push(i, cpu, value);
        }
    }
    if device.writes == 0 {
        frame.finish();
    } else {
        frame.finish_missing(&[3]);
    }
}
