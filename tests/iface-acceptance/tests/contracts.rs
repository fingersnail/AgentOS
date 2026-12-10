#![forbid(unsafe_code)]

mod support;

use iface_acceptance::{activity, context, environment, event, object};

#[test]
fn concurrent_activity_contracts() {
    use iface_acceptance::smp;
    let lanes: usize = std::env::var("ACTIVITY_THREADS")
        .unwrap_or_else(|_| "4".into())
        .parse()
        .unwrap();
    let seed: u32 = std::env::var("ACTIVITY_SEED")
        .unwrap_or_else(|_| "17".into())
        .parse()
        .unwrap();
    assert!([1, 2, 4, 8].contains(&lanes));
    smp::wait_edges(support::concurrent_activities().0.as_ref(), lanes, seed);
    smp::targeted_interrupt(support::concurrent_activities().0.as_ref(), lanes, seed);
    let (activities, objects) = support::concurrent_activities();
    smp::lease_and_end(
        activities.as_ref(),
        objects,
        support::DATA_KIND,
        lanes,
        seed,
    );
    smp::fifo(support::concurrent_activities().0.as_ref(), lanes, seed);
}

#[test]
fn object_identity_versions_changes_and_cascade() {
    let (objects, changes) = support::objects();
    object::lifecycle(objects.as_ref(), support::DATA_KIND, || changes.snapshot());
}

#[test]
fn event_index_wakes_only_matching_agents() {
    event::precise_wakes(support::events(8).as_ref());
}

#[test]
fn repeated_changes_wake_once() {
    event::coalesced_wake(support::events(8).as_ref());
}

#[test]
fn inbox_retains_last_three_in_source_order() {
    event::bounded_ordered_inbox(support::events(3).as_ref());
}

#[test]
fn activity_wait_releases_dispatch_and_preserves_resume_state() {
    activity::suspend_and_resume(support::activities().as_ref());
}

#[test]
fn activity_cancellation_reaches_grandchildren_and_preserves_unrelated_work() {
    activity::cascade_cancel(support::activities().as_ref());
}

#[test]
fn context_fork_preserves_a_shared_stable_prefix_and_private_tail() {
    context::fork_and_stable_prefix(&support::contexts());
}

#[test]
fn environment_publishes_fills_and_rebinds_to_direct_readers() {
    let fixture = support::environments();
    environment::open_and_rebind(
        fixture.service.as_ref(),
        &fixture.regions[0],
        &fixture.regions[1],
    );
}

#[test]
fn missing_region_retries_the_suspended_access() {
    let fixture = support::environments();
    environment::missing_and_retry(
        fixture.service.as_ref(),
        fixture.activities.as_ref(),
        &fixture.regions[0],
    );
}

#[test]
fn trial_writes_isolate_and_normal_forks_share() {
    let fixture = support::environments();
    environment::trial_copy_on_write(fixture.service.as_ref(), &fixture.regions[0]);
}

#[test]
fn missing_region_can_be_created_after_the_fault_and_read_on_retry() {
    let fixture = support::environments();
    let data = [3, 1, 4, 1];
    let (env, slot) = environment::missing_and_retry_with(
        fixture.service.as_ref(),
        fixture.activities.as_ref(),
        || {
            fixture
                .objects
                .create(
                    support::DATA_KIND,
                    iface_object::ObjectData {
                        bytes: data.to_vec(),
                        references: Vec::new(),
                    },
                )
                .unwrap()
                .id
        },
    );
    let mut actual = [0; 4];
    fixture
        .service
        .read_region(&env, slot, 0, &mut actual)
        .unwrap();
    assert_eq!(actual, data);
}

#[test]
fn bound_device_receives_its_object_and_caller_and_returns_the_driver_result() {
    use iface_environment::{
        Implementor, Interface, Parameter, Signature, Target, TargetKind, ValueType,
    };
    use iface_kernel::{Call, CallContext, CallError, CallOutcome, KernelInterface, Value};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Driver(Mutex<Vec<(CallContext, Call)>>);

    impl KernelInterface for Driver {
        fn invoke(&self, caller: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
            let result = match call.arguments.last() {
                Some(Value::U64(7)) => Ok(CallOutcome::Returned(vec![Value::U64(42)])),
                _ => Err(CallError::Failed("device offline".into())),
            };
            self.0.lock().unwrap().push((caller.clone(), call));
            result
        }
    }

    let driver = Arc::new(Driver::default());
    let f = support::environments_with_kernel(driver.clone());
    let env = f.service.create().unwrap();
    let slot = f
        .service
        .declare(&env, "sensor", TargetKind::Interface, None)
        .unwrap();
    let device = f.regions[0].clone();
    f.service
        .bind(
            &env,
            slot,
            Target::Interface(Interface {
                signature: Signature::new(
                    vec![Parameter::new("channel", ValueType::U64)],
                    vec![ValueType::U64],
                ),
                implementor: Implementor::Device(device.clone()),
            }),
        )
        .unwrap();
    let task = activity::start(None);
    let caller = CallContext {
        agent: task.agent.clone(),
        activity: f.activities.create(task).unwrap(),
    };
    for (channel, expected) in [
        (7, Ok(CallOutcome::Returned(vec![Value::U64(42)]))),
        (8, Err(CallError::Failed("device offline".into()))),
    ] {
        assert_eq!(
            f.service
                .invoke(&caller, &env, slot, vec![Value::U64(channel)]),
            expected
        );
        assert_eq!(
            driver.0.lock().unwrap().pop(),
            Some((
                caller.clone(),
                Call {
                    name: "device.call".into(),
                    arguments: vec![Value::Object(device.clone()), Value::U64(channel)],
                }
            ))
        );
    }
}
