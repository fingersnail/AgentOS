use crate::err;
use web_agent_assembly::MountedAgent;
use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use agent_runtime::Runtime;
use alloc::{
    collections::BTreeMap,
    format,
    string::{String, ToString},
    sync::Arc,
    vec,
    vec::Vec,
};
use iface_context::{Contexts, Part, SegmentKind};
use iface_display::*;
use iface_display::gateway::{BrowserReply, GatewayCommand, GatewaySession, Update};
use iface_event::Event;
use iface_kernel::{CallContext, Value};
use iface_object::{CompletionWait, ObjectId, ObjectVersion};
use iface_platform::{Clock, Locked};
use iface_serial::SerialDevice;
use operation_order::OperationQueue;
use serde_json::{Value as Json, json};
use web_echo_agent::{Echo, Observer};
use webgw::records::WebRecords;

struct Trace {
    label: &'static str,
    clock: Arc<dyn Clock>,
    serial: Arc<dyn SerialDevice>,
    rows: ThreadLock<Vec<Option<Json>>>,
    updates: ThreadLock<Vec<Update>>,
}
impl Trace {
    fn row(&self, kind: &str, mut fields: Json) -> Json {
        fields["kind"] = kind.into();
        fields["time_ns"] = self.clock.now_ns().to_string().into();
        fields
    }
    fn record(&self, kind: &str, fields: Json) {
        let row = self.row(kind, fields);
        self.rows.with(|rows| rows.push(Some(row)));
    }
    fn input(
        &self,
        message: &ObjectId,
        text: String,
        publish: impl FnOnce() -> Result<ObjectId, String>,
    ) -> Result<(), String> {
        let mut row = self.row("input", json!({"message":message.to_string(),"text":text}));
        // A receiver can run before send returns the event ID. Reserve the
        // sender's observation before publication. Only the browser loop flushes
        // rows, after this command has returned.
        let slot = self.rows.with(|rows| {
            let slot = rows.len();
            rows.push(None);
            slot
        });
        row["event"] = publish()?.to_string().into();
        self.rows.with(|rows| rows[slot] = Some(row));
        Ok(())
    }
    fn flush(&self) {
        for row in self.rows.with(core::mem::take).into_iter().flatten() {
            self.serial
                .write(format!("{} {row}\n", self.label).as_bytes())
                .unwrap();
        }
    }
    fn emit(&self, u: Update) {
        self.updates.with(|q| q.push(u));
    }
}
impl Observer for Trace {
    fn wake(&self, caller: &CallContext, event: &Event, original: &ObjectId) {
        self.record("wake",json!({"message":original.to_string(),"event":event.id.to_string(),"agent":caller.agent.to_string(),"activity":caller.activity.to_string()}));
    }
    fn reply(
        &self,
        caller: &CallContext,
        original: &ObjectId,
        output: &ObjectVersion,
        text: String,
    ) {
        self.record(
            "reply",
            json!({"message":original.to_string(),"agent":caller.agent.to_string(),"activity":caller.activity.to_string(),
            "output":{"id":output.id.to_string(),"version":output.version.to_string()}}),
        );
        self.emit(Update::Projection {
            message: original.clone(),
            output: output.clone(),
            kind: ProjectionKind::Reply,
            text,
            displays: vec![],
        });
    }
}
struct Scene {
    calls: Arc<web_agent_assembly::BrowserCalls>,
    records: Arc<WebRecords>,
    chat: ObjectId,
    owner: ObjectId,
    contexts: Arc<dyn Contexts>,
    runtime: Arc<Runtime>,
    trace: Arc<Trace>,
}
fn failure(e: impl core::fmt::Debug) -> String {
    format!("{e:?}")
}
impl Scene {
    fn command(&self, command: GatewayCommand) -> Result<BrowserReply, String> {
        match command {
            GatewayCommand::Message { text, files } if files.is_empty() => {
                let message = self.records.message(&self.chat, &text).map_err(failure)?;
                self.trace.emit(Update::Original {
                    message: message.clone(),
                    text: text.clone(),
                });
                let input = self.contexts.create(SegmentKind::User).map_err(failure)?;
                self.contexts
                    .append(&input, Part::Text(text.clone()))
                    .map_err(failure)?;
                self.records
                    .handoff(Handoff {
                        message: message.clone(),
                        recipient: self.owner.clone(),
                        input: input.clone(),
                    })
                    .map_err(failure)?;
                self.trace.input(&message, text, || {
                    self.runtime
                        .send(&message, &self.owner, None, Value::Object(input))
                        .map_err(failure)
                })?;
            }
            GatewayCommand::Select(selected) => {
                if let Some(rev) = &selected {
                    self.records
                        .select(&self.chat, rev.clone())
                        .map_err(failure)?;
                } else {
                    self.records.clear_selection(&self.chat).map_err(failure)?;
                }
                self.trace.emit(Update::Current {
                    display: selected.map(|revision| DisplayLink {
                        revision,
                        title: "展示".into(),
                    }),
                });
            }
            GatewayCommand::Interact(interaction) => {
                self.records.interact(interaction).map_err(failure)?
            }
            GatewayCommand::Call { display, call } => return self.calls.submit(display, call),
            _ => return Err("回显示例只接受文本及展示操作".into()),
        }
        Ok(BrowserReply::Ready(vec![]))
    }
}

