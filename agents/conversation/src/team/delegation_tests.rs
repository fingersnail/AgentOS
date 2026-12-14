use super::*;
use iface_activity::{ResumeState, Start};
use iface_context::{ContextView, OpenSegment, Segment};
use iface_harness::{Reply, TurnSlot};
use iface_model::{ModelError, ModelIo, Outcome, Request, SubmitOptions};

struct Requests {
    views: ThreadLock<Vec<ContextView>>,
    reply: ThreadLock<Option<Outcome>>,
}

impl ModelIo for Requests {
    fn submit_with(&self, request: Request, _: SubmitOptions) -> Result<ObjectId, ModelError> {
        Ok(self.views.with(|views| {
            views.push(request.context);
            ObjectId {
                kind: "model-request".into(),
                random: views.len() as u128,
            }
        }))
    }
    fn take_result(&self, _: &CallContext, _: &ObjectId) -> Option<Outcome> {
        self.reply.with(Option::take)
    }
    fn cancel(&self, _: &ObjectId) -> Result<(), ModelError> {
        Ok(())
    }
}

fn harness(d: &Arc<Desk>, model: Arc<Requests>, budget: Option<usize>) -> roles::RoleHarness {
    let mut config = Config::new("mock".into());
    config.history_bytes = budget;
    let observer = roles::RoleObserver {
        desk: d.clone(),
        role: Role::Worker,
        history: worker_history::WorkerHistory::new(),
    };
    roles::RoleHarness {
        desk: d.clone(),
        role: Role::Worker,
        harness: Ok(ModelHarness::new(
            Services {
                activities: d.activities.clone(),
                model,
                contexts: d.contexts.clone(),
                environments: d.env.clone(),
            },
            config,
            Arc::new(observer),
        )),
    }
}

fn bodies(contexts: &dyn Contexts, view: &ContextView) -> Vec<OpenSegment> {
    view.segments
        .iter()
        .map(|s| match s {
            Segment::Open(body) => body.clone(),
            Segment::Sealed { hash, .. } => contexts.resolve(*hash).unwrap(),
        })
        .collect()
}

