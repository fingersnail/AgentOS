use super::*;
use iface_activity::Start;
use iface_display::{DisplayAsset, DisplayCalls, DisplayPackages, Displays};
use iface_environment::{Access, BindingAccess};
use iface_kernel::{CallError, KernelInterface};
use iface_object::{ObjectError, ObjectRecord, ObjectStore, ObjectVersion, TypeProvider};

struct Identity;
impl KernelInterface for Identity {
    fn invoke(&self, _: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
        let [Value::Object(_)] = call.arguments.as_slice() else {
            return Err(CallError::InvalidArguments);
        };
        Ok(CallOutcome::Returned(call.arguments))
    }
}

pub fn programs(r: &Registry) {
    let (s, _claims) = Scene::manual("review-03", r);
    s.kernel
        .register_call(
            "review.identity",
            Signature::new(
                vec![Parameter::new("input", ValueType::Object)],
                vec![ValueType::Object],
            ),
            Arc::new(Identity),
        )
        .unwrap();
    let env = s.env.create().unwrap();
    let owner = s.controller("review.programs", &env);
    let input = s.data(&env, "input", &[21]);
    let output = s.data(&env, "output", &[0]);
    let fragment = s.fragment(
        &env,
        ".entry e\ne:\nmov r8,[input+0]\nadd r8,r8\nmov [output+0],r8\nret",
    );
    let flow = s.stream.create(fragment, &env).unwrap();
    let mut runs = Vec::new();
    for (kind, entry) in [
        ("builtin", Entry::Builtin("review.identity".into())),
        ("stream", Entry::Stream { flow, fragment }),
    ] {
        let revision = s
            .programs
            .register(Program {
                entry,
                interfaces: vec![],
                origin: None,
                previous: None,
            })
            .unwrap();
        let (environment, argument, output) = (env.clone(), input.clone(), output.clone());
        let (child, result) = s.act(&owner, None, move |s, ctx| {
            let child = s
                .programs
                .run(ctx, &revision, &environment, Some(&argument))
                .unwrap();
            loop {
                let running = s.activities.next((s.cpu)()).expect("program activity");
                assert_eq!(running.id, child);
                assert_eq!(running.start.program, revision);
                assert_eq!(running.start.agent, ctx.agent);
                assert_eq!(running.start.input.as_ref(), Some(&argument));
                s.activities.execute(&running).unwrap();
                if let State::Ended(end) = s.activities.get(&child).unwrap().state {
                    let iface_activity::EndState::Completed(object) = end else {
                        panic!("program execution failed {end:?}");
                    };
                    let id = match kind {
                        "builtin" => object.expect("builtin returned its input"),
                        _ => output,
                    };
                    let bytes = s.objects.read(&id, None).unwrap().data.bytes;
                    break (child, u64::from_le_bytes(bytes.try_into().unwrap()));
                }
            }
        });
        runs.push(
            json!({"entry":kind,"activity":child.to_string(),"started_by":"program.run","result":result}),
        );
    }
    report(&s, json!({"runs":runs}));
}

