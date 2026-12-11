use super::*;

const MOD: u64 = 65521;

struct Generated {
    original: ContentHash,
    selected: ContentHash,
    start: u64,
    ready: u64,
    translation: u64,
}

#[derive(Clone, Copy)]
struct Producer {
    seed: u64,
    steps: u64,
    work: u64,
    delay: u64,
}

// r8 holds a reduced accumulator and r9 the next reduced term.
pub(super) fn accumulate(term: u64, work: u64) -> String {
    format!("mov r9,{term}
mov r10,{work}
loop:
mov r11,0
cmp r10,r11
je done
add r8,r9
mov r11,{MOD}
cmp r8,r11
jb reduced
sub r8,r11
reduced:
mov r11,1
add r9,r11
sub r10,r11
mov r11,{MOD}
cmp r9,r11
jb loop
sub r9,r11
jmp loop
done:")
}

impl Producer {
    fn generate(self, s: &Scene, env: &ObjectId, i: u64) -> Generated {
        let _generate = iface_environment::timing::scope(iface_environment::timing::Phase::Generate, || s.clock.now_ns());
        let start = s.clock.now_ns();
        let submit = |bump: u64| {
            let term = (self.seed % MOD + i % MOD + bump) % MOD;
            let loop_body = accumulate(term, self.work);
            let body = format!(".entry step{i}\n.exit next\nstep{i}:\n{loop_body}\nexit next");
            let mut translation = 0;
            let fragment = s.stream.observe_submissions(&s.batch, env, &mut |event| {
                if let stream::SubmissionEvent::Translation { elapsed_ns, .. } = event {
                    translation = elapsed_ns;
                }
            }).unwrap().submit(&body).unwrap();
            (fragment, translation)
        };
        let (v1, first_ns) = submit(1);
        let (selected, translation) = if i == self.steps / 2 {
            let (v2, ns) = submit(3);
            (v2.hash, ns)
        } else {
            (v1.hash, first_ns)
        };
        while s.clock.now_ns().saturating_sub(start) < self.delay {
            core::hint::spin_loop();
        }
        Generated {
            original: v1.hash,
            selected,
            start,
            ready: s.clock.now_ns(),
            translation,
        }
    }

    fn launch(self, s: &Scene, env: &ObjectId, i: u64) -> Arc<ThreadLock<Option<Generated>>> {
        let slot = Arc::new(ThreadLock::new(None));
        let (scene, environment, result) = (s.clone(), env.clone(), slot.clone());
        let task = Box::new(move || {
            let code = self.generate(&scene, &environment, i);
            result.with(|v| *v = Some(code));
        });
        match s.carriers.dispatch(1, task) {
            Ok(()) => {}
            Err(iface_platform::PlatformError::InvalidCpu) => {
                let code = self.generate(s, env, i);
                slot.with(|v| *v = Some(code));
            }
            Err(e) => panic!("generator carrier {e:?}"),
        }
        slot
    }
}

pub(super) fn run(b: &Bench) -> u64 {
    let s = &b.s;
    let p = Producer {
        seed: b.seed,
        steps: b.param("steps"),
        work: b.param("work"),
        delay: b.param("emit_us").checked_mul(1000).unwrap(),
    };
    assert!(p.steps >= 4);
    let env = s.env.create().unwrap();
    let owner = s.id("bench");
    let init = s.fragment(
        &env,
        &format!(
            ".entry init\n.exit next\ninit:\nmov r8,{}\nexit next",
            p.seed % MOD
        ),
    );
    let flow = s.stream.create(init, &env).unwrap();
    let activity = s.stream.start(&flow, &env, &owner, None).unwrap();
    s.next(&activity);
    let mut value = boundary(s, &activity, init).frame.registers[0];
    samples(s);
    let mut incoming = init;
    let mut code = p.generate(s, &env, 0);
    let mut resumed = None;
    let mut phases = iface_environment::timing::cursor();
    for i in 0..p.steps {
        append(s, &flow, incoming, code.original);
        let request = if code.original != code.selected {
            let at = s.clock.now_ns();
            s.stream
                .edit(
                    &flow,
                    Edit::Replace {
                        edge: edge(incoming),
                        fragment: code.selected,
                    },
                )
                .unwrap();
            Some(at)
        } else {
            None
        };
        if let Some(missing) = resumed.take() {
            s.next(&activity);
            b.record(json!({"kind":"code-wait","step":i,"missing_ns":missing,"resumed_ns":s.clock.now_ns()}));
        }
        let next = (i > 0 && i + 1 < p.steps).then(|| p.launch(s, &env, i + 1));
        let frame = boundary(s, &activity, code.selected);
        let end = s.clock.now_ns();
        let records = samples(s);
        let instant = |kind: &str| {
            records
                .iter()
                .find(|r| r.kind == kind && r.activity.as_ref() == Some(&activity))
                .unwrap()
                .time_ns
        };
        if let Some(requested) = request {
            b.record(json!({"kind":"edit","step":i,"requested_ns":requested,"applied_ns":instant("stream.edge_selected")}));
        }
        let result = frame.frame.registers[0];
        b.record(json!({"kind":"step","i":i,"version":if request.is_some(){2}else{1},
            "input":value,"output":result,"gen_ns":code.start,"ready_ns":code.ready,
            "begin_ns":instant("stream.fragment_enter"),"end_ns":end,"translation_ns":code.translation}));
        b.phases(&mut phases);
        value = result;
        incoming = code.selected;
        if i == 0 {
            assert_eq!(s.stream.step(&activity).unwrap(), Progress::Waiting);
            let missing = samples(s)
                .into_iter()
                .find(|r| r.kind == "stream.code_missing" && r.activity.as_ref() == Some(&activity))
                .unwrap();
            resumed = Some(missing.time_ns);
            code = p.generate(s, &env, 1);
        } else if let Some(future) = next {
            (s.idle.0)();
            code = future.with(Option::take).expect("generated next step");
        }
    }
    s.stop(&flow, incoming);
    assert_eq!(s.scheduled(&activity, Service::drive), Progress::Ended);
    value
}