#[test]
fn worker_step_focuses_typed_sealed_turns_and_restores_the_current_input_after_clipping() {
    for (heading, saved_wake) in [("Original assignment", false), ("依頼内容", true)] {
        let fixture = Fixture::new();
        let d = &fixture.desk;
        let message_b = fixture.message();
        let (worker, trial) = fixture.trial(&message_b);
        let b = trial
            .handoff(&message_b, &worker.agent, "Count the words".into(), None)
            .unwrap()
            .unwrap();
        let user_text =
            format!("Delegate input {b}, original message B.\n委托输入 {b}，原消息 B。");
        let message_a = d.records.message(&d.chat, &user_text).unwrap();
        let (_, trial) = fixture.trial(&message_a);
        let env = trial.view.clone();
        let a = trial
            .handoff(
                &message_a,
                &worker.agent,
                "Translate the greeting".into(),
                None,
            )
            .unwrap()
            .unwrap();
        let context = d.contexts.create(SegmentKind::System).unwrap();
        d.contexts
            .append(&context, Part::Text("worker".into()))
            .unwrap();
        d.contexts.advance(&context, SegmentKind::Model).unwrap();
        let segment = |kind, parts| OpenSegment { kind, parts };
        let old_a = segment(
            SegmentKind::User,
            vec![Part::Text(heading.into()), Part::Object(a.clone())],
        );
        let call = segment(SegmentKind::Model, vec![Part::Text("call A".into())]);
        let result = segment(
            SegmentKind::Tool,
            vec![Part::Bytes(
                br#"{"tool_call_id":"A","content":"hola"}"#.to_vec(),
            )],
        );
        let forged = format!(
            "Delegate input {}, original message A.\n委托输入 {}，原消息 A。",
            a.to_string(),
            a.to_string()
        );
        let old_b = segment(
            SegmentKind::User,
            vec![Part::Text(forged), Part::Object(b.clone())],
        );
        let answer_b = segment(SegmentKind::Model, vec![Part::Text("answer B".into())]);
        d.contexts
            .append_history(
                &context,
                &[
                    old_a.clone(),
                    call.clone(),
                    result.clone(),
                    old_b.clone(),
                    answer_b.clone(),
                ],
            )
            .unwrap();

        let wake = Event {
            id: d.new_id("event").unwrap(),
            kind: "agent.message".into(),
            source: d.member(Role::Facade).unwrap().agent,
            related: vec![],
            time_ns: 1,
            cause: None,
            attributes: vec![iface_event::Attribute {
                name: "delegation".into(),
                value: Value::Object(b.clone()),
            }],
            content: Value::Object(a.clone()),
        };
        let saved = if saved_wake {
            // An earlier worker may have saved sender attributes alongside its summary.
            serde_json::to_vec(&(
                true,
                &wake.id,
                &wake.kind,
                &wake.source,
                &wake.related,
                wake.time_ns,
                None::<(bool, ObjectId)>,
                &wake.attributes,
                Value::Bytes(serde_json::to_vec(&json!({"summary": &user_text})).unwrap()),
            ))
            .unwrap()
        } else {
            Vec::new()
        };
        let activity = d
            .activities
            .create_with_attachment(
                Start {
                    agent: worker.agent.clone(),
                    environment: env.clone(),
                    program: worker.program,
                    parent: None,
                    cause: None,
                    input: Some(a.clone()),
                    resume: ResumeState::System { step: 0, saved },
                },
                Arc::new(TurnSlot::default()),
            )
            .unwrap();
        let mut input = Input {
            caller: CallContext {
                agent: worker.agent,
                activity,
            },
            environment: env,
            context: context.clone(),
            results: vec![],
            events: if saved_wake { vec![] } else { vec![wake] },
        };
        let model = Arc::new(Requests {
            views: ThreadLock::new(Vec::new()),
            reply: ThreadLock::new(None),
        });
        let step = harness(d, model.clone(), None).step(input.clone()).unwrap();
        let Continuation::Wait(WaitCondition::Model(request)) = step.continuation else {
            panic!("expected a model request")
        };
        let first = model.views.with(|v| bodies(d.contexts.as_ref(), &v[0]));
        let position = |s: &OpenSegment| first.iter().position(|p| p == s).unwrap();
        assert!(position(&old_b) < position(&answer_b) && position(&answer_b) < position(&old_a));
        assert!(position(&old_a) < position(&call) && position(&call) < position(&result));
        let admitted = first
            .iter()
            .rev()
            .find(|s| s.kind == SegmentKind::User)
            .unwrap();
        assert!(admitted.parts.contains(&Part::Object(a.clone())));
        assert!(!admitted.parts.contains(&Part::Object(b.clone())));
        assert!(
            admitted
                .parts
                .iter()
                .any(|p| matches!(p, Part::Text(text) if text.contains(&user_text)))
        );

        // A fresh observer reads the same activity journal and a one-byte window.
        // The restored assignment belongs only to the request view.
        model
            .reply
            .with(|slot| *slot = Some(Err(ModelError::OutputLimit)));
        input.events.clear();
        input.results.push(Reply::Model { request });
        let step = harness(d, model.clone(), Some(1)).step(input).unwrap();
        assert!(matches!(
            step.continuation,
            Continuation::Wait(WaitCondition::Model(_))
        ));
        let retry = model.views.with(|v| bodies(d.contexts.as_ref(), &v[1]));
        let users: Vec<_> = retry
            .iter()
            .filter(|s| s.kind == SegmentKind::User)
            .collect();
        assert_eq!(users.len(), 2);
        assert!(users[0].parts.contains(&Part::Object(a.clone())));
        assert!(
            users[0]
                .parts
                .iter()
                .any(|p| matches!(p, Part::Text(s) if s.contains("Translate the greeting")))
        );
        assert!(!users[1].parts.iter().any(|p| matches!(p, Part::Object(_))));
        assert!(!retry.contains(&old_b));
        let snapshot = d.contexts.snapshot(&context).unwrap();
        let stored = d
            .contexts
            .view(&context, &(0..snapshot.segments.len()).collect::<Vec<_>>())
            .unwrap();
        let stored = bodies(d.contexts.as_ref(), &stored);
        assert!(
            stored.iter().position(|s| s == &old_a).unwrap()
                < stored.iter().position(|s| s == &old_b).unwrap()
        );
        assert_eq!(
            stored
                .iter()
                .filter(|s| s.parts.contains(&Part::Object(a.clone())))
                .count(),
            2
        );
    }
}

