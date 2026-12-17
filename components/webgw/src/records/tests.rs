use super::*;
#[path = "../../dev/host.rs"]
mod host;
mod retention;
use alloc::{sync::Arc, vec};
use host::System;
use iface_context::{Part, SegmentKind};
use iface_display::*;
use iface_environment::{Implementor, Interface, Signature, Target, TargetKind, ValueType};
use iface_event::{Delivery, Subscription};
use iface_kernel::{Call, CallContext, CallError, CallOutcome, KernelInterface, Value};
use std::{
    sync::{Barrier, Mutex},
    thread,
};

#[derive(Default)]
struct Kernel(Mutex<Vec<(CallContext, Call)>>);
impl KernelInterface for Kernel {
    fn invoke(&self, caller: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
        self.0.lock().unwrap().push((caller.clone(), call.clone()));
        Ok(CallOutcome::Returned(vec![Value::Text(call.name)]))
    }
}
fn id(kind: &str, n: u128) -> ObjectId {
    ObjectId {
        kind: kind.into(),
        random: n,
    }
}
fn setup() -> System {
    System::mount(Arc::new(Kernel::default())).unwrap()
}
pub(crate) fn mounted_records() -> Arc<WebRecords> {
    Arc::new(setup().records)
}
pub(crate) fn pending_replies(count: u128) -> (Arc<WebRecords>, ObjectId, Vec<VersionedProjection>) {
    let sys = setup();
    let r = &sys.records;
    let chat = r.create_conversation().unwrap();
    let mut pending = Vec::new();
    for owner in 1..=count {
        let message = r.message(&chat, "request").unwrap();
        let link = handoff(&sys, &message, owner);
        r.handoff(link.clone()).unwrap();
        pending.push(VersionedProjection {
            handoff: link,
            kind: ProjectionKind::Reply,
            content: r.write_output(None, text("reply")).unwrap(),
        });
    }
    (Arc::new(sys.records), chat, pending)
}
fn handoff(sys: &System, message: &ObjectId, owner: u128) -> Handoff {
    let input = sys.contexts.create(SegmentKind::Reference).unwrap();
    sys.contexts
        .append(&input, Part::Object(message.clone()))
        .unwrap();
    Handoff {
        message: message.clone(),
        recipient: id("agent", owner),
        input,
    }
}
fn text(value: &str) -> TextOutput {
    TextOutput {
        text: value.into(),
        displays: vec![],
    }
}
fn asset(mime: &str, body: &[u8]) -> DisplayAsset {
    DisplayAsset {
        media_type: mime.into(),
        body: body.into(),
    }
}
fn files(source: &[u8]) -> Vec<(String, DisplayAsset)> {
    vec![
        (
            "index.html".into(),
            asset(
                "text/html; charset=utf-8",
                b"<script src='app.js'></script>",
            ),
        ),
        ("app.js".into(), asset("text/javascript", source)),
    ]
}
fn binding(s: &WebRecords, name: &str) -> ObjectId {
    let env = s.environments.create().unwrap();
    let slot = s
        .environments
        .declare(&env, "chart.data", TargetKind::Interface, None)
        .unwrap();
    s.environments
        .bind(
            &env,
            slot,
            Target::Interface(Interface {
                signature: Signature {
                    parameters: vec![],
                    returns: vec![ValueType::Text],
                },
                implementor: Implementor::Kernel { name: name.into() },
            }),
        )
        .unwrap();
    env
}

