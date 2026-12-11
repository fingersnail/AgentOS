use agent_assembly::Registry;
use agent_base::machine::print;
use alloc::{sync::Arc, vec};
use iface_activity::{Activities, WaitCondition};
use iface_environment::{
    Environments, Implementor, Interface, Parameter, Signature, Slot, Target, TargetKind, ValueType,
};
use iface_kernel::{CallContext, CallError, CallOutcome, Value};
use iface_object::ObjectId;
use iface_platform::BootFiles;
use iface_stream::ProgramStreams;
use stream::{InstalledStreamRuntime as Streams, Progress};

fn bind_stream(
    envs: &dyn Environments,
    streams: &Streams,
    caller: &ObjectId,
    callee: &ObjectId,
    name: &str,
    source: &str,
) -> Slot {
    let batch = streams.open_submission_batch().unwrap();
    let entry = streams.submit_scoped(&batch, source, callee).unwrap().hash;
    let flow = streams.create(entry, callee).unwrap();
    let slot = envs
        .declare(caller, name, TargetKind::Interface, None)
        .unwrap();
    let endpoint = Interface {
        signature: Signature::new(
            vec![Parameter::new("n", ValueType::I64)],
            vec![ValueType::I64],
        ),
        implementor: Implementor::Stream {
            flow,
            entry,
            environment: callee.clone(),
        },
    };
    envs.bind(caller, slot, Target::Interface(endpoint))
        .unwrap();
    envs.save(caller).unwrap();
    slot
}

fn invoke_and_wait(
    envs: &dyn Environments,
    acts: &dyn Activities,
    ctx: &CallContext,
    env: &ObjectId,
    slot: Slot,
    n: i64,
) -> ObjectId {
    let CallOutcome::Pending(request) = envs.invoke(ctx, env, slot, vec![Value::I64(n)]).unwrap()
    else {
        panic!("expected an external stream request");
    };
    acts.wait(
        &ctx.activity,
        acts.get(&ctx.activity).unwrap().resume,
        WaitCondition::InterfaceReply(request.clone()),
    )
    .unwrap();
    request
}

fn census(r: &Registry, mode: &str, phase: &str, issued: i64, taken: i64, abandoned: i64) {
    print(format_args!(
        "d55 children {{\"mode\":\"{mode}\",\"phase\":\"{phase}\",\"issued\":{issued},\"completed\":{issued},\"taken\":{taken},\"abandoned\":{abandoned}}}\n"
    ));
    r.run("d55-activity-usage");
}

pub fn run(r: &Registry) {
    let _claims = super::manual_fixture(r);
    let mode = core::str::from_utf8(
        r.require::<Arc<dyn BootFiles>>()
            .get("d55-child-mode")
            .unwrap(),
    )
    .unwrap()
    .trim();
    assert!(matches!(mode, "taken" | "parent-ended"));
    let envs = r.require::<Arc<dyn Environments>>().as_ref();
    let streams = r.require::<Arc<Streams>>().as_ref();
    let acts = r.require::<Arc<dyn Activities>>().as_ref();
    let root_env = envs.create().unwrap();
    let caller_env = envs.create().unwrap();
    let callee_env = envs.create().unwrap();
    let double = bind_stream(
        envs,
        streams,
        &caller_env,
        &callee_env,
        "double",
        ".entry e\ne:\nadd r8,r8\nret",
    );
    let invoke = bind_stream(
        envs,
        streams,
        &root_env,
        &caller_env,
        "caller",
        ".entry e\ne:\nret",
    );
    let owner = super::member(r, "d55-calls");
    let batch = streams.open_submission_batch().unwrap();
    let root_code = streams.submit_scoped(&batch, ".entry e\ne:\nret", &root_env).unwrap().hash;
    let flow = streams.create(root_code, &root_env).unwrap();
    let root = streams.start(&flow, &root_env, &owner, None).unwrap();
    assert_eq!(acts.next(0).unwrap().id, root);
    let ctx = CallContext {
        agent: owner,
        activity: root.clone(),
    };
    let (mut taken, mut abandoned) = (0, 0);
    census(r, mode, "baseline", 0, taken, abandoned);
    for n in 1..=10_000 {
        let request = invoke_and_wait(envs, acts, &ctx, &root_env, invoke, n);
        let caller = acts.next(0).unwrap();
        assert_eq!(caller.start.parent.as_ref(), Some(&root));
        let caller_ctx = CallContext {
            agent: caller.start.agent.clone(),
            activity: caller.id.clone(),
        };
        let child_request = invoke_and_wait(envs, acts, &caller_ctx, &caller_env, double, n);
        let child = acts.next(0).unwrap();
        assert_eq!(child.start.parent.as_ref(), Some(&caller.id));
        assert_eq!(streams.drive(&child.id).unwrap(), Progress::Ended);
        let ready = acts.next(0).unwrap();
        assert_eq!(ready.id, caller.id, "terminal child must wake its caller");
        assert!(envs.reply_ready(&caller.id, &child_request));
        if mode == "taken" {
            let doubled = envs
                .take_reply_result(&caller.id, &child_request)
                .unwrap()
                .unwrap();
            assert_eq!(doubled, [Value::I64(2 * n)]);
            assert!(!envs.reply_ready(&caller.id, &child_request));
            assert_eq!(streams.drive(&caller.id).unwrap(), Progress::Ended);
        } else {
            // Leave the ready inner reply unclaimed when cancelling its owner.
            acts.cancel(&caller.id).unwrap();
        }
        assert_eq!(acts.next(0).unwrap().id, root);
        let reply = envs
            .take_reply_result(&root, &request)
            .expect("terminal caller must notify the controller");
        if mode == "taken" {
            assert_eq!(reply.unwrap(), [Value::I64(n)]);
            taken += 1;
        } else {
            assert!(
                matches!(reply, Err(CallError::Failed(reason)) if reason.contains("cancelled"))
            );
            abandoned += 1;
        }
        if matches!(n, 100 | 1000 | 10_000) {
            census(r, mode, "settled", n, taken, abandoned);
        }
    }
    assert!(acts.next(0).is_none());
    census(r, mode, "drained", 10_000, taken, abandoned);
    print(format_args!("d55 children: ok\n"));
}