fn echo_owner(r: &Registry, records: &Arc<WebRecords>, trace: &Arc<Trace>) -> MountedAgent {
    let harness = Arc::new(Echo {
        contexts: Arc::clone(r.require()),
        records: records.clone(),
        outputs: records.clone(),
        observer: trace.clone(),
    });
    MountedAgent::attach(r, "web.echo", harness, |_| {
        "逐字回显用户转交的消息。".into()
    })
    .expect("mount echo Agent")
}

struct OutputRevisions {
    writers: OperationQueue,
    latest: ThreadLock<Option<ObjectVersion>>,
}

fn projection(
    records: Arc<WebRecords>,
    trace: Arc<Trace>,
    waiter: Arc<dyn CompletionWait>,
) -> super::driven::Output {
    let outputs = ThreadLock::new(BTreeMap::<ObjectId, Arc<OutputRevisions>>::new());
    Arc::new(move |source, text, done| {
        let Some(link) = records.handoff_for_input(source).map_err(failure)? else {
            return Ok(());
        };
        let revisions = outputs.with(|outputs| {
            outputs
                .entry(source.clone())
                .or_insert_with(|| {
                    Arc::new(OutputRevisions {
                        writers: OperationQueue::default(),
                        latest: ThreadLock::new(None),
                    })
                })
                .clone()
        });
        // Progress and terminal replies run on different carriers. Order their
        // published revisions and browser updates without holding a lock over I/O.
        let _turn = revisions.writers.enter(Some(waiter.as_ref()));
        if records
            .current_handoff(&link.message)
            .map_err(failure)?
            .as_ref()
            != Some(&link)
        {
            return Ok(());
        }
        let message = link.message.clone();
        let previous = revisions.latest.with(|v| v.clone());
        let output = records
            .write_output(
                previous.as_ref(),
                TextOutput {
                    text: text.into(),
                    displays: vec![],
                },
            )
            .map_err(failure)?;
        revisions.latest.with(|v| *v = Some(output.clone()));
        let kind = if done {
            ProjectionKind::Reply
        } else {
            ProjectionKind::Progress
        };
        records
            .project_version(VersionedProjection {
                handoff: link,
                kind: kind.clone(),
                content: output.clone(),
            })
            .map_err(failure)?;
        trace.record("projection",json!({"message":message.to_string(),"output":output.id.to_string(),"version":output.version,"final":done}));
        trace.emit(Update::Projection {
            message,
            output,
            kind,
            text: text.into(),
            displays: vec![],
        });
        Ok(())
    })
}

pub(super) fn run(r: &Registry) {
    serve(r, false)
}
pub(super) fn model(r: &Registry) {
    serve(r, true)
}

