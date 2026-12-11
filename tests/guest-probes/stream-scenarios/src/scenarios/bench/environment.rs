use super::*;
use iface_environment::timing::{Phase, scope};

fn target(flow: &ObjectId, hash: ContentHash, env: &ObjectId, args: bool) -> BindingTarget {
    let params = if args {
        vec![Parameter::new("value", ValueType::U64)]
    } else {
        vec![]
    };
    BindingTarget::Interface(Interface {
        signature: Signature::new(params, vec![ValueType::U64]),
        implementor: Implementor::Stream {
            flow: flow.clone(),
            entry: hash,
            environment: env.clone(),
        },
    })
}

fn bind(s: &Scene, env: &ObjectId, name: &str, value: BindingTarget) {
    let kind = match &value {
        BindingTarget::Region(_) => TargetKind::Region,
        BindingTarget::Interface(_) => TargetKind::Interface,
        BindingTarget::Open(kind) => *kind,
    };
    let slot = s.env.declare(env, name, kind, None).unwrap();
    s.env.bind(env, slot, value).unwrap();
}

fn saved(s: &Scene, id: &ObjectId) -> Json {
    let _record = iface_environment::timing::scope(iface_environment::timing::Phase::Snapshot, || s.clock.now_ns());
    let activity = s.activities.get(id).unwrap();
    let ResumeState::Stream {
        fragment,
        instruction,
        frame,
    } = activity.resume
    else {
        panic!("stream continuation")
    };
    json!({"activity":activity.id.to_string(),"pc":pos(fragment,instruction),"args":[frame.registers[0]]})
}

/// Each sample uses the installed publisher, environment and runtime. Keep
/// verification, target construction, publication and trace export outside the clocks.
pub(super) fn mechanisms(b: &Bench, registry: &Registry) -> u64 {
    let s = &b.s;
    let caller = s.env.create().unwrap();
    let callee = s.env.create().unwrap();
    let owner = s.id("bench");
    let body = ".entry empty\nempty:\nret";
    let empty = s.fragment(&callee, body);
    let child = s.stream.create(empty, &callee).unwrap();
    let interface = BindingTarget::Interface(Interface {
        signature: Signature::new(vec![], vec![]),
        implementor: Implementor::Stream { flow: child, entry: empty, environment: callee.clone() },
    });
    bind(s, &caller, "empty", interface);
    let code = s.fragment(&caller, ".entry e\n.interface empty () -> ()\ne:\ncall empty () -> ()\nret");
    let flow = s.stream.create(code, &caller).unwrap();
    let proof = stream::verify(body, &[]).unwrap();
    let image = Arc::new(stream::translate(&proof).unwrap());
    let program = registry.require::<stream::Publish>()(image, &proof).unwrap();
    let mut frame = stream::NativeFrame::default();
    let objects = [b.word_object(1), b.word_object(2)];
    let slot = s.bind_region(&caller, "item", &objects[0], 8);
    let region = |i: usize| BindingTarget::Region(Region { object: objects[i].clone(), offset: 0, length: 8 });
    let mut phases = iface_environment::timing::cursor();
    for i in 0..b.param("iterations") {
        let old = i as usize % 2;
        let new = 1 - old;
        let target = region(new);
        assert_eq!(s.env.resolve(&caller, slot).unwrap().target, region(old));
        let begin = s.clock.now_ns();
        let submitted = s.env.bind(&caller, slot, target);
        let end = s.clock.now_ns();
        submitted.unwrap();
        assert_eq!(s.env.resolve(&caller, slot).unwrap().target, region(new));
        s.env.boundary(&caller).unwrap();
        assert_eq!(s.env.resolve(&caller, slot).unwrap().target, region(new));

        let start = s.clock.now_ns();
        let stop = program.enter(0, &mut frame, &mut [], &[]);
        let finish = s.clock.now_ns();
        assert_eq!(stop.unwrap(), stream::NativeStop::Return(0));

        let activity = s.stream.start(&flow, &caller, &owner, None).unwrap();
        s.next(&activity);
        samples(s);
        assert_eq!(s.scheduled(&activity, Service::drive), Progress::Ended);
        let records = samples(s);
        let at = |kind| {
            let mut matches = records.iter().filter(|r| r.kind == kind && r.activity.as_ref() == Some(&activity)
                && r.object.as_ref() == Some(&callee));
            let at = matches.next().expect("callee transition").time_ns;
            assert!(matches.next().is_none());
            at
        };
        b.record(json!({"kind":"mechanism", "i":i, "rebind":[begin,end], "fragment":[start,finish],
            "cross_call":[at("environment.stream_call_start"),at("environment.stream_call_ns")]}));
        b.phases(&mut phases);
    }
    b.param("iterations")
}

