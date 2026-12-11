use super::subscriptions::subscribe;
use super::*;
use iface_activity::{Activity, EndState};
use iface_environment::{Environments, ForkMode, Region, Target, TargetKind};
use iface_event::{Decision, Delivery, ObjectScope, SEMANTIC_BATCH, SEMANTIC_UNCHECKED};
use iface_kernel::CallContext;
use iface_object::{ObjectData, ObjectVersion};
use iface_program::Program;
use iface_stream::{Edit, Exit, ProgramStreams};

struct Workload<'a> {
    acts: &'a dyn Activities,
    env: &'a dyn Environments,
    programs: &'a dyn Programs,
    streams: &'a dyn ProgramStreams,
    objects: &'a dyn Objects,
    _claims: crate::scenarios::ManualClaims<'a>,
    caller: CallContext,
    home: ObjectId,
}
impl<'a> Workload<'a> {
    fn new(r: &'a Registry) -> Self {
        let owner = r.require::<SystemServices>().host.mount("review.program.parent", Arc::new(Done)).unwrap();
        let host = r.require::<Arc<dyn HarnessHost>>();
        let acts = r.require::<Arc<dyn Activities>>().as_ref();
        // This fixture acts as the parent inside a running kernel call.
        let claims = crate::scenarios::ManualClaims::new(r);
        host.send(&owner, &owner, None, Value::Unit).unwrap();
        let parent = host.wake_one().unwrap().unwrap();
        let running = acts.next(0).unwrap();
        assert_eq!(running.id, parent);
        let home = running.start.environment;
        Self {
            acts,
            _claims: claims,
            env: r.require::<Arc<dyn Environments>>().as_ref(),
            programs: r.require::<Arc<dyn Programs>>().as_ref(),
            streams: r.require::<Arc<dyn ProgramStreams>>().as_ref(),
            objects: r.require::<Arc<dyn Objects>>().as_ref(),
            caller: CallContext {
                agent: owner,
                activity: parent,
            },
            home,
        }
    }
    fn number(&self, value: u64) -> ObjectId {
        self.objects
            .create(
                "environment-region",
                ObjectData {
                    bytes: value.to_le_bytes().to_vec(),
                    references: Vec::new(),
                },
            )
            .unwrap()
            .id
    }
    fn bind(&self, name: &str, object: &ObjectId) -> u32 {
        let slot = self
            .env
            .declare(&self.home, name, TargetKind::Region, None)
            .unwrap();
        self.env
            .bind(
                &self.home,
                slot,
                Target::Region(Region {
                    object: object.clone(),
                    offset: 0,
                    length: 8,
                }),
            )
            .unwrap();
        slot
    }
    fn read(&self, env: &ObjectId, slot: u32) -> u64 {
        let mut bytes = [0; 8];
        self.env.read_region(env, slot, 0, &mut bytes).unwrap();
        u64::from_le_bytes(bytes)
    }
    fn compile(&self, env: &ObjectId, body: &str) -> (ObjectId, ObjectVersion) {
        let source = format!(".entry start\n.exit done\nstart:\n{body}\nexit done");
        let batch = self.streams.open_submission_batch().unwrap();
        let fragment = self.streams.submit_scoped(&batch, &source, env).unwrap().hash;
        let flow = self.streams.create(fragment, env).unwrap();
        self.streams
            .edit(
                &flow,
                Edit::Disconnect {
                    edge: Exit {
                        fragment,
                        number: 0,
                    },
                    end: true,
                },
            )
            .unwrap();
        let revision = self
            .programs
            .register(Program {
                entry: Entry::Stream {
                    flow: flow.clone(),
                    fragment,
                },
                interfaces: Vec::new(),
                origin: None,
                previous: None,
            })
            .unwrap();
        (flow, revision)
    }
    fn run(&self, program: &ObjectVersion, env: &ObjectId, input: Option<&ObjectId>) -> Activity {
        let id = self
            .programs
            .run(&self.caller, program, env, input)
            .unwrap();
        while let Some(claim) = self.acts.next_shared(0) {
            assert_eq!(claim.id, id);
            self.acts.execute(&claim).unwrap();
        }
        let activity = self.acts.get(&id).unwrap();
        assert!(!matches!(
            activity.state,
            State::Ready | State::Running { .. }
        ));
        activity
    }
}

