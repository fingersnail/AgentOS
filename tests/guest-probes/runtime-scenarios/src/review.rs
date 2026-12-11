//! Integration probes use the installed providers and emit the observations checked by the host.
pub(super) mod programs;
pub(super) mod subscriptions;
use super::*;
use alloc::{
    format,
    string::{String, ToString},
};
use core::sync::atomic::{AtomicUsize, Ordering};
use iface_activity::{ActivityError, State, WaitCondition};
use iface_context::{Part, Segment, SegmentKind};
use iface_harness::{Continuation, Harness, HarnessHost, Input, Step};
use iface_object::AgentWorkingSet;
use iface_system_agent::SystemServices;
use serde_json::{Value as Json, json};

fn report(r: &Registry, scene: &str, evidence: Json) {
    r.require::<Arc<dyn SerialDevice>>()
        .write(format!("m4 {scene} {evidence}\n{scene}: ok\n").as_bytes())
        .unwrap();
}

struct Waiter {
    target: ObjectId,
    resumed: AtomicUsize,
}
impl Harness for Waiter {
    fn step(&self, input: Input) -> Result<Step, String> {
        if input
            .events
            .first()
            .is_some_and(|e| e.content == Value::Text("wait".into()))
        {
            return Ok(system::step(Continuation::Wait(WaitCondition::Model(
                self.target.clone(),
            ))));
        }
        if input.events.is_empty() {
            self.resumed.fetch_add(1, Ordering::Relaxed);
        }
        Ok(system::step(Continuation::Finished))
    }
}
struct Done;
impl Harness for Done {
    fn step(&self, _: Input) -> Result<Step, String> {
        Ok(system::step(Continuation::Finished))
    }
}
pub(super) fn waiting_image(r: &Registry) {
    let host = r.require::<Arc<dyn HarnessHost>>();
    let system = &r.require::<SystemServices>().host;
    let images = r.require::<Arc<dyn AgentWorkingSet>>();
    let ctx = r.require::<Arc<dyn Contexts>>();
    let acts = r.require::<Arc<dyn Activities>>();
    // This scenario steps both agents across an eviction and a held image lease.
    let _claims = crate::scenarios::ManualClaims::new(r);
    let pager = r.require::<Arc<dyn AgentPaging>>();
    let target = ObjectId {
        kind: "request".into(),
        random: 17,
    };
    let waiter = Arc::new(Waiter {
        target: target.clone(),
        resumed: AtomicUsize::new(0),
    });
    let a = system.mount("review.waiter", waiter.clone()).unwrap();
    let b = system.mount("review.other", Arc::new(Done)).unwrap();
    let context = images.context(&a).unwrap();
    ctx.append(&context, Part::Text("saved content".into()))
        .unwrap();
    let saved = ctx.seal(&context, SegmentKind::Model).unwrap();
    host.send(&b, &a, None, Value::Text("wait".into())).unwrap();
    let first = host.wake_one().unwrap().unwrap();
    let running = acts.next(0).unwrap();
    assert_eq!(running.id, first);
    acts.execute(&running).unwrap();
    assert_eq!(
        acts.get(&first).unwrap().state,
        State::Waiting(WaitCondition::Model(target.clone()))
    );
    assert!(images.reclaim(0, 0).unwrap().iter().any(|e| e.agent == a));
    assert_eq!(pager.resident_bytes(&a), 0);
    let pin = images.image(&a).unwrap();
    ctx.append(&context, Part::Text("concurrent tail".into()))
        .unwrap();
    assert!(matches!(
        pager.page_in(&a, &context, 0),
        Err(ObjectError::Conflict)
    ));
    host.send(&b, &a, None, Value::Unit).unwrap();
    host.send(&a, &b, None, Value::Unit).unwrap();
    let other = host.wake_one().unwrap().unwrap();
    let running = acts.next(0).unwrap();
    assert_eq!(running.id, other);
    assert_eq!(running.start.agent, b);
    acts.execute(&running).unwrap();
    assert!(matches!(acts.get(&other), Err(ActivityError::Unknown)));
    drop(pin);
    assert_eq!(acts.signal(&WaitCondition::Model(target)), [first.clone()]);
    let running = acts.next(0).unwrap();
    assert_eq!(running.id, first);
    acts.execute(&running).unwrap();
    let Segment::Sealed { hash: restored, .. } = ctx.view(&context, &[0]).unwrap().segments[0]
    else {
        panic!("sealed prefix")
    };
    assert_eq!(saved, restored);
    let retry = host.wake_one().unwrap().unwrap();
    let running = acts.next(0).unwrap();
    assert_eq!(running.id, retry);
    acts.execute(&running).unwrap();
    report(
        r,
        "review-06",
        json!({"waiter":first.to_string(), "other":other.to_string(), "saved":saved.to_string(), "restored":restored.to_string(),
        "order":["waiting","evicted","conflict","other-completed","resumed"], "waiter_runs_after_restore":waiter.resumed.load(Ordering::Relaxed)}),
    );
}
