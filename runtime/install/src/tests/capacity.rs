use super::*;
use iface_event::capacity::WaitTargets;
use iface_harness::{Continuation, Harness, Input, Step};
use iface_kernel::Call;

struct Exchange {
    messages: u64,
    received: Mutex<Vec<u64>>,
}

impl Harness for Exchange {
    fn step(&self, input: Input) -> Result<Step, String> {
        let [event] = input.events.as_slice() else {
            panic!("expected a single wake");
        };
        let calls = match &event.content {
            Value::Object(target) => (0..self.messages)
                .map(|n| Call {
                    name: iface_kernel::AGENT_SEND.into(),
                    arguments: alloc::vec![Value::Object(target.clone()), Value::U64(1000 + n)],
                })
                .collect(),
            Value::U64(n) => {
                self.received.lock().unwrap().push(*n);
                Vec::new()
            }
            _ => panic!("unexpected message"),
        };
        Ok(Step {
            calls,
            continuation: Continuation::Finished,
        })
    }
}

#[test]
fn reciprocal_sends_complete_through_the_installed_harness_and_environment() {
    for messages in [1u64, 100] {
        let mut registry = boot(&Arc::new(Host::default()), None);
        agent_env::install(&mut registry);
        let acts = registry.require::<Arc<dyn Activities>>();
        acts.set_manual_claims(true);
        let rt = registry.require::<Arc<Runtime>>();
        let events = registry.require::<Arc<dyn Events>>();
        let mount = |name| {
            let h = Arc::new(Exchange {
                messages,
                received: Mutex::default(),
            });
            (system::mount(&registry, name, h.clone()).unwrap(), h)
        };
        let (a, ha) = mount("exchange-a");
        let (b, hb) = mount("exchange-b");
        for (owner, peer) in [(&a, &b), (&b, &a)] {
            rt.send(owner, owner, None, Value::Object(peer.clone()))
                .unwrap();
            let active = rt.wake_one().unwrap().unwrap();
            assert_eq!(rt.busy_root(owner), Some(active));
        }
        // Fill the installed 32-credit mailbox after both first roots have
        // claimed their input. Only a later root can remove the filler.
        for owner in [&a, &b] {
            for n in 0..32 {
                rt.send(owner, owner, None, Value::U64(n)).unwrap();
            }
        }
        for _ in 0..messages + 4 {
            let Some(turn) = acts.next_shared(0) else {
                break;
            };
            rt.run_claimed(&turn).unwrap();
        }
        let counts = events.capacity_cycle_counts();
        assert_eq!(counts.admitted_publications, messages);
        assert_eq!(counts.max_excess.len(), 1);
        assert_eq!(
            counts.max_excess.values().next(),
            Some(&(messages as usize))
        );
        assert_ne!(rt.busy_root(&a).is_some(), rt.busy_root(&b).is_some());
        // Drain through the regular one-root dispatcher. The parked sender
        // resumes on its original env receipt and finishes its remaining sends.
        let expected: Vec<_> = (0..32).chain(1000..1000 + messages).collect();
        for _ in 0..8 * (32 + messages) {
            rt.wake_one().unwrap();
            if let Some(turn) = acts.next_shared(0) {
                rt.run_claimed(&turn).unwrap();
            }
            if [&ha, &hb]
                .iter()
                .all(|h| h.received.lock().unwrap().len() == expected.len())
            {
                break;
            }
        }
        for (owner, h) in [(&a, &ha), (&b, &hb)] {
            assert_eq!(h.received.lock().unwrap().as_slice(), expected.as_slice());
            assert_eq!(rt.busy_root(owner), None);
        }
        assert!(rt.wake_one().unwrap().is_none());
        assert_eq!(
            events.capacity_cycle_counts().admitted_publications,
            messages
        );
        assert_eq!(events.delivery_counts().dropped, 0);
    }
}

#[derive(Default)]
struct JoinPublisher {
    child: Mutex<Option<ObjectId>>,
    destination: Mutex<Option<ObjectId>>,
}

