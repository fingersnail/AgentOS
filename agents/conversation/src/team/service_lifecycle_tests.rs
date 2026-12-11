use super::*;
use iface_context::Segment;
use iface_environment::Signature;
use iface_http::{HttpClient, ResponseHead, ResponsePart, ResponseStream};
use iface_model::{
    Chunk, MODEL_COMPLETED, MODEL_PROGRESS, ModelControl, ModelIo, Request, Tool, Usage,
};

struct ToolReply;
impl HttpClient for ToolReply {
    fn start(
        &self,
        _: iface_http::Request,
        _: iface_http::ExchangeOptions,
    ) -> Result<Box<dyn ResponseStream>, iface_http::Error> {
        let head = ResponseHead {
            status: 200,
            headers: vec![("content-type".into(), b"text/event-stream".to_vec())],
        };
        let body = concat!(
            r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"ok","function":{"name":"echo","arguments":"{}"}},{"index":1,"id":"bad","function":{"name":"absent","arguments":"{"}}]},"finish_reason":"tool_calls"}]}"#,
            "\n\n",
            r#"data: {"choices":[],"usage":{"prompt_tokens":8,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":5}}}"#,
            "\n\n",
            "data: [DONE]\n\n",
        );
        Ok(Box::new(Parts(
            vec![
                ResponsePart::Head(head),
                ResponsePart::Body(body.as_bytes().to_vec()),
                ResponsePart::End,
            ]
            .into_iter(),
        )))
    }
}
struct Parts(alloc::vec::IntoIter<ResponsePart>);
impl ResponseStream for Parts {
    fn poll(&mut self) -> Result<Option<ResponsePart>, iface_http::Error> {
        Ok(self.0.next())
    }
}

fn request(desk: &Desk, agent: &ObjectId) -> Request {
    let context = desk.contexts.create(SegmentKind::User).unwrap();
    desk.contexts
        .append(&context, Part::Text("call echo".into()))
        .unwrap();
    Request {
        caller: CallContext {
            agent: agent.clone(),
            activity: desk.new_id("activity").unwrap(),
        },
        context: desk.contexts.view(&context, &[0]).unwrap(),
        model: "mock".into(),
        parameters: vec![],
        tools: vec![Tool {
            name: "echo".into(),
            description: String::new(),
            parameter_descriptions: vec![],
            signature: Signature::new(vec![], vec![]),
        }],
    }
}

fn finish(r: &Registry, caller: &CallContext, id: &ObjectId) -> Vec<Chunk> {
    let control = r.require::<Arc<dyn ModelControl>>();
    for _ in 0..32 {
        control.poll().unwrap();
        if let Some(outcome) = r.require::<Arc<dyn ModelIo>>().take_result(caller, id) {
            return outcome.unwrap();
        }
    }
    panic!("in-memory model response did not finish");
}

#[test]
fn installed_model_releases_retired_usage_and_still_settles_the_provider_reply() {
    let (fixture, r) = Fixture::with_registry(Platform::default(), Some(Arc::new(ToolReply)));
    let desk = &fixture.desk;
    let live = desk.member(Role::Worker).unwrap().agent;
    let retired = fixture.runtime.fork(&live).unwrap();
    let control = r.require::<Arc<dyn ModelControl>>();
    let io = r.require::<Arc<dyn ModelIo>>();
    let used = Usage {
        input_tokens: 8,
        cached_input_tokens: 5,
        output_tokens: 3,
    };
    for owner in [&live, &retired] {
        let req = request(desk, owner);
        let id = io.submit(req.clone()).unwrap();
        finish(&r, &req.caller, &id);
        assert_eq!(control.usage(owner), used);
    }
    let req = request(desk, &retired);
    let id = io.submit(req.clone()).unwrap();
    fixture.runtime.delete(&retired).unwrap();
    assert_eq!(control.usage(&retired), Usage::default());
    let chunks = finish(&r, &req.caller, &id);
    assert!(matches!(chunks.last(), Some(Chunk::Finished(end)) if end.usage == used));
    assert_eq!(control.usage(&retired), Usage::default());
    assert_eq!(control.usage(&live), used);
}