struct Double;
impl iface_environment::WordBuiltin for Double {
    fn invoke_words(
        &self,
        _: &ObjectId,
        _: &ObjectId,
        args: &[u64],
        results: &mut [u64],
    ) -> Result<(), CallError> {
        let ([n], [out]) = (args, results) else {
            return Err(CallError::InvalidArguments);
        };
        *out = n * 2;
        Ok(())
    }
}
impl KernelInterface for Double {
    fn invoke(&self, _: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
        let [Value::U64(n)] = call.arguments.as_slice() else {
            return Err(CallError::InvalidArguments);
        };
        Ok(CallOutcome::Returned(vec![Value::U64(n * 2)]))
    }
}
fn agent_double(s: &Scene, server: &Controller) {
    let msg = s.take_event(&server.agent, iface_event::MESSAGE_KIND);
    let activity = attr(&msg, "activity").clone();
    let request = attr(&msg, "request").clone();
    let Value::U64(input) = attr(&msg, "argument.0") else {
        panic!("Agent input")
    };
    let value = Value::U64(input * 2);
    s.act(server, Some(&msg.id), move |s, ctx| {
        s.call(
            ctx,
            "stream.reply.values",
            vec![
                activity,
                request,
                Value::Text(serde_json::to_string(&[value]).unwrap()),
            ],
        );
    });
}
pub fn calls(r: &Registry) {
    let (s, _claims) = Scene::manual("review-10", r);
    let env = s.env.create().unwrap();
    let other = s.env.create().unwrap();
    let owner = s.controller("review.calls.caller", &env);
    let server = s.controller("review.calls.server", &other);
    s.subscribe(
        &server.agent,
        ObjectScope::Related(server.agent.clone()),
        iface_event::MESSAGE_KIND,
    );
    let sig = Signature::new(
        vec![Parameter::new("n", ValueType::U64)],
        vec![ValueType::U64],
    );
    s.kernel
        .register_word_call(
            "review.double",
            sig.clone(),

            Arc::new(Double),
        )
        .unwrap();
    let entry=s.fragment(&env,".entry e\n.interface double (u64) -> (u64)\n.exit end\ne:\nmov r8,21\ncall double (r8) -> (r9)\nexit end");
    let caller = s.stream.create(entry, &env).unwrap();
    s.stop(&caller, entry);
    let callee = s.fragment(&other, ".entry e\ne:\nadd r8,r8\nret");
    let sub = s.stream.create(callee, &other).unwrap();
    let hash = service::<dyn DisplayPackages>(r)
        .pack(vec![(
            "index.html".into(),
            DisplayAsset {
                media_type: "text/html".into(),
                body: b"<p>double</p>".to_vec(),
            },
        )])
        .unwrap();
    let display = service::<dyn Displays>(r)
        .publish(&owner.agent, &env, hash, None)
        .unwrap();
    let gateway = service::<dyn DisplayCalls>(r);
    let slot = s.env.find(&env, "double").unwrap();
    let targets = [
        (
            "builtin",
            Implementor::Kernel { name: "review.double".into() },
        ),
        (
            "stream",
            Implementor::Stream {
                flow: sub,
                entry: callee,
                environment: other,
            },
        ),
        ("agent", Implementor::Agent(server.agent.clone())),
    ];
    let mut rows = Vec::new();
    for (kind, implementor) in targets {
        s.env
            .bind(&env, slot, bound(implementor, sig.clone()))
            .unwrap();
        s.env.boundary(&env).unwrap();
        for path in ["display", "harness", "stream"] {
            let value = if path == "stream" {
                let id = s.start(&owner, &caller, &env);
                s.next(&id);
                let mut progress = s.scheduled(&id, Service::drive);
                if progress == Progress::Waiting {
                    agent_double(&s, &server);
                    s.next(&id);
                    progress = s.scheduled(&id, Service::drive);
                }
                assert_eq!(progress, Progress::Ended);
                s.stream.read_frame(&id).unwrap().registers[1]
            } else {
                let (env, server, display, gateway) = (
                    env.clone(),
                    server.clone(),
                    display.revision.clone(),
                    gateway.clone(),
                );
                s.act(&owner, None, move |s, ctx| {
                    let args = vec![Value::U64(21)];
                    let out = if path == "display" {
                        gateway.invoke(
                            &display,
                            &ctx.activity,
                            Call {
                                name: "double".into(),
                                arguments: args,
                            },
                        )
                    } else {
                        s.env.invoke(ctx, &env, slot, args)
                    }
                    .unwrap();
                    let values = match out {
                        CallOutcome::Returned(values) => values,
                        CallOutcome::Pending(request) => {
                            if kind == "agent" {
                                agent_double(s, &server);
                            } else {
                                let child = s.activities.next((s.cpu)()).expect("stream callee");
                                assert_eq!(child.start.parent.as_ref(), Some(&ctx.activity));
                                assert_eq!(s.scheduled(&child.id, Service::drive), Progress::Ended);
                            }
                            s.env
                                .take_reply_result(&ctx.activity, &request)
                                .expect("completed reply")
                                .expect("typed reply")
                        }
                    };
                    let [Value::U64(value)] = values.as_slice() else {
                        panic!("double result")
                    };
                    *value
                })
            };
            rows.push(json!({"target":kind,"caller":path,"name":"double","args":[21],"result":[value],"environment":env.to_string()}));
        }
    }
    nested_register_calls(&s, &owner);
    report(&s, json!({"environment":env.to_string(),"calls":rows}));
}