pub(super) fn operations(b: &Bench) -> u64 {
    let s = &b.s;
    let template = s.env.create().unwrap();
    let owner = s.id("bench");
    let sources = [
        ".entry e\n.exit next\ne:\nmov r8,[item+0]\nexit next",
        ".entry e\n.exit next\ne:\nmov r9,[item+0]\nexit next",
        ".entry e\n.exit next\n.interface cross (u64) -> (u64)\ne:\ncall cross (r8) -> (r10)\nexit next",
        ".entry e\n.exit next\n.interface repair (u64) -> (u64)\ne:\ncall repair (r8) -> (r11)\nexit next",
        ".entry add\nadd:\nmov r9,[bonus+0]\nadd r8,r9\nret",
    ];
    let [read, reread, cross, retry, add] = s.fragments(&template, sources);
    let caller_flow = s.stream.create(read, &template).unwrap();
    for (from, to) in [(read, reread), (reread, cross), (cross, retry)] {
        append(s, &caller_flow, from, to);
    }
    s.stop(&caller_flow, retry);
    let callee_flow = s.stream.create(add, &template).unwrap();
    let bonus = b.word_object(7);
    let mut total = 0;
    let mut phases = iface_environment::timing::cursor();
    for i in 0..b.param("iterations") {
        let now = || s.clock.now_ns();
        let start = now();
        let caller = s.env.create().unwrap();
        let callee = s.env.create().unwrap();
        let created = now();
        let data = b.word_region(&caller, "item", b.seed + i);
        let replacement = b.word_object(b.seed + i + 1);
        s.bind_region(&callee, "bonus", &bonus, 8);
        let implementation = target(&callee_flow, add, &callee, true);
        bind(s, &caller, "cross", implementation.clone());
        let activity = s.stream.start(&caller_flow, &caller, &owner, None).unwrap();
        s.next(&activity);
        let rebind = now();
        let before = boundary(s, &activity, read).frame.registers[0];
        s.bind_region(&caller, "item", &replacement, 8);
        let after = boundary(s, &activity, reread).frame.registers[1];
        let rebound = now();
        samples(s);
        let result = boundary(s, &activity, cross).frame.registers[2];
        let metrics = samples(s);
        let at = |kind: &str| {
            metrics
                .iter()
                .find(|m| m.kind == kind && m.activity.as_ref() == Some(&activity))
                .unwrap()
                .time_ns
        };
        let cross_call = [
            at("environment.stream_call_start"),
            at("environment.stream_call_ns"),
        ];
        assert_eq!(s.scheduled(&activity, Service::drive), Progress::Waiting);
        let missing = samples(s)
            .into_iter()
            .find(|r| r.kind == "environment.missing" && r.activity.as_ref() == Some(&activity))
            .unwrap();
        let suspended = saved(s, &activity);
        bind(s, &caller, "repair", implementation);
        s.next(&activity);
        let retried = saved(s, &activity);
        let done = boundary(s, &activity, retry);
        assert_eq!(done.frame.registers[3], result);
        let retried_ns = samples(s)
            .into_iter()
            .find(|r| {
                r.kind == "environment.binding_retry" && r.activity.as_ref() == Some(&activity)
            })
            .unwrap()
            .time_ns;
        assert_eq!(s.scheduled(&activity, Service::drive), Progress::Ended);
        b.record(json!({"kind":"env-iteration","i":i,"caller":caller.to_string(),"callee":callee.to_string(),
            "before":before,"after":after,"result":result,"suspended":suspended,"retried":retried,
            "create":[start,created],"rebind":[rebind,rebound],"cross_call":cross_call,"env_miss":[missing.time_ns,retried_ns]}));
        b.phases(&mut phases);
        total += result;
        s.env.destroy(&caller).unwrap();
        s.env.destroy(&callee).unwrap();
        s.objects.delete(&data).unwrap();
        s.objects.delete(&replacement).unwrap();
    }
    warm_region_calls(b, &owner);
    total
}