pub(crate) fn publishers(r: &Registry) {
    let w = Workload::new(r);
    let bus = r.require::<Arc<dyn Events>>();
    let system = &r.require::<SystemServices>().host;
    let matcher = w
        .objects
        .list("agent")
        .unwrap()
        .into_iter()
        .map(|v| v.id)
        .find(|id| {
            let (program, _) = system.describe(id).unwrap();
            w.programs.read(&program).unwrap().entry == Entry::Builtin("system.matcher".into())
        })
        .unwrap_or_else(|| {
            let id = system.mount("review.judge", Arc::new(Done)).unwrap();
            bus.bind_matcher(&id).unwrap();
            id
        });
    let (flow, stream) = w.compile(&w.home, "mov r8,1");
    let mut rows = Vec::new();
    for (publisher, kind, source) in [
        ("env", "environment.binding_changed", &w.home),
        ("stream", "stream.end", &flow),
    ] {
        let raw = super::super::agent_scenes::random(r, "observer");
        let filtered = super::super::agent_scenes::random(r, "observer");
        subscribe(
            r,
            &raw,
            Some(kind),
            ObjectScope::Source(source.clone()),
            Vec::new(),
            None,
        );
        subscribe(
            r,
            &filtered,
            Some(kind),
            ObjectScope::Source(source.clone()),
            Vec::new(),
            Some("record this event"),
        );
        for (name, decision) in [
            ("match", Decision::Match),
            ("unavailable", Decision::Unchecked),
        ] {
            if publisher == "env" {
                w.env
                    .declare(&w.home, name, TargetKind::Region, None)
                    .unwrap();
            } else {
                assert!(matches!(
                    w.run(&stream, &w.home, None).state,
                    State::Ended(EndState::Completed(_))
                ));
            }
            let originals = bus.drain(&raw, Delivery::Inbox, 2);
            let [original] = originals.as_slice() else {
                panic!("one original")
            };
            let notices = bus.drain(&matcher, Delivery::Wake, usize::MAX);
            let notice = notices
                .iter()
                .find(|e| e.kind == SEMANTIC_BATCH && e.source == original.id)
                .expect("matcher delivery");
            let Value::U64(ticket) = notice.content else {
                panic!("ticket")
            };
            let batch = bus.take_batch(ticket).unwrap();
            let [candidate] = batch.candidates.as_slice() else {
                panic!("one semantic target")
            };
            let judged = bus.pending_event(candidate).unwrap();
            assert_eq!(judged.as_ref(), original);
            bus.decide(candidate.clone(), decision).unwrap();
            let deliveries = bus.drain(&filtered, Delivery::Inbox, 2);
            let [delivered] = deliveries.as_slice() else {
                panic!("one semantic delivery")
            };
            let body = |e: &Event| format!("{:?} {:?}", e.attributes, e.content);
            let unchecked = delivered
                .attributes
                .iter()
                .any(|attr| attr.name == SEMANTIC_UNCHECKED && attr.value == Value::Bool(true));
            rows.push(json!({
                "publisher": publisher,
                "decision": name,
                "event": original.id.to_string(),
                "delivered": delivered.id.to_string(),
                "judged_content": body(&judged),
                "original_content": body(original),
                "unchecked": unchecked,
            }));
        }
    }
    report(r, "review-04", json!({"deliveries":rows}));
}

pub(crate) fn actual_writes(r: &Registry) {
    let w = Workload::new(r);
    let shared = w.number(7);
    let left = w.bind("left", &shared);
    let right = w.bind("right", &shared);
    w.env
        .declare(&w.home, "missing", TargetKind::Region, None)
        .unwrap();
    let mut runs = Vec::new();
    let bus = r.require::<Arc<dyn Events>>();
    for (path, code) in [
        (
            "untaken",
            "mov r8,1\ncmp r8,r8\nje finish\nmov [left+0],r8\nfinish:",
        ),
        ("wait-before-store", "mov r8,[missing+0]\nmov [left+0],r8"),
        (
            "write-through-alias",
            "mov r8,42\nmov [left+0],r8\nmov r9,[right+0]",
        ),
    ] {
        let env = w.env.fork(&w.home, ForkMode::TrialCopyOnWrite).unwrap();
        let Target::Region(region) = w.env.resolve(&env, left).unwrap().target else {
            panic!("trial target")
        };
        let (_, program) = w.compile(&env, code);
        let audit = super::super::agent_scenes::random(r, "observer");
        subscribe(
            r,
            &audit,
            Some("object.updated"),
            ObjectScope::Source(region.object.clone()),
            Vec::new(),
            None,
        );
        let before = w.objects.read(&region.object, None).unwrap();
        assert!(!before.data.references.is_empty());
        let a = w.run(&program, &env, None);
        if path == "wait-before-store" {
            assert!(matches!(
                a.state,
                State::Waiting(WaitCondition::Binding { .. })
            ));
            w.acts.cancel(&a.id).unwrap();
        } else {
            assert!(matches!(a.state, State::Ended(EndState::Completed(_))));
        }
        let after = w.objects.read(&region.object, None).unwrap();
        let changes = bus.drain(&audit, Delivery::Inbox, usize::MAX).len();
        runs.push(json!({
            "path": path,
            "before": before.revision.version,
            "after": after.revision.version,
            "changes": changes,
            "trial_private": after.data.references.is_empty(),
            "alias_reads": [w.read(&env, left), w.read(&env, right)],
        }));
    }
    report(r, "review-13", json!({"runs":runs}));
}
