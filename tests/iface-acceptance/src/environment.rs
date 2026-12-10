use iface_activity::{Activities, ResumeState, State, WaitCondition};
use iface_environment::{
    Access, BindingAccess, BindingMissing, Environments, ForkMode, Region, Slot, Target, TargetKind,
};
use iface_object::ObjectId;

fn region(object: &ObjectId) -> Target {
    Target::Region(Region {
        object: object.clone(),
        offset: 0,
        length: 4,
    })
}

fn bytes(service: &dyn Environments, env: &ObjectId, slot: Slot) -> [u8; 4] {
    let mut output = [0; 4];
    service.read_region(env, slot, 0, &mut output).unwrap();
    output
}

/// Supply two independent four-byte objects in the assembly's object service.
pub fn open_and_rebind(service: &dyn Environments, first: &ObjectId, second: &ObjectId) {
    let env = service.create().unwrap();
    let slot = service
        .declare(&env, "data", TargetKind::Region, None)
        .unwrap();
    assert_eq!(service.find(&env, "data").unwrap(), slot);
    assert_eq!(
        service.resolve(&env, slot).unwrap().target,
        Target::Open(TargetKind::Region)
    );
    service.bind(&env, slot, region(first)).unwrap();
    assert_eq!(service.resolve(&env, slot).unwrap().target, region(first));
    service.write_region(&env, slot, 0, b"old!").unwrap();
    let next = service
        .declare(&env, "next", TargetKind::Region, None)
        .unwrap();
    service.bind(&env, next, region(second)).unwrap();
    service.write_region(&env, next, 0, b"new!").unwrap();

    service.bind(&env, slot, region(second)).unwrap();
    assert_eq!(service.resolve(&env, slot).unwrap().target, region(second));
    assert_eq!(bytes(service, &env, slot), *b"new!");
    service.boundary(&env).unwrap();
    assert_eq!(service.resolve(&env, slot).unwrap().target, region(second));
    assert_eq!(bytes(service, &env, slot), *b"new!");
}

pub fn missing_and_retry(
    service: &dyn Environments,
    activities: &dyn Activities,
    object: &ObjectId,
) {
    missing_and_retry_with(service, activities, || object.clone());
}

/// Supply the region after the missing event has parked the original activity.
pub fn missing_and_retry_with(
    service: &dyn Environments,
    activities: &dyn Activities,
    supply: impl FnOnce() -> ObjectId,
) -> (ObjectId, Slot) {
    let _claims = crate::claims::ManualClaims::new(activities);
    let env = service.create().unwrap();
    let slot = service
        .declare(&env, "input", TargetKind::Region, None)
        .unwrap();
    let mut start = crate::activity::start(None);
    start.environment = env.clone();
    let activity = activities.create(start).unwrap();
    assert_eq!(activities.next(0).unwrap().id, activity);
    let saved = ResumeState::System {
        step: 3,
        saved: vec![2, 4],
    };
    let access = Access::Memory {
        offset: 1,
        length: 1,
        write: false,
    };
    assert_eq!(
        service
            .access(&env, slot, &activity, saved.clone(), access.clone())
            .unwrap(),
        BindingAccess::Waiting(BindingMissing {
            environment: env.clone(),
            activity: activity.clone(),
            name: "input".into(),
            expected: TargetKind::Region,
            access: access.clone()
        })
    );
    assert_eq!(
        activities.get(&activity).unwrap().state,
        State::Waiting(WaitCondition::Binding {
            environment: env.clone(),
            name: "input".into(),
        })
    );
    assert!(activities.next(0).is_none());
    service.bind(&env, slot, region(&supply())).unwrap();
    let retry = activities
        .next(0)
        .expect("filling an open slot must release its waiter");
    assert_eq!(retry.id, activity);
    assert_eq!(retry.resume, saved);
    assert_eq!(
        service
            .access(&env, slot, &activity, retry.resume, access)
            .unwrap(),
        BindingAccess::Bound(service.resolve(&env, slot).unwrap())
    );
    (env, slot)
}

pub fn trial_copy_on_write(service: &dyn Environments, object: &ObjectId) {
    let parent = service.create().unwrap();
    let slot = service
        .declare(&parent, "result", TargetKind::Region, None)
        .unwrap();
    service.bind(&parent, slot, region(object)).unwrap();
    service.write_region(&parent, slot, 0, b"base").unwrap();
    let shared = service.fork(&parent, ForkMode::Shared).unwrap();
    let shared_slot = service.find(&shared, "result").unwrap();
    service
        .write_region(&shared, shared_slot, 0, b"same")
        .unwrap();
    assert_eq!(bytes(service, &parent, slot), *b"same");

    let trial = service.fork(&parent, ForkMode::TrialCopyOnWrite).unwrap();
    let trial_slot = service.find(&trial, "result").unwrap();
    assert_eq!(bytes(service, &trial, trial_slot), *b"same");
    service.write_region(&trial, trial_slot, 1, b"XY").unwrap();
    assert_eq!(bytes(service, &trial, trial_slot), *b"sXYe");
    assert_eq!(bytes(service, &parent, slot), *b"same");
    assert_eq!(bytes(service, &shared, shared_slot), *b"same");
    service.write_region(&parent, slot, 0, b"Z").unwrap();
    assert_eq!(bytes(service, &trial, trial_slot), *b"sXYe");
}
