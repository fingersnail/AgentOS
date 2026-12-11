use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use agent_runtime::{AgentSpec, Runtime};
#[cfg(any(test, feature = "acceptance"))]
use alloc::string::ToString;
use alloc::{format, string::String, sync::Arc, vec};
use iface_activity::WaitCondition;
use iface_context::{Contexts, Part, Segment, SegmentKind};
use iface_environment::Environments;
use iface_event::{Delivery, Events, Filter, ObjectScope, Subscription};
use iface_harness::{Continuation, Harness, Input, Step};
use iface_kernel::Value;
use iface_measure::Measurements;
use iface_model::*;
use iface_object::ObjectId;
use iface_platform::{Clock, Locked};
use iface_program::{Entry, Program, Programs};
use iface_serial::SerialDevice;

pub(super) fn install(r: &mut Registry) {
    r.scenario("model-io", run);
    r.scenario("model-https", https);
    r.scenario("model-real", real);
    #[cfg(all(target_os = "none", feature = "scenarios"))]
    r.scenario("model-load", crate::model_load::run);
    #[cfg(any(test, feature = "acceptance"))]
    r.scenario("review-15", |r| {
        exchange(r, "review-15", "整理上下文");
        r.require::<Arc<dyn SerialDevice>>()
            .write(b"review-15: ok\n")
            .unwrap();
    });
}