#[test]
fn chunked_browser_workspaces_preserve_every_byte_at_the_published_revision() {
    use crate::protocol::{BrowserAction, receive};
    use iface_display::gateway::GatewayCommand;
    use crate::uploads::Uploads;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use iface_http::SocketMessage;
    use serde_json::json;

    let sys = setup();
    let records = &sys.records;
    let chat = records.create_conversation().unwrap();
    let mut connection = Uploads::default();
    let mut send = |command| {
        let wire = serde_json::to_string(&json!({"request": 23, "command": command})).unwrap();
        assert!(wire.len() <= crate::protocol::MAX_COMMAND_BYTES);
        receive(SocketMessage::Text(wire), |_| Ok(false), &mut connection)
            .unwrap()
            .unwrap()
            .1
    };
    for size in [1 << 20, 16 << 20] {
        let original: Vec<u8> = (0..size)
            .map(|i| (i ^ (i >> 9) ^ (i >> 17)) as u8)
            .collect();
        for (i, bytes) in original.chunks(32768).enumerate() {
            assert!(matches!(
                send(json!({"type":"attachment_chunk","upload":1,"file":0,
                "size":size,"offset":i * 32768,"path":"app/原始.bin","data":STANDARD.encode(bytes)})),
                BrowserAction::Acknowledge
            ));
        }
        let BrowserAction::Execute(GatewayCommand::Message { text, files }) =
            send(json!({"type":"message","text":"交付","upload":{"id":1,"files":1}}))
        else {
            panic!("missing file message")
        };
        let msg = records.message_with_files(&chat, &text, files).unwrap();
        let stored = records.message_files(&chat, &msg).unwrap();
        assert_eq!(stored.len(), 1);
        let file = &stored[0];
        assert_eq!(file.path, "app/原始.bin");
        let revision = file.object.as_ref().unwrap();
        assert_eq!(
            records
                .objects
                .read(&revision.id, Some(revision.version))
                .unwrap()
                .data
                .bytes,
            original
        );
    }
}

#[test]
fn uploaded_revision_is_shared_until_a_workspace_writes() {
    let sys = setup();
    let r = &sys.records;
    let chat = r.create_conversation().unwrap();
    let message = r.message_with_files(&chat, "input", vec![UploadedFile {
        path: "input".into(), kind: EntryKind::File, mode: None, bytes: b"abc".to_vec(),
    }]).unwrap();
    let source = r.message_files(&chat, &message).unwrap().pop().unwrap().object.unwrap();
    let length = r.store.revision_byte_len(&source).unwrap() as u64;
    let new_view = || iface_environment::Region::from_revision(r.objects.as_ref(), &source, length).unwrap();
    let first = new_view();
    let sibling = new_view();
    assert_ne!(first.object, sibling.object);
    let descriptor = r.objects.read(&first.object, None).unwrap();
    assert_eq!(r.store.region_source(&descriptor.revision), Ok(Some(source.clone())));
    r.environments.write_resolved_region(&first, 1, b"!").unwrap();
    let mut bytes = [0; 3];
    r.environments.read_resolved_region(&first, 0, &mut bytes).unwrap();
    assert_eq!(&bytes, b"a!c");
    r.environments.read_resolved_region(&sibling, 0, &mut bytes).unwrap();
    assert_eq!(&bytes, b"abc");
    assert_eq!(r.objects.read(&source.id, Some(source.version)).unwrap().data.bytes, b"abc");
}

#[test]
fn attachments_belong_to_one_original_and_keep_their_exact_bytes() {
    let sys = setup();
    let r = &sys.records;
    let chat = r.create_conversation().unwrap();
    let other = r.create_conversation().unwrap();
    let upload = |bytes: &[u8]| iface_display::UploadedFile {
        path: "data/x".into(),
        bytes: bytes.to_vec(),
        kind: iface_display::EntryKind::File,
        mode: None,
    };
    let first = r
        .message_with_files(&chat, "第一份", vec![upload(&[0, 255, 0])])
        .unwrap();
    let second = r
        .message_with_files(&chat, "第二份", vec![upload(&[1, 0])])
        .unwrap();
    let one = r.message_files(&chat, &first).unwrap().pop().unwrap();
    let two = r.message_files(&chat, &second).unwrap().pop().unwrap();
    assert_ne!(one.object, two.object);
    assert_eq!(one.path, "data/x");
    let one = one.object.unwrap();
    assert!(r.timelines.retained(&one).is_none());
    assert_eq!(
        r.objects
            .read(&one.id, Some(one.version))
            .unwrap()
            .data
            .bytes,
        [0, 255, 0]
    );
    assert_eq!(
        r.objects.update(&one.id, format::data(vec![2], [])),
        Err(ObjectError::Conflict)
    );
    assert_eq!(r.message_files(&other, &first), Err(ObjectError::NotFound));
    assert_eq!(
        r.message_with_files(&chat, "重复", vec![upload(&[]), upload(&[1])]),
        Err(ObjectError::InvalidData)
    );
    r.objects.delete(&one.id).unwrap();
    assert!(matches!(
        r.objects.retain_version(&one),
        Err(ObjectError::NotFound)
    ));
    assert!(
        r.objects
            .retain_version(two.object.as_ref().unwrap())
            .is_ok()
    );
    let plain = r.message(&chat, "无附件").unwrap();
    assert!(r.message_files(&chat, &plain).unwrap().is_empty());
}