fn nested_register_calls(s: &Scene, owner: &Controller) {
    let caller = s.env.create().unwrap();
    let middle = s.env.create().unwrap();
    let leaf = s.env.create().unwrap();
    let signature = Signature::new(
        vec![Parameter::new("left", ValueType::U64), Parameter::new("right", ValueType::U64)],
        vec![ValueType::U64, ValueType::U64],
    );
    let bind = |env: &ObjectId, name: &str, flow: &ObjectId, entry, destination: &ObjectId| {
        let slot = s.env.find(env, name).unwrap();
        let target = Implementor::Stream { flow: flow.clone(), entry, environment: destination.clone() };
        s.env.bind(env, slot, bound(target, signature.clone())).unwrap();
        s.env.boundary(env).unwrap();
    };
    let sum = s.fragment(&leaf, ".entry e\ne:\nadd r8,r9\nmov r9,77\nret");
    let sum_flow = s.stream.create(sum, &leaf).unwrap();
    let nested = s.fragment(&middle, ".entry e\n.interface sum (u64,u64) -> (u64,u64)\ne:\ncall sum (r9,r8) -> (r10,r11)\nadd r8,r10\nadd r9,r11\nret");
    bind(&middle, "sum", &sum_flow, sum, &leaf);
    let nested_flow = s.stream.create(nested, &middle).unwrap();
    // The 32nd transfer enters the leaf with both callers suspended. Returning
    // through the ordinary driver must restore their distinct register maps.
    // A repeated name still uses the argument and result registers of this PC.
    let direct_calls = "call sum (r10,r9) -> (r11,r8)\n".repeat(14)
        + "call sum (r11,r10) -> (r9,r11)\n";
    let text = format!(".entry e\n.interface sum (u64,u64) -> (u64,u64)\n.interface nested (u64,u64) -> (u64,u64)\ne:\nmov r9,11\nmov r10,13\n{direct_calls}call nested (r10,r9) -> (r11,r8)\nret");
    let entry = s.fragment(&caller, &text);
    bind(&caller, "sum", &sum_flow, sum, &leaf);
    bind(&caller, "nested", &nested_flow, nested, &middle);
    let flow = s.stream.create(entry, &caller).unwrap();
    let id = s.start(owner, &flow, &caller);
    s.next(&id);
    assert_eq!(s.scheduled(&id, Service::drive), Progress::Ended);
    assert_eq!(s.stream.read_frame(&id).unwrap().registers, [114, 37, 13, 63, 0, 0, 0, 0]);
}

fn report(s: &Scene, data: Json) {
    s.line(&format!("m4 {} {data}", s.name));
    s.line(&format!("{}: ok", s.name));
}
fn bound(implementor: Implementor, sig: Signature) -> BindingTarget {
    BindingTarget::Interface(Interface {
        signature: sig,
        implementor,
    })
}
fn empty() -> Signature {
    Signature::new(vec![], vec![])
}
fn target_state(target: BindingTarget) -> &'static str {
    match target {
        BindingTarget::Open(_) => "open",
        BindingTarget::Region(_) => "region",
        BindingTarget::Interface(_) => "interface",
    }
}

/// The probe only needs a deletable device identity. Its contents use the
/// regular object volume, including the provider's live-version index.
struct Device(Arc<dyn ObjectStore>);
impl TypeProvider for Device {
    fn kind(&self) -> &str {
        "review-device"
    }
    fn create(&self, id: &ObjectId, data: ObjectData) -> Result<u64, ObjectError> {
        self.0.write(id, data)
    }
    fn read(&self, id: &ObjectId, v: Option<u64>) -> Result<ObjectRecord, ObjectError> {
        self.0.read(id, v)
    }
    fn update(&self, id: &ObjectId, data: ObjectData) -> Result<u64, ObjectError> {
        self.0.write(id, data)
    }
    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
        self.0.delete(id)
    }
    fn list(&self) -> Result<Vec<ObjectVersion>, ObjectError> {
        self.0.list(self.kind())
    }
}