impl Harness for JoinPublisher {
    fn step(&self, input: Input) -> Result<Step, String> {
        let child = self.child.lock().unwrap().clone().unwrap();
        if input.caller.activity == child {
            let destination = self.destination.lock().unwrap().clone().unwrap();
            Ok(Step {
                calls: alloc::vec![Call {
                    name: iface_kernel::AGENT_SEND.into(),
                    arguments: alloc::vec![Value::Object(destination), Value::U64(32)],
                }],
                continuation: Continuation::Finished,
            })
        } else if input.events.is_empty() {
            assert!(input.results.iter().any(
                |r| matches!(r, iface_harness::Reply::Child { activity, .. } if activity == &child)
            ));
            Ok(Step {
                calls: Vec::new(),
                continuation: Continuation::Finished,
            })
        } else {
            Ok(Step {
                calls: Vec::new(),
                continuation: Continuation::Wait(iface_activity::WaitCondition::Activity(child)),
            })
        }
    }
}

#[test]
fn installed_join_rechecks_only_the_childs_capacity_dependency() {
    use iface_activity::{EndState, State, WaitCondition};
    for (full, own_mailbox) in [(true, true), (true, false), (false, true)] {
        let mut registry = boot(&Arc::new(Host::default()), None);
        agent_env::install(&mut registry);
        let acts = registry.require::<Arc<dyn Activities>>();
        acts.set_manual_claims(true);
        let rt = registry.require::<Arc<Runtime>>();
        let events = registry.require::<Arc<dyn Events>>();
        let program = Arc::new(JoinPublisher::default());
        let owner = system::mount(&registry, "late-join", program.clone()).unwrap();
        let destination = if own_mailbox {
            owner.clone()
        } else {
            system::mount(&registry, "other-mailbox", Arc::new(Finish)).unwrap()
        };
        *program.destination.lock().unwrap() = Some(destination.clone());
        rt.send(&owner, &owner, None, Value::Unit).unwrap();
        let parent = rt.wake_one().unwrap().unwrap();
        let parent_turn = acts.next_shared(0).unwrap();
        assert_eq!(parent_turn.id, parent);
        let spec = rt.description(&owner).unwrap();
        let child = registry
            .require::<Arc<dyn Programs>>()
            .run(
                &iface_kernel::CallContext {
                    agent: owner.clone(),
                    activity: parent.clone(),
                },
                &spec.program,
                &spec.environment,
                None,
            )
            .unwrap();
        *program.child.lock().unwrap() = Some(child.clone());
        let child_turn = acts.next_shared(1).unwrap();
        assert_eq!(child_turn.id, child);
        let ends = [&parent, &child].map(|id| acts.watch_reclamation(id).unwrap().unwrap());
        if full {
            for n in 0..32 {
                rt.send(&owner, &destination, None, Value::U64(n)).unwrap();
            }
            rt.run_claimed(&child_turn).unwrap();
            assert!(matches!(
                acts.get(&child).unwrap().state,
                State::Waiting(WaitCondition::InterfaceReply(_))
            ));
        }
        rt.run_claimed(&parent_turn).unwrap();
        assert_eq!(
            acts.get(&parent).unwrap().state,
            State::Waiting(WaitCondition::Activity(child.clone()))
        );
        let expected = u64::from(full && own_mailbox);
        assert_eq!(
            events.capacity_cycle_counts().admitted_publications,
            expected
        );
        let mut received = Vec::new();
        if full && !own_mailbox {
            assert!(acts.next_shared(1).is_none());
            received.extend(events.drain(&destination, iface_event::Delivery::Wake, 1));
        }
        if full {
            let resumed = acts.next_shared(1).unwrap();
            assert_eq!(resumed.id, child);
            rt.run_claimed(&resumed).unwrap();
        } else {
            rt.run_claimed(&child_turn).unwrap();
        }
        let resumed = acts.next_shared(0).unwrap();
        assert_eq!(resumed.id, parent);
        rt.run_claimed(&resumed).unwrap();
        for end in ends {
            assert_eq!(end.result.terminal(), Some(EndState::Completed(None)));
        }
        received.extend(events.drain(&destination, iface_event::Delivery::Wake, usize::MAX));
        let first = if full { 0 } else { 32 };
        assert_eq!(
            received.into_iter().map(|e| e.content).collect::<Vec<_>>(),
            (first..=32).map(Value::U64).collect::<Vec<_>>()
        );
        assert_eq!(
            events.capacity_cycle_counts().admitted_publications,
            expected
        );
    }
}