#[test]
fn tool_progress_respects_subscriptions_and_preserves_context_and_result_order() {
    let (fixture, r) = Fixture::with_registry(Platform::default(), Some(Arc::new(ToolReply)));
    let desk = &fixture.desk;
    let owner = desk.member(Role::Worker).unwrap().agent;
    let io = r.require::<Arc<dyn ModelIo>>();
    for observe in [false, true] {
        let req = request(desk, &owner);
        let id = io.submit(req.clone()).unwrap();
        let related = [
            owner.clone(),
            req.caller.activity.clone(),
            req.context.context.clone(),
        ];
        let interest = desk
            .events
            .unobserved_publications_for(MODEL_PROGRESS, &id, &related)
            .unwrap();
        assert!(interest.is_unobserved());
        let subscribe = || {
            desk.subscribe(
                &owner,
                None,
                ObjectScope::Source(id.clone()),
                Delivery::Inbox,
            )
            .unwrap()
        };
        if observe {
            subscribe();
            assert!(!interest.is_unobserved());
        }
        let chunks = finish(&r, &req.caller, &id);
        assert!(
            matches!(&chunks[..], [Chunk::Tool { id, .. }, Chunk::InvalidTool { id: bad, arguments, .. }, Chunk::Finished(_)]
            if id == "ok" && bad == "bad" && arguments == "{")
        );
        let view = desk.contexts.view(&req.context.context, &[0]).unwrap();
        let Segment::Open(open) = &view.segments[0] else {
            panic!("expected open model output")
        };
        let bytes: Vec<_> = open
            .parts
            .iter()
            .filter_map(|part| match part {
                Part::Bytes(bytes) => Some(bytes),
                _ => None,
            })
            .collect();
        assert_eq!(bytes.len(), 2);
        for (wire, expected) in bytes.iter().zip(["ok", "bad"]) {
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(wire).unwrap()["id"],
                expected
            );
        }
        if !observe {
            subscribe();
        }
        let events: Vec<_> = desk
            .events
            .drain(&owner, Delivery::Inbox, 32)
            .into_iter()
            .filter(|event| event.source == id)
            .collect();
        if observe {
            let relevant: Vec<_> = events
                .iter()
                .filter(|e| matches!(e.kind.as_str(), MODEL_PROGRESS | MODEL_COMPLETED))
                .collect();
            assert_eq!(
                relevant.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
                [MODEL_PROGRESS, MODEL_PROGRESS, MODEL_COMPLETED]
            );
            for (i, event) in relevant[..2].iter().enumerate() {
                assert!(matches!(&event.content, Value::Bytes(b) if b == bytes[i]));
                assert!(
                    event
                        .attributes
                        .iter()
                        .any(|a| a.name == "chunk" && a.value == Value::U64(i as u64 + 1))
                );
            }
        } else {
            assert!(events.is_empty());
        }
        assert!(io.take_result(&req.caller, &id).is_none());
    }
}

#[test]
fn terminal_display_calls_reply_once_and_release_their_roots() {
    use iface_environment::{Implementor, Interface, Parameter, Signature, Target, TargetKind};
    use iface_kernel::{CallError, KernelInterface};

    struct Echo;
    impl KernelInterface for Echo {
        fn invoke(&self, _: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
            Ok(CallOutcome::Returned(call.arguments))
        }
    }

    let (fixture, registry) = Fixture::with_registry(Platform::default(), None);
    let desk = &fixture.desk;
    let owner = desk.member(Role::Facade).unwrap();
    let env = desk.env.create().unwrap();
    let name = "test.display.echo";
    let unbound = "test.display.wait";
    desk.env
        .declare(&env, unbound, TargetKind::Interface, None)
        .unwrap();
    let signature = Signature::new(
        vec![Parameter::new("n", ValueType::U64)],
        vec![ValueType::U64],
    );
    registry
        .require::<Arc<dyn Builtins>>()
        .register_call(name, signature.clone(), Arc::new(Echo))
        .unwrap();
    let slot = desk
        .env
        .declare(&env, name, TargetKind::Interface, None)
        .unwrap();
    desk.env
        .bind(
            &env,
            slot,
            Target::Interface(Interface {
                signature,
                implementor: Implementor::Kernel { name: name.into() },
            }),
        )
        .unwrap();
    let package = desk
        .packages
        .pack(vec![(
            "index.html".into(),
            DisplayAsset {
                media_type: "text/html".into(),
                body: b"ok".to_vec(),
            },
        )])
        .unwrap();
    let display = desk
        .displays
        .publish(&owner.agent, &env, package, None)
        .unwrap();
    let before = desk.activities.activity_usage().unwrap();
    for n in 0..12 {
        let wait_before_cancel = n % 6 == 5;
        let target = if wait_before_cancel { unbound } else { name };
        let arguments = if n % 3 == 1 {
            vec![]
        } else {
            vec![Value::U64(n)]
        };
        let BrowserReply::Pending(reply) = desk
            .browser_calls
            .submit(
                display.revision.clone(),
                Call {
                    name: target.into(),
                    arguments,
                },
            )
            .unwrap()
        else {
            panic!("expected a pending display reply")
        };
        let active = desk.activities.next_shared(0).unwrap();
        assert!(active.start.parent.is_none());
        assert!(reply.take().is_none());
        let seen = Arc::new(ThreadLock::new(None));
        let result = seen.clone();
        let collector = reply.clone();
        let activities = desk.activities.clone();
        let id = active.id.clone();
        reply.notify_ready(Box::new(move || {
            assert!(matches!(
                activities.get(&id).unwrap().state,
                State::Ended(_)
            ));
            result.with(|result| *result = collector.take());
        }));
        if n % 3 == 2 {
            if wait_before_cancel {
                desk.activities.execute(&active).unwrap();
                assert!(matches!(
                    desk.activities.get(&active.id).unwrap().state,
                    State::Waiting(_)
                ));
                assert!(reply.take().is_none());
            }
            desk.activities.cancel(&active.id).unwrap();
        } else {
            desk.activities.execute(&active).unwrap();
        }
        let result = seen
            .with(Option::take)
            .expect("terminal callback delivered the reply");
        match n % 3 {
            0 => assert_eq!(result, Ok(vec![Value::U64(n)])),
            1 => assert!(result.unwrap_err().contains("display")),
            _ => assert_eq!(result, Err("display call cancelled".into())),
        }
        assert!(reply.take().is_none());
        let after = desk.activities.activity_usage().unwrap();
        assert_eq!(
            (after.records, after.children),
            (before.records, before.children)
        );
    }
}