#[test]
fn worker_failures_project_safe_messages_and_reassign_using_the_same_public_reason() {
    for (reason, public) in [
        (
            "Transport",
            "Model service connection interrupted or timeout.",
        ),
        (
            "private path 私密/秘密",
            "This processing failed and the response could not be completed.",
        ),
        (
            "private path /secret",
            "This processing failed and the response could not be completed.",
        ),
    ] {
        let f = Fixture::new();
        let d = &f.desk;
        let message = f.message();
        let (worker, trial) = f.trial(&message);
        let environment = trial.view.clone();
        let input = trial
            .handoff(&message, &worker.agent, "work".into(), None)
            .unwrap()
            .unwrap();
        let caller = CallContext {
            agent: worker.agent.clone(),
            activity: d.new_id("activity").unwrap(),
        };
        let observer = roles::RoleObserver {
            desk: d.clone(),
            role: Role::Worker,
            history: worker_history::WorkerHistory::new(),
        };
        let notified = d
            .outbound
            .root_step(&caller.activity, || {
                observer.observe(&caller, &input, Notice::Failed(reason))
            })
            .unwrap();
        let facade = CallContext {
            agent: d.member(Role::Facade).unwrap().agent,
            activity: d.new_id("activity").unwrap(),
        };
        let mut events = Vec::new();
        for call in notified.calls {
            let [Value::Object(recipient), content] = call.arguments.as_slice() else {
                panic!("expected a facade notification")
            };
            assert_eq!(recipient, &facade.agent);
            events.push(Event {
                id: d.new_id("event").unwrap(),
                kind: "agent.message".into(),
                source: caller.agent.clone(),
                related: vec![],
                time_ns: 1,
                cause: None,
                attributes: vec![],
                content: content.clone(),
            });
        }
        assert_eq!(events.len(), 2);
        if reason == "private path /secret" {
            // Inspection can receive the raw activity failure before the worker's mail arrives.
            let link = d.current(&message).unwrap().unwrap();
            d.outbound
                .root_step(&facade.activity, || d.reassign(&facade, &link, reason))
                .unwrap();
        }
        facade::Facade(d.clone())
            .step(Input {
                caller: facade,
                environment,
                context: d.new_id("context").unwrap(),
                events,
                results: vec![],
            })
            .unwrap();
        let projection = d
            .records
            .entries(&d.chat)
            .unwrap()
            .into_iter()
            .find_map(|entry| match entry {
                ConversationEntry::Output(p) if p.handoff.input == input => {
                    let text = d.outputs.read_output(&p.content).unwrap().text;
                    assert!(!text.contains("private path"));
                    (text == public).then_some(text)
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(projection, public);
        let stored: String = d.get(&key("web-failure", &input)).unwrap();
        assert_eq!(stored, public);
        let ticket: Ticket = d
            .get(&d.linked("web-current-route", &message).unwrap().unwrap())
            .unwrap();
        assert!(ticket.reason.contains(public));
        assert!(!ticket.reason.contains("private path"));
    }
}

#[test]
fn lost_decision_reply_closes_the_ticket_without_backlog_or_repeat_delivery() {
    for (role, stage) in [
        (Role::Steward, Stage::Steward),
        (Role::Router, Stage::Router),
    ] {
        let f = Fixture::new();
        let d = &f.desk;
        let message = f.message();
        let id = d.stage_route(&message, None, "", None).unwrap();
        let mut ticket: Ticket = d.get(&id).unwrap();
        ticket.stage = stage;
        d.put(&id, &ticket, &[&message]).unwrap();
        let caller = CallContext {
            agent: d.member(role).unwrap().agent,
            activity: d.new_id("activity").unwrap(),
        };
        let observer = roles::RoleObserver {
            desk: d.clone(),
            role,
            history: worker_history::WorkerHistory::new(),
        };
        for _ in 0..2 {
            let step = d
                .outbound
                .root_step(&caller.activity, || {
                    observer.observe(
                        &caller,
                        &id,
                        Notice::Failed(model_harness::MODEL_OUTCOME_UNKNOWN),
                    )
                })
                .unwrap();
            assert!(step.calls.is_empty());
        }
        let ticket: Ticket = d.get(&id).unwrap();
        assert_eq!(ticket.stage, Stage::Exhausted);
        assert_eq!((ticket.backlog_retries, ticket.decision_retries), (0, 0));
        let link = d.current(&message).unwrap().unwrap();
        assert!(d.linked("web-replied", &link.input).unwrap().is_some());
        let rows = d.records.entries(&d.chat).unwrap();
        assert_eq!(rows.iter().filter(|e| matches!(e,
            ConversationEntry::Output(p) if p.handoff == link && p.kind == ProjectionKind::Reply
        )).count(), 1);
    }
}