fn serve(r: &Registry, model: bool) {
    let records = r.require::<Arc<WebRecords>>().clone();
    let contexts = r.require::<Arc<dyn Contexts>>().clone();
    let runtime = r.require::<Arc<Runtime>>().clone();
    let serial = r.require::<Arc<dyn SerialDevice>>().clone();
    let trace = Arc::new(Trace {
        label: if model { "m3 web-model" } else { "m2 web-echo" },
        clock: Arc::clone(r.require()),
        serial: serial.clone(),
        rows: ThreadLock::new(Vec::new()),
        updates: ThreadLock::new(vec![]),
    });
    let driver = model.then(|| {
        super::driven::Driver::new(
            r,
            "web-model",
            r.get::<Arc<dyn iface_platform::BootConfig>>()
                .and_then(|c| c.get("MODEL_NAME"))
                .unwrap_or("mock"),
            Some(projection(
                records.clone(),
                trace.clone(),
                r.require::<Arc<dyn CompletionWait>>().clone(),
            )),
        )
        .expect("web model agent")
    });
    let mounted = driver
        .as_ref()
        .map(|d| d.mount.clone())
        .unwrap_or_else(|| echo_owner(r, &records, &trace));
    let chat = records
        .create_conversation()
        .expect("create web conversation");
    let owner = mounted.owner.clone();
    let mut gateway = web_agent_assembly::open_gateway(r, chat.clone());
    let scene = Scene {
        calls: Arc::clone(r.require()),
        records,
        contexts,
        chat,
        owner,
        runtime: runtime.clone(),
        trace: trace.clone(),
    };
    let mut command = Vec::new();
    gateway
        .poll_commands(&mut |request| scene.command(request))
        .expect("bind gateway");
    serial.write(b"webgw: ready\n").unwrap();
    loop {
        gateway
            .poll_commands(&mut |request| scene.command(request))
            .expect("serve browser");
        if let Some(driver) = &driver {
            if let Err(e) = driver.tick(r) {
                trace.record("error", json!({"reason":e}));
            }
        } else {
            r.require::<web_agent_assembly::Dispatch>()
                .take_error()
                .expect("echo command");
        }
        for u in trace.updates.with(core::mem::take) {
            gateway.broadcast(&u).unwrap();
        }
        trace.flush();
        if let Some(b) = serial.try_read().unwrap() {
            if matches!(b, b'\r' | b'\n') {
                if command == b"quit" {
                    break;
                }
                command.clear();
            } else if command.len() < 16 {
                command.push(b);
            }
        }
        #[cfg(target_os = "none")]
        agent_base::carriers::yield_now();
    }
    volume(&mounted, r).expect("read mounted web volume");
    if let Some(driver) = driver {
        let usage = r
            .require::<Arc<dyn iface_model::ModelControl>>()
            .usage(&driver.mount.owner);
        trace.record("usage",json!({"agent":driver.mount.owner.to_string(),"input_tokens":usage.input_tokens,"cached_input_tokens":usage.cached_input_tokens,"output_tokens":usage.output_tokens}));
        trace.flush();
        serial.write(b"m3 web-model end\nweb-model: ok\n").unwrap();
    } else {
        serial.write(b"m2 web-echo end\nweb-echo: ok\n").unwrap();
    }
}

fn volume(mounted: &MountedAgent, r: &Registry) -> Result<(), String> {
    use iface_context::Segment;
    use iface_event::{Delivery, Events, MESSAGE_KIND, ObjectScope};
    let contexts = r.require::<Arc<dyn Contexts>>();
    let snapshot = contexts.snapshot_pinned(&mounted.context).map_err(err)?;
    let Some(Segment::Sealed { hash, .. }) = snapshot.segments.first().map(|s| &s.segment)
    else {
        return Err("missing sealed system segment".into());
    };
    contexts.resolve(*hash).map_err(err)?;
    let hash = hash.to_string();
    drop(snapshot);
    let sub = r
        .require::<Arc<dyn Events>>()
        .subscriptions(&mounted.owner)
        .into_iter()
        .find(|s| {
            s.delivery == Delivery::Wake
                && s.filter.kind.as_deref() == Some(MESSAGE_KIND)
                && s.filter.scope == ObjectScope::Related(mounted.owner.clone())
        })
        .ok_or("missing default message subscription")?;
    let evidence = json!({"context":mounted.context.to_string(),"sealed":hash,"subscription":sub.id.to_string()});
    r.require::<Arc<dyn SerialDevice>>()
        .write(format!("m4 volume {evidence}\n").as_bytes())
        .map_err(err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use iface_serial::SerialError;

    struct Console(ThreadLock<Vec<u8>>);
    impl Clock for Console {
        fn now_ns(&self) -> u64 {
            19
        }
    }
    impl SerialDevice for Console {
        fn write(&self, bytes: &[u8]) -> Result<(), SerialError> {
            self.0.with(|out| out.extend_from_slice(bytes));
            Ok(())
        }
        fn try_read(&self) -> Result<Option<u8>, SerialError> {
            Ok(None)
        }
    }

    #[test]
    fn records_input_when_its_receiver_runs_before_send_returns() {
        let console = Arc::new(Console(ThreadLock::new(Vec::new())));
        let trace = Trace {
            label: "echo",
            clock: console.clone(),
            serial: console.clone(),
            rows: ThreadLock::new(Vec::new()),
            updates: ThreadLock::new(Vec::new()),
        };
        let message = ObjectId {
            kind: "message".into(),
            random: 1,
        };
        let event = ObjectId {
            kind: "event".into(),
            random: 2,
        };
        trace
            .input(&message, "hello".into(), || {
                trace.record("wake", json!({"event":event.to_string()}));
                Ok(event.clone())
            })
            .unwrap();
        assert!(
            trace
                .input(&message, "failed".into(), || Err("send".into()))
                .is_err()
        );
        trace.flush();
        let log = String::from_utf8(console.0.with(core::mem::take)).unwrap();
        let rows: Vec<Json> = log
            .lines()
            .map(|line| serde_json::from_str(line.strip_prefix("echo ").unwrap()).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["kind"], "input");
        assert_eq!(rows[0]["text"], "hello");
        assert_eq!(rows[1]["kind"], "wake");
        assert_eq!(rows[0]["event"], rows[1]["event"]);
    }
}