pub fn deleted(r: &Registry) {
    let (s, _claims) = Scene::manual("review-09", r);
    let env = s.env.create().unwrap();
    let owner = s.controller("review.deletion.controller", &env);
    s.objects.register(Box::new(Device(service(r)))).unwrap();
    let device = s
        .objects
        .create(
            "review-device",
            ObjectData {
                bytes: vec![],
                references: vec![],
            },
        )
        .unwrap()
        .id;
    let agent = s.controller("review.deletion.target", &env).agent;
    let hash = s.fragment(&env, ".entry e\ne:\nret");
    let flow = s.stream.create(hash, &env).unwrap();
    let region = s.data(&env, "source", &[1]);
    let targets = [
        (
            "region",
            region.clone(),
            BindingTarget::Region(Region {
                object: region,
                offset: 0,
                length: 8,
            }),
        ),
        (
            "device",
            device.clone(),
            bound(Implementor::Device(device), empty()),
        ),
        (
            "agent",
            agent.clone(),
            bound(Implementor::Agent(agent), empty()),
        ),
        (
            "stream",
            flow.clone(),
            bound(
                Implementor::Stream {
                    flow,
                    entry: hash,
                    environment: env.clone(),
                },
                empty(),
            ),
        ),
    ];
    let mut rows = Vec::new();
    for (label, deleted, target) in targets {
        let name = format!("target.{label}");
        let kind = if label == "region" {
            TargetKind::Region
        } else {
            TargetKind::Interface
        };
        let slot = s.env.declare(&env, &name, kind, None).unwrap();
        s.env.bind(&env, slot, target.clone()).unwrap();
        let saved = s.env.save(&env).unwrap();
        // A second slot has a different published target and this object queued.
        let queued = s
            .env
            .declare(&env, &format!("queued.{label}"), kind, None)
            .unwrap();
        let before = if kind == TargetKind::Region {
            let other = s.data(&env, "spare", &[2]);
            BindingTarget::Region(Region {
                object: other,
                offset: 0,
                length: 8,
            })
        } else {
            bound(
                Implementor::Kernel { name: "clock.now".into() },
                Signature::new(vec![], vec![ValueType::U64]),
            )
        };
        s.env.bind(&env, queued, before).unwrap();
        s.env.bind(&env, queued, target).unwrap();
        s.objects.delete(&deleted).unwrap();
        let current = target_state(s.env.resolve(&env, slot).unwrap().target);
        s.env.boundary(&env).unwrap();
        let pending = target_state(s.env.resolve(&env, queued).unwrap().target);
        let caller = CallContext {
            agent: owner.agent.clone(),
            activity: s.id("boot"),
        };
        let values = s.call(
            &caller,
            "env.restore",
            vec![Value::Object(env.clone()), Value::U64(saved.version)],
        );
        let [Value::Object(reloaded)] = values.as_slice() else {
            panic!("restored environment")
        };
        let reopened = target_state(s.env.resolve(reloaded, slot).unwrap().target);
        let resume = ResumeState::System {
            step: 0,
            saved: vec![],
        };
        let activity = s
            .activities
            .create(Start {
                agent: owner.agent.clone(),
                program: s
                    .programs
                    .register(Program {
                        entry: Entry::Builtin("review.deletion.waiter".into()),
                        interfaces: vec![],
                        origin: None,
                        previous: None,
                    })
                    .unwrap(),
                environment: reloaded.clone(),
                input: None,
                cause: None,
                parent: None,
                resume: resume.clone(),
            })
            .unwrap();
        s.next(&activity);
        s.subscribe_delivery(
            &owner.agent,
            ObjectScope::Source(reloaded.clone()),
            "environment.missing",
            Delivery::Inbox,
        );
        let access = if kind == TargetKind::Region {
            Access::Memory {
                offset: 0,
                length: 1,
                write: false,
            }
        } else {
            Access::Call(vec![])
        };
        assert!(matches!(
            s.env
                .access(reloaded, slot, &activity, resume, access)
                .unwrap(),
            BindingAccess::Waiting(_)
        ));
        let event = s.take_event(&owner.agent, "environment.missing");
        let Value::U64(missing_slot) = attr(&event, "slot") else {
            panic!("missing slot")
        };
        s.activities.cancel(&activity).unwrap();
        rows.push(json!({"kind":label,"deleted":deleted.to_string(),"slot":slot,"missing_slot":missing_slot,"current":current,"pending":pending,"reopened_after_reload":reopened,"access":event.kind}));
    }
    report(&s, json!({"targets":rows}));
}

