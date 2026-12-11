use super::{LANES, member, parallel, rendezvous};
use agent_assembly::Registry;
use agent_base::machine::print;
use alloc::{format, string::String, sync::Arc, vec, vec::Vec};
use core::sync::atomic::AtomicUsize;
use iface_activity::{Activities, State, WaitCondition};
use iface_environment::{Environments, Region, Target, TargetKind};
use iface_object::{ContentHash, ObjectData, Objects};
use iface_stream::{Edit, Exit, ProgramStreams, Target as EdgeTarget};
use stream::{InstalledStreamRuntime as Streams, Progress};

pub fn deleted(r: &Registry) {
    let _claims = crate::manual_fixture(r);
    let env = r.require::<Arc<dyn Environments>>();
    let streams = r.require::<Arc<Streams>>();
    let batch = streams.open_submission_batch().unwrap();
    let acts = r.require::<Arc<dyn Activities>>();
    let objects = r.require::<Arc<dyn Objects>>();
    let e = env.create().unwrap();
    let first = streams
        .submit_scoped(
            &batch,
            ".entry e\n.exit out\ne:\nmov r11,7\nadd r8,r11\nexit out",
            &e,
        )
        .unwrap();
    let next = streams
        .submit_scoped(&batch, ".entry e\ne:\nmov r9,[input+0]\nadd r8,r9\nret", &e)
        .unwrap();
    let slot = env
        .find(&e, "input")
        .expect("submission must register the open input slot");
    assert_eq!(
        env.resolve(&e, slot).unwrap().target,
        Target::Open(TargetKind::Region)
    );
    let bind = |value: u64| {
        let object = objects
            .create(
                "environment-region",
                ObjectData {
                    bytes: value.to_le_bytes().to_vec(),
                    references: vec![],
                },
            )
            .unwrap()
            .id;
        env.bind(
            &e,
            slot,
            Target::Region(Region {
                object: object.clone(),
                offset: 0,
                length: 8,
            }),
        )
        .unwrap();
        env.boundary(&e).unwrap();
        object
    };
    let old = bind(11);
    let flow = streams.create(first.hash, &e).unwrap();
    streams
        .edit(
            &flow,
            Edit::Append {
                edge: Exit {
                    fragment: first.hash,
                    number: 0,
                },
                fragment: next.hash,
            },
        )
        .unwrap();
    let activity = streams
        .start(&flow, &e, &member(r, "test-delete"), None)
        .unwrap();
    assert_eq!(acts.next(0).unwrap().id, activity);
    objects.delete(&old).unwrap();
    assert!(matches!(
        streams.drive(&activity).unwrap(),
        Progress::Waiting
    ));
    assert_eq!(
        acts.get(&activity).unwrap().state,
        State::Waiting(WaitCondition::Binding {
            environment: e.clone(),
            name: "input".into(),
        })
    );
    assert_eq!(
        env.resolve(&e, slot).unwrap().target,
        Target::Open(TargetKind::Region)
    );
    bind(35);
    assert_eq!(env.find(&e, "input").unwrap(), slot);
    assert_eq!(acts.next(0).unwrap().id, activity);
    assert!(matches!(streams.drive(&activity).unwrap(), Progress::Ended));
    assert_eq!(streams.read_frame(&activity).unwrap().registers[0], 42);
    print(format_args!(
        "delete boundary slot={slot} prefix=7 resumed=42\n"
    ));
}

pub fn graph(r: &Registry) {
    let _claims = crate::manual_fixture(r);
    let streams = r.require::<Arc<Streams>>();
    let batch = streams.open_submission_batch().unwrap();
    let acts = r.require::<Arc<dyn Activities>>();
    let env = r.require::<Arc<dyn Environments>>().create().unwrap();
    let owner = member(r, "test-graph-writer");
    let mut root = String::from(".entry e\n");
    for n in 0..LANES {
        root.push_str(&format!(".exit edge{n}\n"));
    }
    root.push_str("e:\n");
    for lane in 1..LANES {
        root.push_str(&format!("mov r11,{lane}\ncmp r8,r11\nje pick{lane}\n"));
    }
    root.push_str("exit edge0\n");
    for lane in 1..LANES {
        root.push_str(&format!("pick{lane}:\nexit edge{lane}\n"));
    }
    let entry = streams.submit_scoped(&batch, &root, &env).unwrap().hash;
    let targets: Vec<[ContentHash; 2]> = (0..LANES)
        .map(|n| {
            [n + 1, n + 17].map(|v| {
                streams
                    .submit_scoped(&batch, &format!(".entry e\ne:\nmov r8,{v}\nret"), &env)
                    .unwrap()
                    .hash
            })
        })
        .collect();
    let flows: Vec<_> = (0..=LANES)
        .map(|_| streams.create(entry, &env).unwrap())
        .collect();
    assert_eq!(flows.len(), LANES + 1);
    for flow in &flows[2..] {
        streams
            .edit(
                flow,
                Edit::Disconnect {
                    edge: Exit {
                        fragment: entry,
                        number: 0,
                    },
                    end: true,
                },
            )
            .unwrap();
    }
    for stage in 0..3 {
        {
            let (streams, flows, targets) = (streams.clone(), flows.clone(), targets.clone());
            let arrivals = AtomicUsize::new(0);
            parallel(r, move |lane| {
                let edge = Exit {
                    fragment: entry,
                    number: lane as u32,
                };
                for (round, index) in [0, lane + 1].into_iter().enumerate() {
                    rendezvous(&arrivals, (round + 1) * LANES);
                    let edit = match stage {
                        0 => Edit::Append {
                            edge,
                            fragment: targets[lane][0],
                        },
                        1 => Edit::Replace {
                            edge,
                            fragment: targets[lane][1],
                        },
                        _ => Edit::Redirect {
                            edge,
                            target: targets[lane][0],
                        },
                    };
                    streams.edit(&flows[index], edit).unwrap();
                }
            });
        }
        for (index, flow) in flows.iter().enumerate() {
            // Starting and crossing the entry boundary publishes all admitted edits.
            let job = streams.start(flow, &env, &owner, None).unwrap();
            assert_eq!(acts.next(0).unwrap().id, job);
            let progress = streams.drive(&job).unwrap();
            assert!(matches!(progress, Progress::Waiting | Progress::Ended));
            for (lane, pair) in targets.iter().enumerate() {
                if index == 0 || index == lane + 1 {
                    assert_eq!(
                        streams
                            .target(
                                flow,
                                Exit {
                                    fragment: entry,
                                    number: lane as u32
                                }
                            )
                            .unwrap(),
                        EdgeTarget::Fragment(pair[usize::from(stage == 1)])
                    );
                }
            }
        }
        print(format_args!("graph stage {stage} shared=8 private=8\n"));
    }
    for flow in flows {
        print(format_args!("graph receipt {flow}\n"));
    }
}
