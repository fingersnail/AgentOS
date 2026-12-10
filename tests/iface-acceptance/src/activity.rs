use crate::id;
use iface_activity::{Activities, EndState, ResumeState, Start, State, WaitCondition};
use iface_object::{ObjectId, ObjectVersion};

pub fn start(parent: Option<ObjectId>) -> Start {
    Start {
        agent: id("agent", 1),
        program: ObjectVersion {
            id: id("program", 1),
            version: 1,
        },
        environment: id("environment", 1),
        input: None,
        cause: None,
        parent,
        resume: ResumeState::System {
            step: 0,
            saved: vec![],
        },
    }
}

pub fn suspend_and_resume(activities: &dyn Activities) {
    let _claims = crate::claims::ManualClaims::new(activities);
    let activity = activities.create(start(None)).unwrap();
    assert_eq!(activities.get(&activity).unwrap().state, State::Ready);
    let first = activities.next(0).expect("first dispatch");
    assert_eq!(first.id, activity);
    assert_eq!(first.state, State::Running { cpu: 0 });
    let saved = ResumeState::System {
        step: 7,
        saved: b"partial result".to_vec(),
    };
    let condition = WaitCondition::Event {
        subscription: id("subscription", 8),
    };
    activities
        .wait(&activity, saved.clone(), condition.clone())
        .unwrap();
    assert_eq!(
        activities.get(&activity).unwrap().state,
        State::Waiting(condition.clone())
    );
    assert!(activities.next(0).is_none());
    let unrelated = WaitCondition::Event {
        subscription: id("subscription", 9),
    };
    assert!(activities.signal(&unrelated).is_empty());
    assert!(activities.ready_queue().is_empty());
    assert_eq!(activities.signal(&condition), [activity.clone()]);
    assert_eq!(activities.get(&activity).unwrap().state, State::Ready);
    let resumed = activities.next(0).expect("resumed dispatch");
    assert_eq!(resumed.id, activity);
    assert_eq!(resumed.resume, saved);
    assert_eq!(resumed.state, State::Running { cpu: 0 });
    let result = EndState::Completed(Some(id("result", 1)));
    activities.finish(&activity, result.clone()).unwrap();
    assert_eq!(
        activities.get(&activity).unwrap().state,
        State::Ended(result)
    );
    assert!(activities.signal(&condition).is_empty());
    assert!(activities.next(0).is_none());
}

pub fn cascade_cancel(activities: &dyn Activities) {
    let _claims = crate::claims::ManualClaims::new(activities);
    let parent = activities.create(start(None)).unwrap();
    let parent_run = activities.next(0).unwrap();
    assert_eq!(parent_run.id, parent);
    let child = activities.create(start(Some(parent.clone()))).unwrap();
    activities
        .wait(
            &parent,
            parent_run.resume,
            WaitCondition::Activity(child.clone()),
        )
        .unwrap();
    let child_run = activities.next(0).unwrap();
    assert_eq!(child_run.id, child);
    let grandchild = activities.create(start(Some(child.clone()))).unwrap();
    activities
        .wait(
            &child,
            child_run.resume,
            WaitCondition::Activity(grandchild.clone()),
        )
        .unwrap();
    let other = activities.create(start(None)).unwrap();
    let graph = activities.graph();
    assert!(
        graph
            .dependencies
            .contains(&(parent.clone(), child.clone()))
    );
    assert!(
        graph
            .dependencies
            .contains(&(child.clone(), grandchild.clone()))
    );

    activities.cancel(&parent).unwrap();
    for member in [&parent, &child, &grandchild] {
        assert_eq!(
            activities.get(member).unwrap().state,
            State::Ended(EndState::Cancelled)
        );
    }
    assert_eq!(activities.next(0).unwrap().id, other);
    assert!(activities.next(0).is_none());
}