struct Requester {
    model: String,
    contexts: Arc<dyn Contexts>,
    io: Arc<dyn ModelIo>,
    submitted: ThreadLock<Option<(ObjectId, ObjectId)>>,
    resumes: ThreadLock<(usize, usize)>,
}
impl Harness for Requester {
    fn step(&self, input: Input) -> Result<Step, String> {
        if let Some(id) = self
            .submitted
            .with(|s| s.as_ref().map(|(_, id)| id.clone()))
        {
            if let Some(result) = self.io.take_result(&input.caller, &id) {
                result.map_err(crate::err)?;
                self.resumes.with(|n| n.1 += 1);
                return Ok(Step {
                    calls: vec![],
                    continuation: Continuation::Finished,
                });
            }
            self.resumes.with(|n| n.0 += 1);
            Ok(Step {
                calls: vec![],
                continuation: Continuation::Wait(WaitCondition::Model(id)),
            })
        } else {
            let view = self
                .contexts
                .view(&input.context, &[0, 1])
                .map_err(|e| format!("{e:?}"))?;
            let activity = input.caller.activity.clone();
            let request = self
                .io
                .submit(Request {
                    caller: input.caller,
                    context: view,
                    model: self.model.clone(),
                    parameters: vec![("max_tokens".into(), Value::U64(2048))],
                    tools: vec![],
                })
                .map_err(|e| format!("{e:?}"))?;
            self.submitted
                .with(|slot| *slot = Some((activity, request.clone())));
            Ok(Step {
                calls: vec![],
                continuation: Continuation::Wait(WaitCondition::Model(request)),
            })
        }
    }
}
fn run(r: &Registry) {
    exchange(r, "model-io", "回答测试问题");
    r.require::<Arc<dyn SerialDevice>>()
        .write(b"model-io: ok\n")
        .unwrap();
}
fn https(r: &Registry) {
    assert!(
        r.require::<TransportSecurity>().https,
        "model-https needs HTTPS boot config"
    );
    let measurements = r.require::<Arc<dyn Measurements>>();
    measurements.enable(true);
    let first = exchange(r, "model-https", "回答第一次测试。");
    let second = exchange(r, "model-https", "回答第二次测试。");
    assert_eq!(first, 0);
    assert!(second >= 1, "second request must retry");
    let batch = measurements.drain(0, 2048);
    assert_eq!(batch.lost, 0, "TLS measurement overflow");
    let handshakes = batch
        .records
        .iter()
        .filter(|r| r.kind == "tls.handshake.ns")
        .count();
    let attempts = 2 + second;
    assert!(
        handshakes > 0 && handshakes < attempts,
        "expected TLS session reuse"
    );
    r.require::<Arc<dyn SerialDevice>>()
        .write(format!("model-https: attempts {attempts} handshakes {handshakes}\n").as_bytes())
        .unwrap();
    r.require::<Arc<dyn SerialDevice>>()
        .write(b"model-https: ok\n")
        .unwrap();
}
fn real(r: &Registry) {
    let serial = r.require::<Arc<dyn SerialDevice>>();
    if !r.require::<TransportSecurity>().authenticated {
        serial
            .write(b"model-real: skipped (no provider configuration)\n")
            .unwrap();
        return;
    }
    exchange(r, "model-real", "用中文写一句简短问候。");
    serial.write(b"model-real: ok\n").unwrap();
}
fn exchange(r: &Registry, scene: &str, user: &str) -> usize {
    let runtime = r.require::<Arc<Runtime>>();
    let contexts = r.require::<Arc<dyn Contexts>>();
    let serial = r.require::<Arc<dyn SerialDevice>>();
    let events = r.require::<Arc<dyn Events>>();
    let control = r.require::<Arc<dyn ModelControl>>();
    let clock = r.require::<Arc<dyn Clock>>();
    let context = contexts.create(SegmentKind::System).unwrap();
    contexts
        .append(&context, Part::Text("固定前缀".into()))
        .unwrap();
    contexts.seal(&context, SegmentKind::User).unwrap();
    contexts.append(&context, Part::Text(user.into())).unwrap();
    contexts.seal(&context, SegmentKind::Model).unwrap();
    let program = r
        .require::<Arc<dyn Programs>>()
        .register(Program {
            entry: Entry::Builtin("model.request".into()),
            interfaces: vec![],
            origin: None,
            previous: None,
        })
        .unwrap();
    let (model, io) = web_agent_assembly::configured_model(r).expect("configured model");
    let harness = Arc::new(Requester {
        model,
        contexts: contexts.clone(),
        io,
        submitted: ThreadLock::new(None),
        resumes: ThreadLock::new((0, 0)),
    });
    runtime.register_harness(&program, harness.clone()).unwrap();
    let owner = runtime
        .create(AgentSpec {
            program,
            context: context.clone(),
            environment: r.require::<Arc<dyn Environments>>().create().unwrap(),
            private: vec![],
        })
        .unwrap();
    events
        .subscribe(Subscription {
            id: ObjectId::generate(
                "subscription",
                r.require::<Arc<dyn iface_platform::Entropy>>().as_ref(),
            )
            .unwrap(),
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
    runtime.send(&context, &owner, None, Value::Unit).unwrap();
    crate::run_next(r);
    let (activity, job) = harness
        .submitted
        .with(|s| s.clone())
        .expect("model request");
    let activities = r.require::<Arc<dyn iface_activity::Activities>>();
    #[cfg(any(test, feature = "acceptance"))]
    let initial_wait = activities.get(&activity).unwrap().state;
    let mut text = String::new();
    let mut retries = 0;
    let deadline = clock.now_ns().saturating_add(if scene == "model-real" {
        120_000_000_000
    } else {
        30_000_000_000
    });
    loop {
        assert!(clock.now_ns() < deadline, "model I/O timeout");
        if activities.ready_queue().contains(&activity) {
            crate::run_next(r);
        }
        for e in events.drain(&owner, Delivery::Inbox, 16) {
            if e.source != job {
                continue;
            }
            assert!(e.related.contains(&activity) && e.related.contains(&context));
            match e.kind.as_str() {
                MODEL_RETRY => {
                    text.clear();
                    retries += 1;
                    if scene != "model-real" {
                        serial
                            .write(format!("{scene}: retry {:?}\n", e.content).as_bytes())
                            .unwrap();
                    }
                }
                MODEL_PROGRESS => {
                    let Value::Text(s) = e.content else {
                        panic!("scene expects text")
                    };
                    if scene != "model-real" {
                        serial
                            .write(format!("{scene}: progress {s}\n").as_bytes())
                            .unwrap();
                    }
                    text.push_str(&s);
                }
                MODEL_FAILED => panic!("model request failed: {:?}", e.content),
                MODEL_COMPLETED => {
                    let value = |key: &str| match e
                        .attributes
                        .iter()
                        .find(|a| a.name == key)
                        .map(|a| &a.value)
                    {
                        Some(Value::U64(n)) => *n,
                        _ => panic!("missing model usage"),
                    };
                    let usage = Usage {
                        input_tokens: value("input_tokens"),
                        cached_input_tokens: value("cached_input_tokens"),
                        output_tokens: value("output_tokens"),
                    };
                    assert_eq!(control.usage(&owner), usage);
                    let view = contexts.view(&context, &[2]).unwrap();
                    let [Segment::Open(open)] = view.segments.as_slice() else {
                        panic!("model output tail")
                    };
                    let saved: String = open
                        .parts
                        .iter()
                        .map(|p| match p {
                            Part::Text(s) => s.as_str(),
                            _ => panic!("expected text"),
                        })
                        .collect();
                    assert!(!saved.is_empty());
                    assert_eq!(saved, text);
                    // The completion event can precede resumption. The runtime
                    // releases the wake record as soon as the requester's turn ends.
                    while runtime.active_count(&owner) != 0 {
                        assert!(clock.now_ns() < deadline, "model waiter did not finish");
                        crate::run_next(r);
                        #[cfg(target_os = "none")]
                        agent_base::carriers::yield_now();
                    }
                    assert_eq!(harness.resumes.with(|counts| counts.1), 1);
                    #[cfg(any(test, feature = "acceptance"))]
                    if scene == "review-15" {
                        let iface_activity::State::Waiting(WaitCondition::Model(target)) =
                            &initial_wait
                        else {
                            panic!("expected model wait");
                        };
                        let (early, resumes) = harness.resumes.with(|s| *s);
                        let evidence = serde_json::json!({"request":job.to_string(),"activity":activity.to_string(),"wait_kind":"model","wait_target":target.to_string(),"completed_request":e.source.to_string(),"dispatches_while_pending":early,"resumptions":resumes});
                        serial
                            .write(format!("m4 {scene} {evidence}\n").as_bytes())
                            .unwrap();
                    }
                    if scene == "model-real" {
                        let preview: String = saved.chars().take(40).collect();
                        serial
                            .write(format!("{scene}: reply {preview}\n").as_bytes())
                            .unwrap();
                    } else {
                        serial
                            .write(format!("{scene}: context {saved}\n").as_bytes())
                            .unwrap();
                    }
                    serial
                        .write(format!("{scene}: usage {usage:?}\n").as_bytes())
                        .unwrap();
                    return retries;
                }
                _ => panic!("unexpected model event"),
            }
        }
        #[cfg(target_os = "none")]
        agent_base::carriers::yield_now();
    }
}