#[test]
fn message_lookup_keeps_chat_identity_and_drops_only_the_deleted_chat_rows() {
    let sys = setup();
    let records = &sys.records;
    let first = records.create_conversation().unwrap();
    let second = records.create_conversation().unwrap();
    let a = records.message(&first, "same text").unwrap();
    let b = records.message(&second, "same text").unwrap();
    assert_eq!(records.timelines.conversation(&a), Some(first.clone()));
    assert_eq!(records.timelines.conversation(&b), Some(second.clone()));
    let link = handoff(&sys, &b, 2);
    records.handoff(link.clone()).unwrap();
    records.objects.delete(&first).unwrap();
    assert_eq!(records.timelines.conversation(&a), None);
    assert_eq!(records.current_handoff(&a), Err(ObjectError::NotFound));
    assert_eq!(records.current_handoff(&b), Ok(Some(link)));
}

#[test]
fn recipient_counts_and_recent_inputs_match_the_retained_conversation() {
    let sys = setup();
    let r = &sys.records;
    let chat = r.create_conversation().unwrap();
    let mut links = Vec::new();
    for i in 0..6 {
        let original = alloc::format!("{i}{}", "题".repeat(170));
        let message = r.message(&chat, &original).unwrap();
        let link = handoff(&sys, &message, 1);
        r.handoff(link.clone()).unwrap();
        links.push(link);
    }
    let completed = &links[1];
    let output = r.write_output(None, text("done")).unwrap();
    r.project_version(VersionedProjection {
        handoff: completed.clone(),
        kind: ProjectionKind::Reply,
        content: output,
    })
    .unwrap();
    let old = &links[3];
    let new = handoff(&sys, &old.message, 2);
    r.replace_handoff(Some(&old.input), new.clone()).unwrap();

    let recipients = [old.recipient.clone(), new.recipient.clone()];
    let indexed = r.recipient_assignments(&chat, &recipients).unwrap();
    assert_eq!(
        indexed,
        iface_display::RecipientAssignments::from_entries(&r.entries(&chat).unwrap(), &recipients)
            .unwrap()
    );
    let first = &indexed[&old.recipient];
    assert_eq!((first.assignment_count, first.active_count), (6, 4));
    assert_eq!(
        first.active_inputs,
        [
            links[2].input.clone(),
            links[4].input.clone(),
            links[5].input.clone()
        ]
    );
    assert_eq!(first.recent_subjects[0].0, old.message);
    assert!(
        first
            .recent_subjects
            .iter()
            .all(|(_, subject)| subject.chars().count() == 160)
    );
    assert_eq!(indexed[&new.recipient].active_inputs, [new.input]);
}

#[test]
fn transferring_and_replaying_never_overwrites_a_new_recipient() {
    let sys = setup();
    let r = &sys.records;
    let chat = r.create_conversation().unwrap();
    let m = r.message(&chat, " 原文\n").unwrap();
    let first = handoff(&sys, &m, 1);
    let second = handoff(&sys, &m, 2);
    r.handoff(first.clone()).unwrap();
    let output = r.write_output(None, text("正在处理")).unwrap();
    let p = VersionedProjection {
        handoff: first.clone(),
        kind: ProjectionKind::Progress,
        content: output.clone(),
    };
    r.project_version(p.clone()).unwrap();
    let newer = r.write_output(Some(&output), text("迟到的回复")).unwrap();
    assert_eq!(
        r.write_output(Some(&output), text("并发覆盖")),
        Err(ObjectError::Conflict)
    );
    r.replace_handoff(Some(&first.input), second.clone())
        .unwrap();
    r.replace_handoff(Some(&first.input), second.clone())
        .unwrap();
    r.project_version(p.clone()).unwrap();
    assert_eq!(
        r.project_version(VersionedProjection {
            content: newer,
            ..p
        }),
        Err(ObjectError::Conflict)
    );
    assert_eq!(r.handoff(first.clone()), Err(ObjectError::Conflict));
    assert_eq!(r.current_handoff(&m).unwrap(), Some(second));
    assert_eq!(r.handoff_for_input(&first.input).unwrap(), Some(first));
    assert_eq!(r.entries(&chat).unwrap().len(), 4);
    assert!(
        matches!(&r.entries(&chat).unwrap()[0],ConversationEntry::Original{text,..} if text==" 原文\n")
    );
    assert_eq!(r.history(&chat).unwrap().len(), 1);
    assert_eq!(r.read_output(&output).unwrap(), text("正在处理"));
    assert_eq!(
        r.objects.update(&m, format::data(vec![], [])),
        Err(ObjectError::Conflict)
    );
}