pub fn tools(r: &Registry) {
    let (s, _claims) = Scene::manual("review-11", r);
    let env = s.env.create().unwrap();
    let owner = s.controller("review.tools.caller", &env);
    let server = s.controller("review.tools.server", &env);
    let initial = s.fragment(
        &env,
        ".entry e\n.exit end\ne:\nmov r8,1\nmov r9,0\ndiv r8,r9\nexit end",
    );
    let fix = s.fragment(
        &env,
        ".entry fix\n.exit finish\nfix:\nmov r8,7\nexit finish",
    );
    let flow = s.stream.create(initial, &env).unwrap();
    let broken = s.start(&owner, &flow, &env);
    s.next(&broken);
    assert_eq!(s.scheduled(&broken, Service::drive), Progress::Waiting);
    let ctx = CallContext {
        agent: owner.agent.clone(),
        activity: broken.clone(),
    };
    s.call(
        &ctx,
        "stream.repair.at",
        vec![Value::Object(broken.clone()), Value::Bytes(fix.0.to_vec())],
    );
    s.next(&broken);
    assert_eq!(
        s.scheduled(&broken, Service::step),
        Progress::Boundary(edge(fix))
    );
    let resumed = s.stream.boundary(&broken).unwrap().edge.fragment;
    s.stream.end(&broken).unwrap();

    s.data(&env, "sample", &[0x332211]);
    let entry=s.fragment(&env,".entry e\n.interface pair () -> (u64,u64)\n.exit end\ne:\ncall pair () -> (r8,r9)\nexit end");
    let flow = s.stream.create(entry, &env).unwrap();
    s.stop(&flow, entry);
    let slot = s.env.find(&env, "pair").unwrap();
    s.env
        .bind(
            &env,
            slot,
            bound(
                Implementor::Agent(server.agent.clone()),
                Signature::new(vec![], vec![ValueType::U64, ValueType::U64]),
            ),
        )
        .unwrap();
    s.subscribe(
        &server.agent,
        ObjectScope::Related(server.agent.clone()),
        iface_event::MESSAGE_KIND,
    );
    s.subscribe_delivery(
        &owner.agent,
        ObjectScope::Source(flow.clone()),
        "stream.observation",
        Delivery::Inbox,
    );
    s.call(
        &ctx,
        "stream.observe.region",
        vec![
            Value::Object(flow.clone()),
            Value::Object(s.id("observation")),
            Value::Bytes(entry.0.to_vec()),
            Value::U64(0),
            Value::Text("sample".into()),
            Value::U64(0),
            Value::U64(3),
        ],
    );
    let activity = s.start(&owner, &flow, &env);
    s.next(&activity);
    assert_eq!(s.scheduled(&activity, Service::drive), Progress::Waiting);
    let message = s.take_event(&server.agent, iface_event::MESSAGE_KIND);
    let request = attr(&message, "request").clone();
    let caller = activity.clone();
    s.act(&server, Some(&message.id), move |s, ctx| {
        s.call(
            ctx,
            "stream.reply.values",
            vec![
                Value::Object(caller),
                request,
                Value::Text(serde_json::to_string(&[Value::U64(21), Value::U64(42)]).unwrap()),
            ],
        );
    });
    s.next(&activity);
    assert_eq!(s.scheduled(&activity, Service::drive), Progress::Ended);
    let actual = s.stream.read_frame(&activity).unwrap();
    let sampled = s.take_event(&owner.agent, "stream.observation");
    let Value::Bytes(bytes) = attr(&sampled, "field.0") else {
        panic!("sample bytes")
    };
    let calls=[("repair-replacement","stream.repair.at"),("multi-value-reply","stream.reply.values"),("sample-region","stream.observe.region")]
        .map(|(op,tool)|json!({"operation":op,"tool":tool,"documented_parameters":s.kernel.call_doc(tool).unwrap().parameters}));
    report(
        &s,
        json!({"calls":calls,"replacement":fix.to_string(),"resumed_fragment":resumed.to_string(),"received_values":&actual.registers[..2],"region_bytes":bytes}),
    );
}

