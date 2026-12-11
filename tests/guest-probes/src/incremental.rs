use super::member;
use agent_assembly::Registry;
use agent_base::machine::print;
use alloc::{format, string::String, sync::Arc, vec, vec::Vec};
use iface_context::{Contexts, Part, SegmentKind};
use iface_display::{
    ConversationOutputs, ConversationRecords, Conversations, Handoff, ProjectionKind, TextOutput,
    VersionedProjection,
};
use iface_object::{ObjectId, ObjectStore, ObjectVersion};
use iface_platform::{BootFiles, Clock};
use serde::Deserialize;
use iface_display::gateway::Update;
use webgw::records::WebRecords;

fn count(r: &Registry) -> usize {
    let value = core::str::from_utf8(r.require::<Arc<dyn BootFiles>>().get("row-count").unwrap())
        .unwrap()
        .parse()
        .unwrap();
    assert!((3..=1000).contains(&value));
    value
}

// Independent reader for the published AOSCHAT1 revision format. A version
// pins its output revision even when the same output object changes later.
#[derive(Deserialize)]
enum Row {
    Empty,
    Original((ObjectId, u64), String),
    Handoff((ObjectId, ObjectId, ObjectId)),
    Output((ObjectId, ObjectId, ObjectId), Kind, (ObjectId, u64)),
}
#[derive(Deserialize)]
enum Kind {
    Progress,
    Reply,
}

pub fn gateway(r: &Registry) {
    gateway_rows(r, count(r));
}

pub(super) fn gateway_rows(r: &Registry, rows: usize) {
    let records = r.require::<Arc<WebRecords>>();
    let contexts = r.require::<Arc<dyn Contexts>>();
    let store = r.require::<Arc<dyn ObjectStore>>();
    let clock = r.require::<Arc<dyn Clock>>();
    let chat = records.create_conversation().unwrap();
    let owner = member(r, "test.gateway");
    let mut handoff = None;
    let mut output = None;
    let mut timings = Vec::with_capacity(rows);
    for i in 0..rows {
        let begin = clock.now_ns();
        match i % 3 {
            0 => {
                let message = records.message(&chat, &format!("original {i}")).unwrap();
                let input = contexts.create(SegmentKind::Reference).unwrap();
                contexts
                    .append(&input, Part::Object(message.clone()))
                    .unwrap();
                handoff = Some(Handoff {
                    message,
                    recipient: owner.clone(),
                    input,
                });
            }
            1 => records.handoff(handoff.clone().unwrap()).unwrap(),
            _ => {
                let revision = records
                    .write_output(
                        output.as_ref(),
                        TextOutput {
                            text: format!("answer {i}"),
                            displays: vec![],
                        },
                    )
                    .unwrap();
                records
                    .project_version(VersionedProjection {
                        handoff: handoff.clone().unwrap(),
                        kind: ProjectionKind::Reply,
                        content: revision.clone(),
                    })
                    .unwrap();
                output = Some(revision);
            }
        }
        timings.push(clock.now_ns() - begin);
    }
    let actual = records.snapshot(&chat).unwrap();
    let mut replay = Vec::new();
    let mut bound = None;
    let head = store.latest_version(&chat).unwrap();
    assert_eq!(head, rows as u64 + 1);
    for version in 1..=head {
        let record = store.read(&chat, Some(version)).unwrap();
        let bytes = record.data.bytes.strip_prefix(b"AOSCHAT1").unwrap();
        match postcard::from_bytes::<Row>(bytes).unwrap() {
            Row::Empty => assert_eq!(version, 1),
            Row::Original((message, _), text) => {
                assert_eq!(text, format!("original {}", version - 2));
                replay.push(Update::Original { message, text });
            }
            Row::Handoff(link) => {
                bound = Some(link);
            }
            Row::Output(link, kind, (id, version)) => {
                assert_eq!(bound.as_ref(), Some(&link));
                let revision = ObjectVersion { id, version };
                let out = records.read_output(&revision).unwrap();
                let kind = match kind {
                    Kind::Progress => ProjectionKind::Progress,
                    Kind::Reply => ProjectionKind::Reply,
                };
                replay.push(Update::Projection {
                    message: link.0,
                    kind,
                    output: revision,
                    text: out.text,
                    displays: out.displays,
                });
            }
        }
    }
    replay.extend([Update::Current { display: None }, Update::Ready]);
    assert_eq!(actual.len(), replay.len());
    for (i, (a, b)) in actual.iter().zip(&replay).enumerate() {
        assert_eq!(
            serde_json::to_vec(a).unwrap(),
            serde_json::to_vec(b).unwrap(),
            "browser update {i}"
        );
    }
    print(format_args!(
        "gateway ns {timings:?}\ntest-gateway-replay: ok\n"
    ));
}

pub fn context(r: &Registry) {
    let contexts = r.require::<Arc<dyn Contexts>>();
    let clock = r.require::<Arc<dyn Clock>>();
    let parts = count(r);
    let split = contexts.create(SegmentKind::User).unwrap();
    let whole = contexts.create(SegmentKind::User).unwrap();
    let mut joined = String::new();
    let mut timings = Vec::with_capacity(parts);
    for i in 0..parts {
        let text = format!("片段 {i}\n");
        joined.push_str(&text);
        let begin = clock.now_ns();
        contexts.append(&split, Part::Text(text)).unwrap();
        timings.push(clock.now_ns() - begin);
    }
    contexts.append(&whole, Part::Text(joined.clone())).unwrap();
    for id in [split, whole] {
        let hash = contexts.seal(&id, SegmentKind::Model).unwrap();
        let body = contexts.resolve(hash).unwrap();
        assert_eq!(body.kind, SegmentKind::User);
        let mut content = String::new();
        for part in body.parts {
            let Part::Text(text) = part else {
                panic!("unexpected non-text part");
            };
            content.push_str(&text);
        }
        assert_eq!(content, joined);
    }
    print(format_args!(
        "context append ns {timings:?}\ntest-context-append: ok\n"
    ));
}