#[test]
fn automatic_reassignment_and_reply_respect_whichever_was_published_first() {
    let sys = setup();
    let r = &sys.records;
    let chat = r.create_conversation().unwrap();
    for reply_first in [true, false] {
        let message = r.message(&chat, "request").unwrap();
        let offset = if reply_first { 1 } else { 4 };
        let original = handoff(&sys, &message, offset);
        let retry = handoff(&sys, &message, offset + 1);
        r.handoff(original.clone()).unwrap();
        let progress = VersionedProjection {
            handoff: original.clone(),
            kind: ProjectionKind::Progress,
            content: r.write_output(None, text("running")).unwrap(),
        };
        r.project_version(progress).unwrap();
        let answer = VersionedProjection {
            handoff: original.clone(),
            kind: ProjectionKind::Reply,
            content: r.write_output(None, text("done")).unwrap(),
        };
        if reply_first {
            assert!(r.project_version_once(answer).unwrap());
            assert!(!r.recover_handoff(&original.input, retry.clone()).unwrap());
            assert_eq!(r.current_handoff(&message).unwrap(), Some(original.clone()));
            r.replace_handoff(Some(&original.input), retry).unwrap();
        } else {
            assert!(r.recover_handoff(&original.input, retry.clone()).unwrap());
            assert!(r.recover_handoff(&original.input, retry.clone()).unwrap());
            let stale = handoff(&sys, &message, offset + 2);
            assert!(!r.recover_handoff(&original.input, stale).unwrap());
            assert_eq!(r.project_version_once(answer), Err(ObjectError::Conflict));
            assert_eq!(r.current_handoff(&message).unwrap(), Some(retry));
        }
    }
}

#[test]
fn concurrent_delivery_and_recovery_publish_each_output_revision_once() {
    let sys = setup();
    let r = &sys.records;
    let chat = r.create_conversation().unwrap();
    let message = r.message(&chat, "request").unwrap();
    let link = handoff(&sys, &message, 1);
    r.handoff(link.clone()).unwrap();
    let first = VersionedProjection {
        handoff: link,
        kind: ProjectionKind::Reply,
        content: r.write_output(None, text("first")).unwrap(),
    };
    let barrier = Barrier::new(2);
    let deliver = || {
        assert!(r.history(&chat).unwrap().is_empty());
        barrier.wait();
        r.project_version_once(first.clone()).unwrap()
    };
    thread::scope(|s| {
        let recovery = s.spawn(deliver);
        assert_ne!(deliver(), recovery.join().unwrap());
    });
    assert_eq!(r.history(&chat).unwrap().len(), 1);
    let revised = VersionedProjection {
        content: r
            .write_output(Some(&first.content), text("revised"))
            .unwrap(),
        ..first.clone()
    };
    assert!(r.project_version_once(revised.clone()).unwrap());
    assert_eq!(
        r.projected_version(&chat, &first.content.id).unwrap(),
        Some(revised.content.version),
    );
    assert!(!r.project_version_once(first.clone()).unwrap());
    assert!(!r.project_version_once(revised).unwrap());
    assert_eq!(
        r.project_version_once(VersionedProjection {
            kind: ProjectionKind::Progress,
            ..first
        }),
        Err(ObjectError::Conflict)
    );
    assert_eq!(r.history(&chat).unwrap().len(), 2);
}

