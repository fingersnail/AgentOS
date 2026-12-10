use super::*;
use iface_event::capacity::{WaitTarget, WaitTargets};
use iface_event::{ActivityPublicationWait, CandidateSink};

struct PendingCall {
    caller: ObjectId,
    receipt: ObjectId,
    callee: ObjectId,
}

impl ActivityPublicationWait for PendingCall {
    fn call_recipient(&self, activity: &ObjectId, request: &ObjectId) -> Option<ObjectId> {
        (activity == &self.caller && request == &self.receipt).then(|| self.callee.clone())
    }

    fn wait_to_publish(
        &self,
        _: &CallContext,
        _: Event,
        _: Option<CandidateSink>,
    ) -> Result<CallOutcome, CallError> {
        unreachable!()
    }
}

#[test]
fn a_capacity_wait_follows_the_live_owner_root_and_exact_pending_call_or_child() {
    let (rt, host) = setup();
    let program = spec(&rt, Arc::new(HarnessFn(|_| finished())));
    let a = rt.create(program.clone()).unwrap();
    let b = rt.create(program).unwrap();
    assert_eq!(rt.busy_root(&a), None);
    rt.send(&a, &a, None, Value::Unit).unwrap();
    let ra = rt.wake_one().unwrap().unwrap();
    rt.send(&b, &b, None, Value::Unit).unwrap();
    let rb = rt.wake_one().unwrap().unwrap();
    assert_eq!(rt.busy_root(&a), Some(ra.clone()));
    assert_eq!(rt.busy_root(&b), Some(rb.clone()));
    assert_eq!(rt.waiting_on(&ra), WaitTarget::Runnable);

    let receipt = id("interface-reply", 500);
    let calls: Arc<dyn ActivityPublicationWait> = Arc::new(PendingCall {
        caller: ra.clone(),
        receipt: receipt.clone(),
        callee: b.clone(),
    });
    rt.attach_publication_wait(Arc::downgrade(&calls));
    let wait = |activity: &ObjectId, on| {
        host.activities
            .lock()
            .unwrap()
            .get_mut(activity)
            .unwrap()
            .state = State::Waiting(on);
        rt.waiting_on(activity)
    };
    assert_eq!(
        wait(&ra, WaitCondition::InterfaceReply(receipt.clone())),
        WaitTarget::Reply {
            request: receipt.clone(),
            target: Some(rb.clone()),
        }
    );
    assert_eq!(
        wait(&rb, WaitCondition::InterfaceReply(receipt.clone())),
        WaitTarget::Reply {
            request: receipt.clone(),
            target: None,
        }
    );
    let other = id("interface-reply", 501);
    assert_eq!(
        wait(&ra, WaitCondition::InterfaceReply(other.clone())),
        WaitTarget::Reply {
            request: other,
            target: None,
        }
    );
    let child = id("activity", 42);
    let stream = iface_environment::stream_reply_id(&child);
    assert_eq!(
        wait(&ra, WaitCondition::InterfaceReply(stream.clone())),
        WaitTarget::Reply {
            request: stream,
            target: Some(child.clone()),
        }
    );
    assert_eq!(
        wait(&ra, WaitCondition::Activity(child.clone())),
        WaitTarget::Activity(child.clone())
    );
    assert_eq!(
        wait(&ra, WaitCondition::Model(id("model", 77))),
        WaitTarget::External
    );
    assert_eq!(
        wait(&ra, WaitCondition::Timer { deadline_ns: 34 }),
        WaitTarget::External
    );
    assert_eq!(rt.waiting_on(&child), WaitTarget::External);
    assert!(rt.wake_one().unwrap().is_none());

    host.activities.lock().unwrap().get_mut(&rb).unwrap().state = State::Ready;
    assert_eq!(host.next(0).unwrap().id, rb);
    rt.run_step(&rb).unwrap();
    assert_eq!(rt.busy_root(&b), None);
    assert_eq!(
        wait(&ra, WaitCondition::InterfaceReply(receipt.clone())),
        WaitTarget::Reply {
            request: receipt,
            target: None,
        }
    );
    assert_eq!(rt.busy_root(&a), Some(ra));
}

#[test]
fn a_join_is_visible_before_the_childs_ticket_is_rechecked() {
    let (rt, host) = setup();
    let child = id("activity", 500);
    let on = WaitCondition::Activity(child.clone());
    let harness = HarnessFn(move |_| {
        Ok(Step {
            calls: vec![],
            continuation: Continuation::Wait(on.clone()),
        })
    });
    let owner = rt.create(spec(&rt, Arc::new(harness))).unwrap();
    rt.send(&owner, &owner, None, Value::Unit).unwrap();
    let parent = rt.wake_one().unwrap().unwrap();
    assert_eq!(host.next(0).unwrap().id, parent);
    rt.run_step(&parent).unwrap();
    assert_eq!(*host.joined.lock().unwrap(), [(parent, child)]);
}
