use super::driven::Driver;
use agent_assembly::Registry;
use alloc::{string::ToString, sync::Arc, vec};
use iface_environment::{
    CallDoc, Environments, Implementor, Interface, Parameter, Signature, Target, TargetKind,
    ValueType,
};
use iface_kernel::Value;
use iface_platform::Clock;
use iface_serial::SerialDevice;

pub(super) fn retry(r: &Registry) {
    use alloc::{format, vec::Vec};
    use iface_context::{Contexts, Part, Segment, SegmentKind};
    use iface_event::{Delivery, Events, Filter, ObjectScope, Subscription};
    use iface_kernel::CallContext;
    use iface_model::{
        MODEL_COMPLETED, MODEL_FAILED, MODEL_PROGRESS, ModelControl, ModelIo, Request,
    };
    let contexts = r.require::<Arc<dyn Contexts>>();
    let context = contexts.create(SegmentKind::Model).unwrap();
    contexts
        .append(&context, Part::Text("original".into()))
        .unwrap();
    let events = r.require::<Arc<dyn Events>>();
    let object = |kind: &str| iface_object::ObjectId {
        kind: kind.into(),
        random: context.random,
    };
    let owner = object("agent");
    events
        .subscribe(Subscription {
            id: object("subscription"),
            owner: owner.clone(),
            filter: Filter {
                kind: None,
                scope: ObjectScope::Related(owner.clone()),
                attributes: vec![],
                semantic: None,
            },
            delivery: Delivery::Inbox,
            coalesce: false,
        })
        .unwrap();
    let job = r
        .require::<Arc<dyn ModelIo>>()
        .submit(Request {
            caller: CallContext {
                agent: owner.clone(),
                activity: object("activity"),
            },
            model: "mock".into(),
            parameters: vec![],
            tools: vec![],
            context: contexts.view(&context, &[0]).unwrap(),
        })
        .unwrap();
    let mut attempts = Vec::new();
    let mut writes = 0;
    let mut commits = 0;
    let clock = r.require::<Arc<dyn Clock>>();
    let deadline = clock.now_ns().saturating_add(30_000_000_000);
    while commits == 0 {
        assert!(
            clock.now_ns() < deadline,
            "interleaved model retry timed out"
        );
        for e in events.drain(&owner, Delivery::Inbox, 32) {
            if e.source != job {
                continue;
            }
            match (e.kind.as_str(), e.content) {
                (MODEL_PROGRESS, Value::Text(s)) => {
                    if writes == 0 {
                        contexts
                            .append(&context, Part::Text("parallel writer".into()))
                            .unwrap();
                        writes += 1;
                    }
                    attempts.push(s);
                }
                (MODEL_COMPLETED, _) => commits += 1,
                (MODEL_FAILED, reason) => panic!("model retry failed {reason:?}"),
                _ => {}
            }
        }
        #[cfg(target_os = "none")]
        agent_base::carriers::yield_now();
    }
    let view = contexts.view(&context, &[0]).unwrap();
    let [Segment::Open(body)] = view.segments.as_slice() else {
        panic!("open output segment")
    };
    let history: Vec<_> = body
        .parts
        .iter()
        .map(|p| match p {
            Part::Text(s) => s,
            _ => panic!("expected text"),
        })
        .collect();
    let billed = r
        .require::<Arc<dyn ModelControl>>()
        .usage(&owner)
        .output_tokens;
    let evidence = serde_json::json!({"context":context.to_string(),"attempts":attempts,"history":history,"writer_commits":writes,"output_commits":commits,"billed_outputs":billed});
    r.require::<Arc<dyn SerialDevice>>()
        .write(format!("m4 review-16 {evidence}\nreview-16: ok\n").as_bytes())
        .unwrap();
}

pub(super) fn catalog(r: &Registry) {
    let driver = Driver::new(r, "review-19", "mock", None).expect("catalog Harness");
    let env = r.require::<Arc<dyn Environments>>();
    let id = driver.mount.environment.clone();
    for name in ["before", "removed", "after"] {
        let slot = env.declare(&id, name, TargetKind::Interface, None).unwrap();
        env.bind_documented(
            &id,
            slot,
            Target::Interface(Interface {
                signature: Signature::new(vec![Parameter::new("value", ValueType::U64)], vec![]),
                implementor: Implementor::Kernel { name: name.into() },
            }),
            Some(CallDoc {
                description: "documented by the environment".into(),
                parameters: vec!["number from the binding".into()],
            }),
        )
        .unwrap();
    }
    env.remove(&id, env.find(&id, "removed").unwrap()).unwrap();
    env.boundary(&id).unwrap();
    r.require::<Arc<dyn iface_harness::HarnessHost>>()
        .send(
            &driver.mount.context,
            &driver.mount.owner,
            None,
            Value::Text("查看工具目录".into()),
        )
        .unwrap();
    let clock = r.require::<Arc<dyn Clock>>();
    let deadline = clock.now_ns().saturating_add(30_000_000_000);
    while driver.replies() == 0 {
        assert!(clock.now_ns() < deadline, "catalog timeout");
        driver.tick(r).expect("catalog wake");
    }
    r.require::<Arc<dyn SerialDevice>>()
        .write(b"review-19: ok\n")
        .unwrap();
}