#[test]
fn simultaneous_chats_cannot_claim_the_same_input() {
    let sys = setup();
    let a = sys.records.create_conversation().unwrap();
    let b = sys.records.create_conversation().unwrap();
    let ma = sys.records.message(&a, "A").unwrap();
    let mb = sys.records.message(&b, "B").unwrap();
    let one = handoff(&sys, &ma, 4);
    let two = Handoff {
        message: mb,
        ..one.clone()
    };
    let barrier = Barrier::new(2);
    let r = &sys.records;
    thread::scope(|s| {
        let worker = s.spawn(|| {
            barrier.wait();
            r.handoff(one.clone())
        });
        barrier.wait();
        let other = r.handoff(two);
        assert!(matches!(
            (worker.join().unwrap(), other),
            (Ok(()), Err(ObjectError::Conflict)) | (Err(ObjectError::Conflict), Ok(()))
        ));
    });
    assert!(r.handoff_for_input(&one.input).unwrap().is_some());
}

#[test]
fn versions_pin_package_owner_environment_and_named_output_links() {
    let kernel = Arc::new(Kernel::default());
    let sys = System::mount(kernel.clone()).unwrap();
    let r = &sys.records;
    let chat = r.create_conversation().unwrap();
    let owner = id("agent", 3);
    let env1 = binding(r, "data.v1");
    let env2 = binding(r, "data.v2");
    let bytes = files(b"first");
    let hash = r.pack(bytes.clone()).unwrap();
    assert_eq!(r.pack(bytes.into_iter().rev().collect()).unwrap(), hash);
    let first = r.publish(&owner, &env1, hash, None).unwrap();
    let hash2 = r.pack(files(b"second")).unwrap();
    let second = r
        .publish(&owner, &env2, hash2, Some(&first.revision.id))
        .unwrap();
    assert_eq!(
        r.publish(&id("agent", 4), &env2, hash2, Some(&first.revision.id)),
        Err(ObjectError::Conflict)
    );
    r.select(&chat, first.revision.clone()).unwrap();
    assert_eq!(r.current(&chat).unwrap(), Some(first.clone()));
    assert_eq!(r.asset(&first.revision, "app.js").unwrap().body, b"first");
    assert_eq!(r.asset(&second.revision, "app.js").unwrap().body, b"second");
    assert_eq!(
        r.asset(&first.revision, "../app.js"),
        Err(ObjectError::InvalidData)
    );
    assert_eq!(
        r.asset(&first.revision, "missing.js"),
        Err(ObjectError::NotFound)
    );
    let mut duplicate = files(b"file");
    duplicate.push(duplicate[0].clone());
    assert_eq!(r.pack(duplicate), Err(ObjectError::InvalidData));
    assert_eq!(r.pack(vec![]), Err(ObjectError::InvalidData));
    let activity = id("activity", 7);
    for (display, name) in [(&first, "data.v1"), (&second, "data.v2")] {
        let value = r
            .invoke(
                &display.revision,
                &activity,
                Call {
                    name: "chart.data".into(),
                    arguments: vec![],
                },
            )
            .unwrap();
        assert_eq!(value, CallOutcome::Returned(vec![Value::Text(name.into())]));
    }
    let seen = kernel.0.lock().unwrap();
    assert!(seen.iter().all(|(ctx, _)| ctx.agent == owner && ctx.activity == activity));
    assert_eq!(seen.len(), 2);
    drop(seen);
    let message = r.message(&chat, "展示").unwrap();
    let transfer = handoff(&sys, &message, 3);
    r.handoff(transfer.clone()).unwrap();
    let links = vec![
        DisplayLink {
            revision: first.revision.clone(),
            title: "旧图".into(),
        },
        DisplayLink {
            revision: second.revision.clone(),
            title: "新图".into(),
        },
    ];
    let output = r
        .write_output(
            None,
            TextOutput {
                text: "已生成".into(),
                displays: links.clone(),
            },
        )
        .unwrap();
    r.project_version(VersionedProjection {
        handoff: transfer,
        kind: ProjectionKind::Reply,
        content: output,
    })
    .unwrap();
    let snapshot = r.snapshot(&chat).unwrap();
    assert!(
        matches!(&snapshot[1],iface_display::gateway::Update::Projection{displays,..} if displays==&links)
    );
    assert!(
        matches!(&snapshot[2],iface_display::gateway::Update::Current{display:Some(d)} if d==&links[0])
    );
    r.clear_selection(&chat).unwrap();
    assert_eq!(r.current(&chat).unwrap(), None);
    assert_eq!(r.read_version(&first.revision).unwrap(), first);
}

