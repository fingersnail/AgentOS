use super::driven::Driver;
use agent_assembly::Registry;
use alloc::{sync::Arc, vec};
use iface_environment::{
    Environments, Implementor, Interface, Parameter, Signature, Target, TargetKind, ValueType,
};
use iface_kernel::Value;
use iface_serial::SerialDevice;

pub(super) fn run(r: &Registry) {
    use web_agent_assembly::BrowserCalls as Calls;
    use iface_activity::{Activities, State, WaitCondition};
    use iface_display::{DisplayAsset, DisplayPackages, Displays};
    use iface_display::gateway::BrowserReply;
    use iface_environment::Builtins;
    use iface_kernel::{Call, CallContext, CallError, CallOutcome, KernelInterface};

    struct Echo;
    impl KernelInterface for Echo {
        fn invoke(&self, caller: &CallContext, mut call: Call) -> Result<CallOutcome, CallError> {
            call.arguments.push(Value::Object(caller.activity.clone()));
            Ok(CallOutcome::Returned(call.arguments))
        }
    }
    // This fixture observes a ready activity before issuing its first step.
    let activities = r.require::<Arc<dyn Activities>>();
    let previous = activities.set_manual_claims(true);
    let cpu = *r.require::<fn() -> u32>();
    let advance = || {
        while let Some(task) = activities.next_shared(cpu()) {
            activities.execute(&task).unwrap();
        }
    };
    let env = r.require::<Arc<dyn Environments>>();
    let agent = Driver::new(r, "web-display-binding", "mock", None)
        .unwrap()
        .mount;
    let owner = agent.owner;
    let environment = agent.environment;
    let slot = env
        .declare(&environment, "echo", TargetKind::Interface, None)
        .unwrap();
    env.boundary(&environment).unwrap();
    let asset = r
        .require::<Arc<dyn DisplayPackages>>()
        .pack(vec![(
            "index.html".into(),
            DisplayAsset {
                media_type: "text/html".into(),
                body: vec![],
            },
        )])
        .unwrap();
    let displays = r.require::<Arc<dyn Displays>>();
    let display = displays.publish(&owner, &environment, asset, None).unwrap();
    let calls = r.require::<Arc<Calls>>();
    let arg = Value::Text("original argument".into());
    let BrowserReply::Pending(reply) = calls
        .submit(
            display.revision.clone(),
            Call {
                name: "echo".into(),
                arguments: vec![arg.clone()],
            },
        )
        .unwrap()
    else {
        panic!("display call must own an activity")
    };
    let id = activities.ready_queue().pop().unwrap();
    advance();
    assert_eq!(
        activities.get(&id).unwrap().state,
        State::Waiting(WaitCondition::Binding {
            environment: environment.clone(),
            name: "echo".into(),
        })
    );
    assert!(reply.take().is_none());
    displays
        .publish(
            &owner,
            &env.create().unwrap(),
            asset,
            Some(&display.revision.id),
        )
        .unwrap();
    let signature = Signature::new(
        vec![Parameter::new("input", ValueType::Text)],
        vec![ValueType::Text, ValueType::Object],
    );
    r.require::<Arc<dyn Builtins>>()
        .register_call("review.display.echo", signature.clone(), Arc::new(Echo))
        .unwrap();
    env.bind(
        &environment,
        slot,
        Target::Interface(Interface {
            signature,
            implementor: Implementor::Kernel { name: "review.display.echo".into() },
        }),
    )
    .unwrap();
    env.boundary(&environment).unwrap();
    advance();
    assert_eq!(reply.take(), Some(Ok(vec![arg, Value::Object(id)])));
    env.bind(
        &environment,
        slot,
        Target::Interface(Interface {
            signature: Signature::new(
                vec![Parameter::new("input", ValueType::Text)],
                vec![ValueType::Text],
            ),
            implementor: Implementor::Agent(owner.clone()),
        }),
    )
    .unwrap();
    env.boundary(&environment).unwrap();
    let submit = || {
        let BrowserReply::Pending(reply) = calls
            .submit(
                display.revision.clone(),
                Call {
                    name: "echo".into(),
                    arguments: vec![Value::Text("request".into())],
                },
            )
            .unwrap()
        else {
            panic!("expected pending call")
        };
        let id = activities.ready_queue().pop().unwrap();
        assert_eq!(
            activities.activity_category(&id).unwrap().0,
            "web.display.call"
        );
        advance();
        (id, reply)
    };
    let (id, delayed) = submit();
    let State::Waiting(WaitCondition::InterfaceReply(request)) = activities.get(&id).unwrap().state
    else {
        panic!("expected an interface reply wait");
    };
    assert_ne!(id, request);
    let answer = vec![Value::Text("reply".into())];
    env.reply(&id, &request, &owner, &answer).unwrap();
    advance();
    assert_eq!(delayed.take(), Some(Ok(answer)));
    let (id, cancelled) = submit();
    activities.cancel(&id).unwrap();
    assert!(matches!(cancelled.take(), Some(Err(_))));
    activities.set_manual_claims(previous);
    r.require::<Arc<dyn SerialDevice>>()
        .write(b"web-display-binding: ok\n")
        .unwrap();
}
