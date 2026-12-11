use super::member;
use agent_assembly::Registry;
use agent_base::machine::print;
use alloc::{format, string::String, sync::Arc, vec, vec::Vec};
use iface_activity::Activities;
use iface_context::{ContextView, Contexts, OpenSegment, Part, Segment, SegmentKind};
use iface_harness::HarnessHost;
use iface_kernel::{CallContext, Value};
use iface_model::{ModelControl, ModelIo, Request};
use iface_object::ObjectId;
use iface_platform::{BootFiles, Clock};

fn caller(r: &Registry) -> CallContext {
    let _claims = crate::manual_fixture(r);
    let agent = member(r, "test.model-wire");
    let host = r.require::<Arc<dyn HarnessHost>>();
    host.send(&agent, &agent, None, Value::Unit).unwrap();
    host.wake_one().unwrap().unwrap();
    let activity = r.require::<Arc<dyn Activities>>().next(0).unwrap();
    assert_eq!(activity.start.agent, agent);
    CallContext {
        agent,
        activity: activity.id,
    }
}

fn response(outcome: iface_model::Outcome) -> String {
    let mut text = String::new();
    let mut finished = 0;
    for chunk in outcome.unwrap() {
        match chunk {
            iface_model::Chunk::Text(value) if finished == 0 => text.push_str(&value),
            iface_model::Chunk::Finished(_) => finished += 1,
            _ => panic!("unexpected response chunk"),
        }
    }
    assert_eq!(finished, 1);
    text
}

fn result(r: &Registry, owner: &CallContext, id: &ObjectId) -> String {
    let io = r.require::<Arc<dyn ModelIo>>();
    let control = r.require::<Arc<dyn ModelControl>>();
    loop {
        if let Some(outcome) = io.take_result(owner, id) {
            return response(outcome);
        }
        if !control.poll().unwrap() {
            agent_base::carriers::yield_now();
        }
    }
}

pub fn history(r: &Registry) {
    let owner = caller(r);
    let contexts = r.require::<Arc<dyn Contexts>>();
    let io = r.require::<Arc<dyn ModelIo>>();
    let chat = contexts.create(SegmentKind::User).unwrap();
    for turn in 0..4 {
        contexts
            .append(&chat, Part::Text(format!("turn {turn}")))
            .unwrap();
        let hash = contexts.seal(&chat, SegmentKind::Model).unwrap();
        if turn == 0 {
            let hex: String = hash.0.iter().map(|n| format!("{n:02x}")).collect();
            print(format_args!("first seal {hex}\n"));
        }
        let order: Vec<_> = (0..=2 * turn).collect();
        let id = io
            .submit(Request {
                caller: owner.clone(),
                context: contexts.view(&chat, &order).unwrap(),
                model: "mock".into(),
                parameters: vec![],
                tools: vec![],
            })
            .unwrap();
        assert_eq!(result(r, &owner, &id), format!("answer {turn}"));
        contexts.seal(&chat, SegmentKind::User).unwrap();
    }
    print(format_args!("test-model-history: ok\n"));
}

fn request(contexts: &dyn Contexts, owner: &CallContext, prompt: String) -> Request {
    Request {
        caller: owner.clone(),
        context: ContextView {
            context: contexts.create(SegmentKind::Model).unwrap(),
            segments: vec![Segment::Open(OpenSegment {
                kind: SegmentKind::User,
                parts: vec![Part::Text(prompt)],
            })],
        },
        model: "mock".into(),
        parameters: vec![],
        tools: vec![],
    }
}

pub fn large(r: &Registry) {
    let size: usize = core::str::from_utf8(
        r.require::<Arc<dyn BootFiles>>()
            .get("prompt-size")
            .unwrap(),
    )
    .unwrap()
    .parse()
    .unwrap();
    assert!((510 * 1024..512 * 1024).contains(&size));
    let prompt = (0..size)
        .map(|i| char::from(b'a' + (i % 26) as u8))
        .collect();
    let owner = caller(r);
    let req = request(r.require::<Arc<dyn Contexts>>().as_ref(), &owner, prompt);
    let io = r.require::<Arc<dyn ModelIo>>();
    let clock = r.require::<Arc<dyn Clock>>();
    let start = clock.now_ns();
    let id = io.submit(req).unwrap();
    assert_eq!(result(r, &owner, &id), "received");
    print(format_args!(
        "large ns {}\ntest-model-large: ok\n",
        clock.now_ns() - start
    ));
}

pub fn streams(r: &Registry) {
    const N: usize = 128;
    let owner = caller(r);
    let contexts = r.require::<Arc<dyn Contexts>>();
    let io = r.require::<Arc<dyn ModelIo>>();
    let clock = r.require::<Arc<dyn Clock>>();
    let control = r.require::<Arc<dyn ModelControl>>();
    let mut pending = Vec::new();
    for i in 0..N {
        let req = request(contexts.as_ref(), &owner, format!("stream {i}"));
        let start = clock.now_ns();
        let id = io.submit(req).unwrap();
        pending.push((i, id, start, clock.now_ns() - start));
    }
    let mut rows = Vec::with_capacity(N);
    let mut poll_ns = 0;
    while !pending.is_empty() {
        let before = clock.now_ns();
        let progress = control.poll().unwrap();
        poll_ns += clock.now_ns() - before;
        pending.retain_mut(|(i, id, start, caller_ns)| {
            let before = clock.now_ns();
            let outcome = io.take_result(&owner, id);
            let now = clock.now_ns();
            *caller_ns += now - before;
            if let Some(outcome) = outcome {
                assert_eq!(response(outcome), format!("reply {i}"));
                rows.push((*i, *caller_ns, now - *start));
                false
            } else {
                true
            }
        });
        if !progress {
            agent_base::carriers::yield_now();
        }
    }
    for (i, caller_ns, elapsed_ns) in rows {
        print(format_args!("stream {i} {caller_ns} {elapsed_ns}\n"));
    }
    print(format_args!(
        "shared poll ns {poll_ns}\ntest-model-streams: ok\n"
    ));
}

pub(super) fn delta(r: &Registry) {
    use agent_base::sha256::{Digest, Sha256};
    let owner = caller(r);
    let contexts = r.require::<Arc<dyn Contexts>>();
    let io = r.require::<Arc<dyn ModelIo>>();
    let control = r.require::<Arc<dyn ModelControl>>();
    let id = io.submit(request(contexts.as_ref(), &owner, "d53 delta".into())).unwrap();
    let chunks = loop {
        if let Some(result) = io.take_result(&owner, &id) { break result.unwrap(); }
        if !control.poll().unwrap() { agent_base::carriers::yield_now(); }
    };
    let mut digest = Sha256::new();
    let mut concatenated = String::new();
    let mut finished = false;
    for chunk in chunks {
        assert!(!finished);
        match chunk {
            iface_model::Chunk::Text(s) => {
                digest.update(b"T");
                digest.update((s.len() as u64).to_le_bytes());
                digest.update(s.as_bytes());
                concatenated.push_str(&s);
            }
            iface_model::Chunk::Finished(u) => {
                digest.update(b"F");
                for n in [u.input_tokens, u.cached_input_tokens, u.output_tokens] {
                    digest.update(n.to_le_bytes());
                }
                finished = true;
            }
            _ => panic!("unexpected model delta"),
        }
    }
    assert!(finished);
    assert_eq!(concatenated, "first 中 done");
    let hex: String = digest.finalize().iter().map(|v| format!("{v:02x}")).collect();
    print(format_args!("d53 delta {hex}\n"));
}