/// Keep the fresh-environment repair experiment intact. This companion series
/// measures the registered drive entry on two already-bound, distinct regions.
fn warm_region_calls(b: &Bench, owner: &ObjectId) {
    let s = &b.s;
    let caller = s.env.create().unwrap();
    let callee = s.env.create().unwrap();
    let input = b.word_region(&caller, "item", b.seed);
    let bonus = b.word_region(&callee, "bonus", 7);
    let add = s.fragment(&callee, ".entry add\nadd:\nmov r9,[bonus+0]\nadd r8,r9\nret");
    let child = s.stream.create(add, &callee).unwrap();
    bind(s, &caller, "cross", target(&child, add, &callee, true));
    let code = s.fragment(&caller, ".entry e\n.interface cross (u64) -> (u64)\ne:\nmov r8,[item+0]\ncall cross (r8) -> (r10)\nret");
    let flow = s.stream.create(code, &caller).unwrap();
    for iteration in 0..=b.param("iterations") {
        let activity = s.stream.start(&flow, &caller, owner, None).unwrap();
        s.next(&activity);
        samples(s);
        let counts = s.stream.execution_counts();
        let begin = s.clock.now_ns();
        let progress = s.scheduled(&activity, Service::drive);
        let end = s.clock.now_ns();
        assert_eq!(progress, Progress::Ended);
        let after = s.stream.execution_counts();
        let result = s.stream.read_frame(&activity).unwrap().registers[2];
        assert_eq!(result, b.seed + 7);
        let records = samples(s);
        let at = |kind| {
            let mut matching = records.iter().filter(|r| r.kind == kind && r.activity.as_ref() == Some(&activity)
                && r.object.as_ref() == Some(&callee));
            let time = matching.next().expect("callee transition").time_ns;
            assert!(matching.next().is_none());
            time
        };
        b.record(json!({"kind":"env-drive","i":iteration,"warmup":iteration==0,
            "caller":caller.to_string(),"callee":callee.to_string(),"result":result,
            "drive":[begin,end],"cross_call":[at("environment.stream_call_start"),at("environment.stream_call_ns")],
            "native":after.0-counts.0,"interpreted":after.1-counts.1}));
    }
    s.env.destroy(&caller).unwrap();
    s.env.destroy(&callee).unwrap();
    s.objects.delete(&input).unwrap();
    s.objects.delete(&bonus).unwrap();
}

// Resolve each live binding anew, and identify the precise immutable revision
// supplying its bytes. A repeated production of equal data has a different ID.
fn blocks(s: &Scene, env: &ObjectId, names: &[String]) -> (Vec<String>, Vec<u64>) {
    let _inspect = scope(Phase::InspectRetainedBlocks, || s.clock.now_ns());
    names
        .iter()
        .map(|name| {
            let slot = s.env.find(env, name).unwrap();
            let BindingTarget::Region(region) = s.env.resolve(env, slot).unwrap().target else {
                panic!("prefix region")
            };
            let record = s.objects.read(&region.object, None).unwrap();
            (
                format!("{}@{}", record.revision.id.to_string(), record.revision.version),
                u64::from_le_bytes(record.data.bytes.try_into().unwrap()),
            )
        })
        .unzip()
}

