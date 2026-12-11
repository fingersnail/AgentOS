use super::*;
use iface_event::{Attribute, Delivery, Filter, ObjectScope, Subscription};

pub(super) fn subscribe(
    r: &Registry,
    owner: &ObjectId,
    kind: Option<&str>,
    scope: ObjectScope,
    attrs: Vec<Attribute>,
    semantic: Option<&str>,
) -> ObjectId {
    let id = super::super::agent_scenes::random(r, "subscription");
    r.require::<Arc<dyn Events>>()
        .subscribe(Subscription {
            id: id.clone(),
            owner: owner.clone(),
            delivery: Delivery::Inbox,
            coalesce: false,
            filter: Filter {
                kind: kind.map(Into::into),
                scope,
                attributes: attrs,
                semantic: semantic.map(Into::into),
            },
        })
        .unwrap();
    id
}

struct DeleteAgent;
impl Harness for DeleteAgent {
    fn step(&self, input: Input) -> Result<Step, String> {
        let [event] = input.events.as_slice() else {
            return Err("one deletion request expected".into());
        };
        Ok(Step {
            calls: alloc::vec![iface_kernel::Call {
                name: iface_kernel::AGENT_DELETE.into(),
                arguments: alloc::vec![event.content.clone()],
            }],
            continuation: Continuation::Finished,
        })
    }
}

pub(crate) fn lifecycle(r: &Registry) {
    let _claims = crate::scenarios::ManualClaims::new(r);
    let events = r.require::<Arc<dyn Events>>();
    let objects = r.require::<Arc<dyn Objects>>();
    let system = &r.require::<SystemServices>().host;
    let controller = system.mount("review.subscription.controller", Arc::new(DeleteAgent)).unwrap();
    let audit = super::super::agent_scenes::random(r, "observer");
    subscribe(
        r,
        &audit,
        None,
        ObjectScope::Any,
        alloc::vec![Attribute {
            name: "object_type".into(),
            value: Value::Text("subscription".into())
        }],
        None,
    );
    let mut changes = Vec::new();
    for path in ["events", "objects", "agent-default"] {
        let (owner, sub) = if path == "agent-default" {
            let owner = system.mount("review.subscription.agent", Arc::new(Done)).unwrap();
            let slots = events.subscriptions(&owner);
            let [slot] = slots.as_slice() else {
                panic!("one default subscription")
            };
            (owner, slot.id.clone())
        } else {
            let owner = super::super::agent_scenes::random(r, "observer");
            let sub = Subscription::messages_to(
                super::super::agent_scenes::random(r, "subscription"),
                owner.clone(),
            );
            let id = if path == "events" {
                events.subscribe(sub.clone()).unwrap();
                sub.id
            } else {
                objects
                    .create(
                        "subscription",
                        agent_os_event::persistent::encode(&sub).unwrap(),
                    )
                    .unwrap()
                    .id
            };
            (owner, id)
        };
        for stage in ["created", "deleted"] {
            if stage == "deleted" {
                match path {
                    "events" => events.unsubscribe(&sub).unwrap(),
                    "objects" => objects.delete(&sub).unwrap(),
                    _ => {
                        let host = r.require::<Arc<dyn HarnessHost>>();
                        let activities = r.require::<Arc<dyn Activities>>();
                        host.send(&controller, &controller, None, Value::Object(owner.clone())).unwrap();
                        let id = host.wake_one().unwrap().unwrap();
                        let running = activities.next(0).unwrap();
                        assert_eq!(running.id, id);
                        activities.execute(&running).unwrap();
                    }
                }
            }
            let rows: Vec<_> = events
                .drain(&audit, Delivery::Inbox, usize::MAX)
                .into_iter()
                .filter(|e| e.source == sub)
                .collect();
            let [row] = rows.as_slice() else {
                panic!("one lifecycle notification")
            };
            assert_eq!(row.kind, format!("object.{stage}"));
            let id = super::super::agent_scenes::random(r, "event");
            events
                .publish(Event {
                    id: id.clone(),
                    kind: iface_event::MESSAGE_KIND.into(),
                    source: audit.clone(),
                    related: alloc::vec![owner.clone()],
                    time_ns: 0,
                    cause: None,
                    attributes: Vec::new(),
                    content: Value::Unit,
                })
                .unwrap();
            let hits = events
                .drain(&owner, Delivery::Wake, usize::MAX)
                .into_iter()
                .filter(|e| e.id == id)
                .count();
            changes.push(json!({
                "path": path,
                "operation": stage,
                "subscription": row.source.to_string(),
                "index_hits": hits,
            }));
        }
    }
    report(r, "review-05", json!({"changes":changes}));
}
