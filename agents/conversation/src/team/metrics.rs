//! Count on the production call, completion and event paths. A model request
//! belongs to its message even when the steward has not selected an input yet.
use super::*;
use alloc::collections::BTreeMap;
use iface_model::{MODEL_COMPLETED, MODEL_FAILED};
use serde::Serialize;

#[derive(Default, Clone, Serialize)]
struct Counts {
    #[serde(skip)]
    setup_until_ns: Option<u64>,
    segments: u64,
    code_missing: u64,
    environment_missing: u64,
    rebinds: u64,
    shell_calls: u64,
    file_calls: u64,
}

pub(super) struct Metrics {
    inputs: ThreadLock<BTreeMap<ObjectId, Counts>>,
    models: ThreadLock<ModelRequests>,
}

#[derive(Default)]
struct ModelRequests {
    owners: BTreeMap<ObjectId, ObjectId>,
    early: BTreeMap<ObjectId, ModelEnd>,
}

struct ModelEnd {
    failed: bool,
    attributes: Vec<iface_event::Attribute>,
}
impl ModelRequests {
    fn is_idle(&self) -> bool {
        self.owners.is_empty() && self.early.is_empty()
    }
    fn requested(&mut self, request: &ObjectId, message: &ObjectId) -> Option<ModelEnd> {
        if let Some(end) = self.early.remove(request) {
            return Some(end);
        }
        self.owners.insert(request.clone(), message.clone());
        None
    }
    fn ended(&mut self, request: &ObjectId, end: ModelEnd) -> Option<(ObjectId, ModelEnd)> {
        if let Some(message) = self.owners.remove(request) {
            return Some((message, end));
        }
        self.early.insert(request.clone(), end);
        None
    }
}
impl Default for Metrics {
    fn default() -> Self {
        Self {
            inputs: ThreadLock::new(BTreeMap::new()),
            models: ThreadLock::new(ModelRequests::default()),
        }
    }
}
impl Metrics {
    pub fn models_idle(&self) -> bool {
        self.models.with(|models| models.is_idle())
    }
    pub fn ready(&self, input: &ObjectId, time_ns: u64) {
        self.inputs
            .with(|rows| rows.entry(input.clone()).or_default().setup_until_ns = Some(time_ns));
    }
    pub fn call(&self, input: &ObjectId, tool: &str) {
        self.inputs.with(|rows| {
            let row = rows.entry(input.clone()).or_default();
            row.shell_calls += u64::from(tool.starts_with("shell_"));
            row.file_calls += u64::from(tool.starts_with("file_"));
        });
    }
    pub fn segment(&self, input: &ObjectId) {
        self.inputs
            .with(|rows| rows.entry(input.clone()).or_default().segments += 1);
    }
    pub fn start(&self, input: &ObjectId) {
        self.inputs.with(|rows| {
            rows.entry(input.clone()).or_default();
        });
    }
}
impl Desk {
    pub fn model_requested(&self, request: &ObjectId, message: &ObjectId, row: Json) {
        // A second CPU can publish the completion while the Harness is saving its turn.
        // Publish both records before an idle shutdown can close the batch.
        let completed = self.metrics.models.with(|models| {
            let end = models.requested(request, message);
            let completed = end.is_some();
            if let Some(end) = end {
                self.model_end(request, message, end);
            }
            self.trace("model", || row);
            completed
        });
        if completed {
            notify_gateway();
        }
    }