pub(super) fn recovery(b: &Bench) -> u64 {
    let s = &b.s;
    let env = s.env.create().unwrap();
    let repair = s.controller("bench.environment.repair", &env);
    let owner = s.id("bench");
    let names: Vec<_> = (0..b.param("blocks"))
        .map(|i| format!("block{i}"))
        .collect();
    let failure = b.params["failure"].as_str().unwrap();
    let (name, instruction, decl, patch) = match failure {
        "dependency" => {
            let obj = b.word_object(7);
            (
                "dependency",
                String::from("mov r10,[dependency+0]"),
                String::new(),
                BindingTarget::Region(Region {
                    object: obj,
                    offset: 0,
                    length: 8,
                }),
            )
        }
        "command" | "interface" => {
            let name = if failure == "command" {
                "command.finish"
            } else {
                "finish"
            };
            let code = s.fragment(&env, ".entry provide\nprovide:\nmov r8,7\nret");
            let flow = s.stream.create(code, &env).unwrap();
            (
                name,
                format!("call {name} () -> (r10)"),
                format!(".interface {name} () -> (u64)\n"),
                target(&flow, code, &env, false),
            )
        }
        _ => panic!("unknown environment failure"),
    };
    let init = s.fragment(&env, ".entry init\n.exit next\ninit:\nexit next");
    let flow = s.stream.create(init, &env).unwrap();
    let mut previous = init;
    for (i, name) in names.iter().enumerate() {
        b.word_region(&env, name, 0);
        let term = (b.seed % 65521 + i as u64 % 65521) % 65521;
        let body = arithmetic::accumulate(term, b.param("work"));
        let code = s.fragment(
            &env,
            &format!(".entry e\n.exit next\ne:\nmov r8,0\n{body}\nmov [{name}+0],r8\nexit next"),
        );
        append(s, &flow, previous, code);
        previous = code;
    }
    let mut finish = format!(".entry e\n.exit done\n{decl}e:\n{instruction}\nmov r8,0\n");
    for name in &names {
        finish.push_str(&format!("mov r9,[{name}+0]\nadd r8,r9\n"));
    }
    finish.push_str("add r8,r10\nexit done");
    let end = s.fragment(&env, &finish);
    append(s, &flow, previous, end);
    s.stop(&flow, end);
    s.subscribe(
        &repair.agent,
        ObjectScope::Source(env.clone()),
        "environment.missing",
    );
    samples(s);
    let mut phases = iface_environment::timing::ENABLED.then(iface_environment::timing::cursor);
    let start = s.clock.now_ns();
    let activity = s.stream.start(&flow, &env, &owner, None).unwrap();
    s.next(&activity);
    assert_eq!(s.scheduled(&activity, Service::drive), Progress::Waiting);
    let event = {
        let _receive = scope(Phase::ReceiveMissingEvent, || s.clock.now_ns());
        s.take_event(&repair.agent, "environment.missing")
    };
    assert_eq!(attr(&event, "name"), &Value::Text(name.into()));
    let (original, before) = blocks(s, &env, &names);
    let environment = env.clone();
    let handler = scope(Phase::RunRepairHandler, || s.clock.now_ns());
    let patched = s.act(
        &repair,
        Some(&event.id),
        move |s, _| {
            bind(s, &environment, name, patch);
            s.clock.now_ns()
        },
    );
    drop(handler);
    s.next(&activity);
    let resumed = s.clock.now_ns();
    let (used, after) = blocks(s, &env, &names);
    let result = boundary(s, &activity, end).frame.registers[0];
    assert_eq!(s.scheduled(&activity, Service::drive), Progress::Ended);
    let records = samples(s);
    let finished = records
        .iter()
        .find(|r| r.kind == "activity.state.completed" && r.activity.as_ref() == Some(&activity))
        .expect("completed recovery activity")
        .time_ns;
    assert!(finished >= resumed);
    b.dispatches.set(
        records
            .iter()
            .filter(|r| r.kind == "activity.state.running")
            .count() as u64,
    );
    b.record(
        json!({"kind":"recovery","failure":failure,"cause":event.kind,"start_ns":start,
        "missing_ns":event.time_ns,"patched_ns":patched,"resumed_ns":resumed,"finished_ns":finished,
        "original":original,"used":used,"before":before,"after":after,"result":result}),
    );
    if let Some(cursor) = phases.as_mut() {
        b.phases(cursor);
    }
    result
}