pub fn checkpoint(r: &Registry) {
    let (s, _claims) = Scene::manual("review-12", r);
    let env = s.env.create().unwrap();
    let owner = s.controller("review.boundary", &env);
    s.data(&env, "gate", &[0]);
    let old = s.data(&env, "witness", &[1]);
    let new = s.data(&env, "other", &[2]);
    let slot = s.env.find(&env, "witness").unwrap();
    let h = s.fragment(
        &env,
        ".entry e\n.exit end\ne:\nmov r9,0\nagain:\nmov r8,[gate+0]\ncmp r8,r9\nje again\nmov r10,[witness+0]\nexit end",
    );
    let next = s.fragment(&env, ".entry n\nn:\nret");
    let flow = s.stream.create(h, &env).unwrap();
    let id = s.start(&owner, &flow, &env);
    let timer = service::<dyn Interrupts>(r);
    timer.register(0x40, super::timer).unwrap();
    timer.arm(0, 1_000_000, TimerMode::Periodic).unwrap();
    s.next(&id);
    assert_eq!(s.stream.drive(&id).unwrap(), Progress::Yielded);
    let saved = s.activities.get(&id).unwrap().resume;
    let ResumeState::Stream {
        instruction: pc,
        ref frame,
        ..
    } = saved
    else {
        panic!("checkpoint")
    };
    let first = s.objects.read(&flow, None).unwrap().revision.version;
    let first_env = s.env.save(&env).unwrap().version;
    assert!(s.stream.boundary(&id).is_err());
    s.stream
        .edit(
            &flow,
            Edit::Append {
                edge: edge(h),
                fragment: next,
            },
        )
        .unwrap();
    assert!(
        matches!(s.env.resolve(&env,slot).unwrap().target,BindingTarget::Region(Region{object,..}) if object==old)
    );
    s.bind_region(&env, "witness", &new, 8);
    assert!(
        s.stream
            .advance_boundary(iface_stream::Boundary {
                activity: id.clone(),
                flow: flow.clone(),
                edge: edge(h),
                frame: frame.clone()
            })
            .is_err()
    );
    s.env
        .write_region(
            &env,
            s.env.find(&env, "gate").unwrap(),
            0,
            &1u64.to_le_bytes(),
        )
        .unwrap();
    s.next(&id);
    let ResumeState::Stream {
        instruction: at, ..
    } = s.activities.get(&id).unwrap().resume
    else {
        panic!("resume")
    };
    assert_eq!(at, pc);
    assert_eq!(s.stream.target(&flow, edge(h)).unwrap(), Target::Open);
    assert!(
        matches!(s.env.resolve(&env,slot).unwrap().target,BindingTarget::Region(Region{object,..}) if object==new)
    );
    let Progress::Boundary(exit) = s.scheduled(&id, Service::step) else {
        panic!("real exit")
    };
    // The load after the timer checkpoint still uses this fragment's entry binding.
    assert_eq!(s.stream.read_frame(&id).unwrap().registers[2], 1);
    assert_eq!(s.stream.boundary(&id).unwrap().edge, exit);
    assert_eq!(
        s.stream.target(&flow, exit).unwrap(),
        Target::Fragment(next)
    );
    assert!(
        matches!(s.env.resolve(&env,slot).unwrap().target,BindingTarget::Region(Region{object,..}) if object==new)
    );
    let last = s.objects.read(&flow, None).unwrap().revision.version;
    let last_env = s.env.save(&env).unwrap().version;
    let mut commits = 0;
    loop {
        let batch = s.measurements.drain(0, 128);
        commits += batch
            .records
            .iter()
            .filter(|m| m.activity.as_ref() == Some(&id) && m.kind == "stream.boundary")
            .count();
        if batch.records.len() < 128 {
            break;
        }
    }
    s.stream.end(&id).unwrap();
    report(
        &s,
        json!({"activity":id.to_string(),"fragment":h.to_string(),"checkpoint_boundary":Json::Null,"boundary_commits":commits,
        "stops":[{"kind":"checkpoint","pc":pc,"version":first,"bind_version":first_env},{"kind":"resume","pc":at,"version":first,"bind_version":first_env},{"kind":"exit","version":last,"bind_version":last_env}]}),
    );
}