    fn model_end(&self, request: &ObjectId, message: &ObjectId, end: ModelEnd) {
        let mut row = json!({"message":message.to_string(),"request":request.to_string()});
        if end.failed {
            self.trace("model-request-failed", || row);
            return;
        }
        for a in end.attributes {
            if matches!(
                a.name.as_str(),
                "input_tokens" | "cached_input_tokens" | "output_tokens"
            ) && let Value::U64(n) = a.value
            {
                row[&a.name] = n.into();
            }
        }
        self.trace("model-usage", || row);
    }
    pub fn observe_mechanisms(&self) -> Result<(), String> {
        let subscriptions = self.events.subscriptions(&self.chat);
        for kind in [
            "stream.code_missing",
            "environment.missing",
            "environment.binding_changed",
            MODEL_COMPLETED,
            MODEL_FAILED,
        ] {
            // Only rebinds are counted. Mounting files publishes many ordinary binds
            // which can evict model completions from the bounded diagnostic inbox.
            let filter = Filter {
                kind: Some(kind.into()),
                scope: ObjectScope::Any,
                attributes: if kind == "environment.binding_changed" {
                    vec![iface_event::Attribute {
                        name: "operation".into(),
                        value: Value::Text("rebound".into()),
                    }]
                } else {
                    vec![]
                },
                semantic: None,
            };
            let mut installed = false;
            for sub in subscriptions.iter().filter(|s| {
                s.filter.kind == filter.kind
                    && s.filter.scope == filter.scope
                    && s.filter.semantic.is_none()
                    && !s.coalesce
                    && s.delivery == Delivery::Inbox
                    && (s.filter.attributes.is_empty() || s.filter.attributes == filter.attributes)
            }) {
                if self.trace_enabled && sub.filter == filter {
                    installed = true;
                } else {
                    // An earlier diagnostic boot may have persisted the broader filter.
                    self.events.unsubscribe(&sub.id).map_err(err)?;
                }
            }
            if self.trace_enabled && !installed {
                self.subscribe_filter(&self.chat, filter, Delivery::Inbox)?;
            }
        }
        Ok(())
    }
    pub fn drain_mechanisms(&self) -> Result<(), String> {
        loop {
            let events = self.events.drain(&self.chat, Delivery::Inbox, 256);
            if events.is_empty() {
                break;
            }
            for e in events {
                if matches!(e.kind.as_str(), MODEL_COMPLETED | MODEL_FAILED) {
                    if !self
                        .members
                        .with(|members| members.iter().any(|m| e.related.contains(&m.agent)))
                    {
                        continue;
                    }
                    let end = ModelEnd {
                        failed: e.kind == MODEL_FAILED,
                        attributes: e.attributes,
                    };
                    let matched = self
                        .metrics
                        .models
                        .with(|models| models.ended(&e.source, end));
                    if let Some((message, end)) = matched {
                        self.model_end(&e.source, &message, end);
                    }
                    continue;
                }
                if e.kind == "environment.binding_changed"
                    && !e.attributes.iter().any(|a| {
                        a.name == "operation" && matches!(&a.value,Value::Text(s) if s=="rebound")
                    })
                {
                    continue;
                }
                if let Some(input) = crate::handoff::for_event(self.store.as_ref(), &e)? {
                    let counted = self.metrics.inputs.with(|m| {
                        let c = m.entry(input.clone()).or_default();
                        // Attaching a user's file can shadow an inherited path before the worker runs.
                        if c.setup_until_ns.is_some_and(|ready| e.time_ns <= ready) {
                            return false;
                        }
                        match e.kind.as_str() {
                            "stream.code_missing" => c.code_missing += 1,
                            "environment.missing" => c.environment_missing += 1,
                            "environment.binding_changed" => c.rebinds += 1,
                            _ => {}
                        }
                        true
                    });
                    if counted {
                        let work: Assignment = self.get(&input)?;
                        self.trace("mechanism",|| json!({"event":e.id.to_string(),"event_kind":e.kind,"message":work.message.to_string(),"input":input.to_string()}));
                    }
                }
            }
        }
        Ok(())
    }
    pub fn emit_mechanisms(&self) -> Result<(), String> {
        self.drain_mechanisms()?;
        for (input, count) in self.metrics.inputs.with(core::mem::take) {
            let work: Assignment = self.get(&input)?;
            let mut row = serde_json::to_value(count).map_err(err)?;
            row["input"] = input.to_string().into();
            row["message"] = work.message.to_string().into();
            self.trace("task-mechanisms", || row);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_model_completions_match_their_messages_in_either_order() {
        let id = |kind: &str, random| ObjectId {
            kind: kind.into(),
            random,
        };
        let end = |failed| ModelEnd {
            failed,
            attributes: vec![],
        };
        let first = id("request", 1);
        let second = id("request", 2);
        let a = id("message", 3);
        let b = id("message", 4);
        let mut models = ModelRequests::default();
        assert!(models.is_idle());
        assert!(models.ended(&first, end(true)).is_none());
        assert!(!models.is_idle());
        assert!(models.requested(&second, &b).is_none());
        assert!(models.requested(&first, &a).unwrap().failed);
        assert!(!models.is_idle());
        let (owner, result) = models.ended(&second, end(false)).unwrap();
        assert_eq!(owner, b);
        assert!(!result.failed);
        assert!(models.is_idle());
    }
}
