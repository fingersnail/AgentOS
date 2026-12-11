use super::*;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) enum Role {
    Facade,
    Steward,
    Router,
    Worker,
    Inspector,
}
impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Self::Facade => "facade",
            Self::Steward => "steward",
            Self::Router => "router",
            Self::Worker => "worker",
            Self::Inspector => "inspector",
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Member {
    pub agent: ObjectId,
    pub program: ObjectVersion,
    pub environment: ObjectId,
    pub role: Role,
    pub duty: String,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) enum Stage {
    Steward,
    Candidates,
    Router,
    Selected,
    Direct,
    Assigned,
    Backlog,
    Exhausted,
}
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct OfferedWorker {
    pub recipient: ObjectId,
    pub responsibility: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Ticket {
    pub message: ObjectId,
    pub expected: Option<ObjectId>,
    pub stage: Stage,
    pub candidates: Json,
    pub decision: Json,
    pub reason: String,
    pub available: Vec<(ObjectId, u64)>,
    pub deadline_ns: u64,
    pub decision_retries: u8,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub offered: Vec<OfferedWorker>,
    pub backlog_retries: u8,
}
pub(super) use iface_display::HandoffInput as Assignment;
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Link {
    pub revision: ObjectVersion,
    pub title: String,
}
impl Link {
    pub fn display(&self) -> DisplayLink {
        DisplayLink {
            revision: self.revision.clone(),
            title: self.title.clone(),
        }
    }
}
#[derive(Serialize, Deserialize)]
pub(super) struct Report {
    pub input: ObjectId,
    pub from: ObjectId,
    pub output: ObjectVersion,
    pub finished: bool,
}
#[derive(Serialize, Deserialize)]
pub(super) struct LiveOutput {
    pub id: ObjectId,
    pub version: u64,
    pub finished: bool,
}

pub(super) fn key(kind: &str, id: &ObjectId) -> ObjectId {
    ObjectId {
        kind: kind.into(),
        random: id.random,
    }
}

pub(super) struct TraceRows {
    chunks: agent_base::sync::ThreadLock<Option<Vec<Vec<u8>>>>,
}

impl TraceRows {
    pub fn new() -> Self {
        Self {
            chunks: agent_base::sync::ThreadLock::new(Some(Vec::new())),
        }
    }

    pub fn record(&self, kind: &str, time_ns: u64, mut fields: Json) {
        fields["kind"] = kind.into();
        fields["time_ns"] = time_ns.to_string().into();
        const CHUNK: usize = 16 * 1024;
        let line = format!("m4 demo {fields}\n").into_bytes();
        self.chunks.with(|chunks| {
            let Some(chunks) = chunks else { return };
            if let Some(last) = chunks.last_mut()
                && line.len() <= last.capacity() - last.len()
            {
                last.extend_from_slice(&line);
            } else if line.len() >= CHUNK {
                chunks.push(line);
            } else {
                let mut chunk = Vec::with_capacity(CHUNK);
                chunk.extend_from_slice(&line);
                chunks.push(chunk);
            }
        });
    }

    pub fn flush(&self, serial: &dyn SerialDevice, finish: bool) -> Result<(), String> {
        // Keep whole lines together and release the lock before touching the UART.
        let chunks = self.chunks.with(|queue| {
            if finish {
                queue.take()
            } else {
                queue.as_mut().map(core::mem::take)
            }
        });
        for chunk in chunks.unwrap_or_default() {
            serial.write(&chunk).map_err(err)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod trace_tests {
    use super::*;
    use iface_serial::SerialError;

    struct Serial(ThreadLock<Vec<u8>>);
    impl SerialDevice for Serial {
        fn write(&self, bytes: &[u8]) -> Result<(), SerialError> {
            self.0.with(|out| out.extend_from_slice(bytes));
            Ok(())
        }

        fn try_read(&self) -> Result<Option<u8>, SerialError> {
            Ok(None)
        }
    }

    #[test]
    fn a_long_trace_line_is_not_split_between_serial_writes() {
        let trace = TraceRows::new();
        trace.record("before", 1, json!({}));
        let body = "x".repeat(24 * 1024);
        trace.record("large", 2, json!({"body":body}));
        trace.record("after", 3, json!({}));
        trace.chunks.with(|chunks| {
            let chunks = chunks.as_ref().unwrap();
            assert!(chunks.len() >= 2);
            assert!(chunks.iter().all(|c| c.last() == Some(&b'\n')));
        });
        let serial = Serial(ThreadLock::new(Vec::new()));
        trace.flush(&serial, true).unwrap();
        serial.0.with(|data| {
            let text = core::str::from_utf8(data).unwrap();
            let lines = text.lines().collect::<Vec<_>>();
            assert_eq!(lines.len(), 3);
            let row: Json =
                serde_json::from_str(lines[1].strip_prefix("m4 demo ").unwrap()).unwrap();
            assert_eq!(row["body"], body);
        });
    }

    #[test]
    fn batch_preserves_capture_order_and_fields_and_closes_once() {
        let serial = Serial(ThreadLock::new(Vec::new()));
        let batch = TraceRows::new();
        batch.record("tool", 39, json!({"detail":"a\nb","ok":true}));
        batch.flush(&serial, false).unwrap();
        assert!(!serial.0.with(|bytes| bytes.is_empty()));
        batch.record("reply", 27, json!({"text":"received"}));
        batch.flush(&serial, true).unwrap();
        batch.record("late", 42, json!({}));
        batch.flush(&serial, true).unwrap();
        let expected = concat!(
            "m4 demo {\"detail\":\"a\\nb\",\"kind\":\"tool\",\"ok\":true,\"time_ns\":\"39\"}\n",
            "m4 demo {\"kind\":\"reply\",\"text\":\"received\",\"time_ns\":\"27\"}\n"
        );
        serial
            .0
            .with(|bytes| assert_eq!(bytes, expected.as_bytes()));
    }
}

impl Desk {
    pub fn batch<T>(&self, write: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let mut write = Some(write);
        let mut result = None;
        self.objects
            .try_batch_changes(&mut || {
                result = Some(write.take().expect("batch runs once")());
            })
            .map_err(err)?;
        result.expect("batch must run")
    }
    pub fn get<T: DeserializeOwned>(&self, id: &ObjectId) -> Result<T, String> {
        read(self.store.as_ref(), id)?.ok_or_else(|| format!("missing {}", id.to_string()))
    }
    pub fn put<T: Serialize>(
        &self,
        id: &ObjectId,
        value: &T,
        refs: &[&ObjectId],
    ) -> Result<(), String> {
        save(self.store.as_ref(), id, value, refs)
    }
    pub fn new_id(&self, kind: &str) -> Result<ObjectId, String> {
        ObjectId::generate(kind, self.entropy.as_ref()).map_err(err)
    }
    pub fn member(&self, role: Role) -> Result<Member, String> {
        self.members
            .with(|m| m.iter().find(|a| a.role == role).cloned())
            .ok_or_else(|| format!("missing {role:?}"))
    }
    pub fn link(&self, kind: &str, source: &ObjectId, target: &ObjectId) -> Result<(), String> {
        self.put(&key(kind, source), target, &[source, target])
    }
    pub fn linked(&self, kind: &str, source: &ObjectId) -> Result<Option<ObjectId>, String> {
        read(self.store.as_ref(), &key(kind, source))
    }
    pub fn current(&self, message: &ObjectId) -> Result<Option<Handoff>, String> {
        self.records.current_handoff(message).map_err(err)
    }
    pub fn original(&self, message: &ObjectId) -> Result<String, String> {
        self.records.original_text(&self.chat, message).map_err(err)
    }
    pub fn trace(&self, kind: &str, fields: impl FnOnce() -> Json) {
        if self.trace_enabled {
            let fields = fields();
            self.trace_rows.record(kind, self.clock.now_ns(), fields);
            if self.audit_tools && matches!(kind, "model" | "tool-call" | "tool") {
                super::notify_gateway();
            }
        }
    }
    pub fn timing(&self, message: &ObjectId, step: &'static str) {
        agent_base::timing::mark("gateway.message_step", message.random as u64, 0);
        if self.trace_enabled && self.stamps.with(|s| s.insert((message.clone(), step))) {
            self.trace(
                "timing",
                || json!({"message":message.to_string(),"step":step}),
            );
        }
    }
    pub fn create_input(&self, assignment: Assignment) -> Result<ObjectId, String> {
        let data = iface_object::ObjectData {
            bytes: serde_json::to_vec(&assignment).map_err(err)?,
            references: Vec::new(),
        };
        Ok(self.objects.create(HANDOFF_INPUT, data).map_err(err)?.id)
    }

    pub fn emit(&self, update: Update) {
        self.updates.with(|u| u.push(update));
        super::notify_gateway();
    }
}

/// Reports produced by an observer or a tool carrier belong to its Harness
/// activity. The executor issues the calls, preserving the activity and any
/// remaining sends while the recipient is at capacity.
pub(super) struct ActivityMessages(agent_base::sync::ThreadLock<BTreeMap<ObjectId, Vec<Call>>>);

impl ActivityMessages {
    pub fn new() -> Self {
        Self(agent_base::sync::ThreadLock::new(BTreeMap::new()))
    }

    pub fn send(&self, caller: &CallContext, recipient: ObjectId, content: Value) {
        let call = Call {
            name: iface_kernel::AGENT_SEND.into(),
            arguments: vec![Value::Object(recipient), content],
        };
        self.0
            .with(|all| all.entry(caller.activity.clone()).or_default().push(call));
    }

    pub fn root_step(
        &self,
        activity: &ObjectId,
        run: impl FnOnce() -> Result<(), String>,
    ) -> Result<Step, String> {
        let result = run();
        let calls = self.0.with(|all| all.remove(activity)).unwrap_or_default();
        result.map(|()| Step {
            calls,
            continuation: Continuation::Finished,
        })
    }

    pub fn finish(
        &self,
        activity: &ObjectId,
        result: Result<Step, String>,
    ) -> Result<Step, String> {
        let calls = self.0.with(|all| all.remove(activity));
        let Some(mut calls) = calls else {
            return result;
        };
        // ModelHarness has saved its failure. Resume once after publishing its
        // failure notifications so the original failed state can terminate it.
        let mut step = result.unwrap_or_else(|_| Step {
            calls: Vec::new(),
            continuation: Continuation::Wait(iface_activity::WaitCondition::Timer {
                deadline_ns: 0,
            }),
        });
        calls.append(&mut step.calls);
        step.calls = calls;
        Ok(step)
    }
}
