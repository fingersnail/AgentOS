use super::*;
use agent_organizer::{Organization, Policy};
use alloc::{string::ToString, vec};
use iface_context::{Contexts, Part, SegmentKind};
use iface_event::{Event, Events, SemanticBatch, TIMER_EXPIRED};
use iface_kernel::Value;
use iface_object::ObjectStore;
use iface_system_agent::SystemServices;

fn event(kind: &str, source: &ObjectId, n: u128, content: Value) -> Event {
    Event {
        id: object("event", n),
        kind: kind.into(),
        source: source.clone(),
        related: vec![],
        time_ns: 0,
        cause: None,
        attributes: vec![],
        content,
    }
}

pub fn matcher(r: &Registry) {
    let mut samples = Samples::new(r);
    let source = object("context", 1);
    let list = serde_json::json!([null, true, 7, "引号\"和换行\n"]);
    let tag = serde_json::json!(samples.nonce);
    let inputs = [
        format!(r#"{{"list":{list},"tag":{tag}}}"#),
        format!(r#"{{"tag":{tag},"list":{list}}}"#),
        "界".repeat(22_000),
    ];
    let expected = serde_json::json!({"list": list, "tag": tag});
    let input_bytes = inputs[2].len();
    let batches = inputs.map(|s| SemanticBatch {
        event: Arc::new(event(
            "matcher.check",
            &source,
            1,
            Value::Bytes(s.into_bytes()),
        )),
        indexed: 0,
        candidates: vec![],
    });
    let mut witness = None;
    for _ in 0..samples.count {
        let [first, second, bounded] = batches.each_ref().map(|batch| {
            let rendered = agent_matcher::prompt(batch).unwrap();
            let mut value: serde_json::Value = serde_json::from_str(&rendered).unwrap();
            value["content"].take()
        });
        let (a, b, prefix) = (first.to_string(), second.to_string(), bounded.to_string());
        let truncated = bounded
            .as_str()
            .is_some_and(|s| !s.is_empty() && s.len() < input_bytes);
        samples.push([
            u64::from(first != expected || second != expected),
            u64::from(a != b),
            u64::from(prefix.len() > agent_matcher::VALUE_LIMIT),
            u64::from(truncated),
        ]);
        witness.get_or_insert_with(|| {
            serde_json::json!({"first":a, "second":b, "bounded":prefix,
                     "limit_bytes": agent_matcher::VALUE_LIMIT, "input_bytes":input_bytes})
        });
    }
    r.require::<Arc<dyn SerialDevice>>()
        .write(
            format!(
                "m8 witness {} m8-matcher {}\n",
                samples.nonce,
                witness.unwrap()
            )
            .as_bytes(),
        )
        .unwrap();
    samples.finish("m8-matcher");
}

pub fn organizer(r: &Registry) {
    let mut samples = Samples::new(r);
    let ctx = r.require::<Arc<dyn Contexts>>();
    let service = r.require::<Arc<Organization>>();
    let store = r.require::<Arc<dyn ObjectStore>>();
    let host = &r.require::<SystemServices>().host;
    let bus = r.require::<Arc<dyn Events>>();
    let id = ctx.create(SegmentKind::Model).unwrap();
    for line in [
        "Record the first set of observations.",
        "Record the second set of observations.",
    ] {
        ctx.append(&id, Part::Text(line.into())).unwrap();
        ctx.seal(&id, SegmentKind::Model).unwrap();
    }
    service
        .watch(
            &id,
            Policy {
                segments: usize::MAX,
                bytes: usize::MAX,
                cached_prefix: 0,
                period_ns: u64::MAX,
            },
        )
        .unwrap();
    let review = |n| {
        let before = service.watch_progress(&id).unwrap();
        bus.publish(event(TIMER_EXPIRED, &id, n, Value::Unit))
            .unwrap();
        loop {
            host.tick();
            let after = service.watch_progress(&id).unwrap();
            if after.0 > before.0 {
                return after.1 - before.1;
            }
        }
    };
    assert_eq!(review(1), 1);
    assert!(ctx.snapshot(&id).unwrap().segments.len() < 3);
    let version = store.latest_version(&id).unwrap();
    for i in 0..samples.count {
        let calls = review(i as u128 + 2);
        samples.push([
            u64::from(store.latest_version(&id).unwrap() == version),
            calls,
        ]);
    }
    samples.finish("m8-organizer");
}