#[test]
fn display_click_wakes_only_its_owner_with_the_pinned_revision() {
    let sys = setup();
    let r = &sys.records;
    let owner = id("agent", 81);
    let other = id("agent", 82);
    for (n, agent) in [(11, &owner), (12, &other)] {
        r.events
            .subscribe(Subscription::messages_to(
                id("subscription", n),
                agent.clone(),
            ))
            .unwrap();
    }
    let display = r
        .publish(
            &owner,
            &id("environment", 3),
            r.pack(files(b"click")).unwrap(),
            None,
        )
        .unwrap();
    r.interact(Interaction {
        display: display.revision.clone(),
        operation: "pick".into(),
        content: Value::U64(9),
    })
    .unwrap();
    let ev = r.events.drain(&owner, iface_event::Delivery::Wake, 1).pop().unwrap();
    assert_eq!(ev.related, [owner]);
    assert_eq!(ev.source, display.revision.id);
    assert_eq!(ev.content, Value::U64(9));
    assert!(
        ev.attributes
            .iter()
            .any(|a| a.name == "version" && a.value == Value::U64(display.revision.version))
    );
    assert!(
        ev.attributes
            .iter()
            .any(|a| a.name == "operation" && a.value == Value::Text("pick".into()))
    );
    assert!(r.events.drain(&other, Delivery::Wake, 1).is_empty());
}

#[test]
fn a_snapshot_reads_the_visible_progress_revision() {
    let sys = setup();
    let r = &sys.records;
    let chat = r.create_conversation().unwrap();
    let message = r.message(&chat, "请处理").unwrap();
    let work = handoff(&sys, &message, 4);
    r.handoff(work.clone()).unwrap();
    let output = r.write_output(None, text("已接收")).unwrap();

    // Stop at the point where a batch has written its typed row but has yet
    // to publish the change. A reconnect on another carrier can read it.
    let row = format::Row::Output(VersionedProjection {
        handoff: work,
        kind: ProjectionKind::Progress,
        content: output.clone(),
    });
    r.store.write(&chat, row.record().unwrap()).unwrap();
    let has_progress = |updates: Vec<iface_display::gateway::Update>| {
        updates.iter().any(|entry| matches!(entry,
            iface_display::gateway::Update::Projection { message: m, output: o, kind: ProjectionKind::Progress, text, .. }
                if m == &message && o == &output && text == "已接收"))
    };
    assert!(has_progress(r.snapshot(&chat).unwrap()));
}

#[test]
fn removing_an_output_or_selected_display_keeps_the_conversation_readable() {
    let sys = setup();
    let r = &sys.records;
    let chat = r.create_conversation().unwrap();
    let message = r.message(&chat, "保留原话").unwrap();
    let h = handoff(&sys, &message, 1);
    r.handoff(h.clone()).unwrap();
    let output = r.write_output(None, text("旧文字")).unwrap();
    let p = VersionedProjection {
        handoff: h,
        kind: ProjectionKind::Reply,
        content: output.clone(),
    };
    r.project_version(p.clone()).unwrap();
    let d = r
        .publish(
            &id("agent", 1),
            &id("environment", 1),
            r.pack(files(b"old")).unwrap(),
            None,
        )
        .unwrap();
    r.select(&chat, d.revision.clone()).unwrap();
    r.objects.delete(&output.id).unwrap();
    r.objects.delete(&d.revision.id).unwrap();
    assert_eq!(
        r.select(&chat, d.revision.clone()),
        Err(ObjectError::NotFound)
    );
    r.project_version(p).unwrap();
    let updates = r.snapshot(&chat).unwrap();
    assert!(
        matches!(&updates[1],iface_display::gateway::Update::Projection{text,..} if text.contains("deleted"))
    );
    assert!(matches!(
        &updates[2],
        iface_display::gateway::Update::Current { display: None }
    ));
    assert_eq!(r.current(&chat).unwrap(), None);
    assert!(r.message(&chat, "继续").is_ok());
}
