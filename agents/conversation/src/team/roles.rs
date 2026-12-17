use super::*;
use crate::handoff;
use iface_event::Attribute;

pub(super) fn instructions(role: Role) -> &'static str {
    match role {
        Role::Facade => "Save the original message, and reply with the transferred input projection.",
        Role::Inspector => "The work of starting up and checking for interrupts periodically, reporting to the steward and front end.",
        Role::Steward => {
            "You are the steward. Read the request and the assignment table. Select workers and a delivery mode for each new assignment. Return JSON only. For calculations, aggregation, merging, or sorting, use work.run_file to deliver a reusable program stream interface, for example {\"candidates\":[1],\"environment\":\"compute\",\"outputs\":[\"/requested/output/path\"],\"reason\":\"Compute over attachments and export results\"}. Deliver the result file this way even for short inputs. For scripts, executable repairs, or edits, use {\"candidates\":[1],\"environment\":\"program\",\"reason\":\"Deliver and verify the program\"}. Use general for display or conversation. Use IDs from the table. If the request names a worker, list only that worker. Otherwise list all qualified workers, or an empty array if a new role is needed. A sole candidate receives the assignment directly."
        }
        Role::Router => {
            "You are the router. Read the request and the candidates. Send follow-up questions to the original worker when possible. Include environment and reason in each decision. For aggregation, sorting, or merging inputs, use {\"choice\":1,\"environment\":\"compute\",\"outputs\":[\"/requested/output/path\"],\"reason\":\"Compute over bound inputs and export the result\"}. The worker must deliver a reusable program stream interface with work.run_file. Use program for scripts, repairs, or edits, and general for display or conversation. If no candidate fits, replace choice with {\"create\":{\"responsibility\":\"New agent role\"}} and keep the delivery mode and output paths. Return JSON only."
        }
        Role::Worker => include_str!("worker.md"),
    }
}
fn choice_index(value: &Json) -> Option<usize> {
    let number = value.as_u64()?;
    usize::try_from(number).ok()?.checked_sub(1)
}

const DELIVERY_PROMPT: &str = "In the original selection, declare environment: data computation uses compute, and list the required absolute file paths in outputs; delivery program uses program, other work uses general.";

fn delivery_mode(result: &Json) -> bool {
    match result["environment"].as_str() {
        Some("program" | "general") => true,
        Some("compute") => result.get("outputs").is_none_or(|paths| {
            paths.as_array().is_some_and(|v| {
                v.iter().all(|p| {
                    p.as_str()
                        .and_then(|s| s.strip_prefix('/'))
                        .is_some_and(valid_file_path)
                })
            })
        }),
        _ => false,
    }
}

fn steward_choices(decision: &Json, offered: &[OfferedWorker]) -> Result<Json, &'static str> {
    let choices = decision
        .get("candidates")
        .and_then(Json::as_array)
        .ok_or("Missing candidate list.")?;
    let mut candidates = Vec::new();
    let mut seen = alloc::collections::BTreeSet::new();
    for choice in choices {
        let worker = choice_index(choice)
            .and_then(|index| offered.get(index))
            .ok_or("The recommended worker is not listed in this assignment table.")?;
        if seen.insert(&worker.recipient) {
            candidates.push(json!({"number": candidates.len() + 1,
                "recipient": worker.recipient.to_string(), "responsibility": worker.responsibility}));
        }
    }
    Ok(json!({"candidates":candidates}))
}

fn decision(text: &str) -> Result<Json, String> {
    let mut starts = Vec::new();
    let mut first = None;
    let mut quoted = false;
    let mut escaped = false;
    for (offset, byte) in text.bytes().enumerate() {
        if quoted {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = false;
            }
        } else {
            match byte {
                b'"' if !starts.is_empty() => quoted = true,
                b'{' => starts.push(offset),
                b'}' if !starts.is_empty() => {
                    let start = starts.pop().unwrap();
                    if first.is_none_or(|(previous, _)| start < previous) {
                        first = Some((start, offset + 1));
                    }
                    if starts.is_empty() {
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    let (start, end) = first.ok_or("The decision does not contain a complete JSON object.")?;
    serde_json::from_str(&text[start..end]).map_err(|_| "The JSON format in the decision is incorrect.".into())
}
fn attr<'a>(e: &'a Event, n: &str) -> Option<&'a Value> {
    e.attributes.iter().find(|a| a.name == n).map(|a| &a.value)
}
pub(super) struct RoleHarness {
    pub desk: Arc<Desk>,
    pub role: Role,
    pub harness: Result<ModelHarness, String>,
}
impl Harness for RoleHarness {
    fn step(&self, input: Input) -> Result<Step, String> {
        let activity = input.caller.activity.clone();
        let result = self.advance(input);
        self.desk.outbound.finish(&activity, result)
    }
}
impl RoleHarness {
    fn advance(&self, mut input: Input) -> Result<Step, String> {
        let ready = if self.role == Role::Worker {
            self.prepare_worker(&mut input)?
        } else if let Some(event) = input.events.first_mut() {
            self.prepare(&input.caller, event)?
        } else {
            true
        };
        if ready {
            self.harness.as_ref().map_err(Clone::clone)?.step(input)
        } else {
            Ok(finished())
        }
    }
}

impl Desk {
    fn repair_pending(&self, event: &Event) -> Result<bool, String> {
        use iface_activity::{ActivityError, State, WaitCondition};
        use iface_event::Cause;
        let kind = event.kind.as_str();
        if !matches!(
            kind,
            "stream.code_missing" | "environment.missing" | "stream.fault"
        ) {
            return Ok(true);
        }
        let Some(Cause::Activity(child)) = &event.cause else {
            return Ok(false);
        };
        let activity = match self.activities.get_shared(child) {
            Ok(a) => a,
            Err(ActivityError::Unknown) => return Ok(false),
            Err(e) => return Err(err(e)),
        };
        // The outstanding wait is the work that can still justify a repair
        // after a delegation answered. Match its resource too: a child may
        // already have advanced to another missing binding or open exit.
        Ok(match (&activity.state, kind) {
            (State::Waiting(WaitCondition::Code { flow, edge }), "stream.code_missing") => {
                flow == &event.source
                    && matches!(attr(event, "fragment"), Some(Value::Bytes(bytes)) if bytes.as_slice() == edge.fragment.0)
                    && attr(event, "exit") == Some(&Value::U64(edge.number.into()))
            }
            (
                State::Waiting(WaitCondition::Binding { environment, name }),
                "environment.missing",
            ) => {
                environment == &event.source
                    && matches!(attr(event, "name"), Some(Value::Text(slot)) if slot == name)
            }
            (State::Waiting(WaitCondition::StreamFault { activity }), "stream.fault") => {
                activity == child
            }
            _ => false,
        })
    }
}

impl RoleHarness {
    fn prepare_worker(&self, input: &mut Input) -> Result<bool, String> {
        // A directed message starts in the member's normal environment. A file
        // delegation runs in a native activity whose environment is the private
        // working view, including for Linux children and resumed model turns.
        if input.events.is_empty() && input.results.is_empty() {
            let a = self
                .desk
                .activities
                .get(&input.caller.activity)
                .map_err(err)?;
            if let iface_activity::ResumeState::System { step: 0, saved } = a.resume
                && !saved.is_empty()
                && let Some(assignment) = &a.start.input
            {
                let (receipt, id, kind, source, related, time_ns, cause, attributes, content) =
                    serde_json::from_slice(&saved).map_err(err)?;
                if !self.accept_worker_event(&input.caller, assignment, receipt, &source)? {
                    return Ok(false);
                }
                let cause = Option::<(bool, ObjectId)>::map(cause, |(activity, id)| {
                    if activity {
                        iface_event::Cause::Activity(id)
                    } else {
                        iface_event::Cause::Event(id)
                    }
                });
                let mut wake = Event {
                    id,
                    kind,
                    source,
                    related,
                    time_ns,
                    attributes,
                    content,
                    cause,
                };
                set_delegation(&mut wake, assignment.clone());
                input.events.push(wake);
                return Ok(true);
            }
        }
        let receipt = input
            .events
            .first()
            .is_some_and(|e| matches!(&e.content, Value::Object(id) if id.kind == "web-input"));
        if let Some(e) = input.events.first_mut()
            && !self.prepare(&input.caller, e)?
        {
            return Ok(false);
        }
        if let Some(e) = input.events.first()
            && let Some(Value::Object(id)) = attr(e, "delegation")
        {
            let work: Assignment = self.desk.get(id)?;
            if let Some(view) = work.environment
                && view != input.environment
            {
                let member = self
                    .desk
                    .members
                    .with(|m| m.iter().find(|m| m.agent == input.caller.agent).cloned())
                    .ok_or("missing worker")?;
                let cause = e.cause.as_ref().map(|cause| match cause {
                    iface_event::Cause::Activity(id) => (true, id),
                    iface_event::Cause::Event(id) => (false, id),
                });
                let saved = serde_json::to_vec(&(
                    receipt,
                    &e.id,
                    &e.kind,
                    &e.source,
                    &e.related,
                    e.time_ns,
                    cause,
                    &e.attributes,
                    &e.content,
                ))
                .map_err(err)?;
                let worker = self
                    .desk
                    .activities
                    .create_with_attachment(
                        iface_activity::Start {
                            agent: input.caller.agent.clone(),
                            program: member.program.clone(),
                            environment: view,
                            input: Some(id.clone()),
                            cause: None,
                            parent: None,
                            resume: iface_activity::ResumeState::System { step: 0, saved },
                        },
                        Arc::new(iface_harness::TurnSlot::default()),
                    )
                    .map_err(err)?;
                self.desk.activities.delegate_to_executor(&worker);
                return Ok(false);
            }
            return self.accept_worker_event(&input.caller, id, receipt, &e.source);
        }
        Ok(true)
    }

    fn accept_worker_event(
        &self,
        caller: &CallContext,
        input: &ObjectId,
        receipt: bool,
        source: &ObjectId,
    ) -> Result<bool, String> {
        if receipt {
            if self.desk.linked("web-received", input)?.is_some() {
                return Ok(false);
            }
            self.desk.receive_work(caller, input)?;
        } else if source.kind == "display" {
            // A validated user interaction starts its own reply on this delegation.
            self.desk
                .link("web-interaction-input", &caller.activity, input)?;
        } else if self.desk.delegation_failed(input)? {
            return Ok(false);
        }
        Ok(true)
    }
}
impl Desk {
    fn assignment_text(
        &self,
        work: &Assignment,
        resumed: bool,
    ) -> Result<String, String> {
        let desk = self;
        let mut paths = Vec::new();
        let mut regions = Vec::new();
        for (index, file) in desk
            .records
            .message_files(&desk.chat, &work.message)
            .map_err(err)?
            .into_iter()
            .enumerate()
        {
            let path = format!("/{}", file.path);
            if let Some(view) = &work.environment
                && let iface_environment::FileEntry::File(binding) =
                    desk.env.lookup_file(view, &path).map_err(err)?
                && let iface_environment::Target::Region(region) = binding.target
            {
                let name = desk.attachment_name(view, index, &region)?;
                if desk.env.find(view, &name).is_ok() {
                    let length = desk
                        .file_metadata
                        .as_ref()
                        .map_or(region.length, |meta| meta.committed_len(&region));
                    regions.push(json!({"path":path, "region":name, "bytes":length}));
                }
            }
            paths.push(file.path);
        }
        let layout = if regions.is_empty() {
            String::new()
        } else {
            format!(
                "\nWritable area of the attachment (with file shared bytes): {}",
                Json::from(regions)
            )
        };
        let continuation = if resumed {
            " Reuse the tool calls and results from the original assignment, shown below."
        } else {
            ""
        };
        Ok(format!(
            ", original message {}.{continuation}{}\n{}\nWork Environment {}, Attachment Path {}{layout}",
            work.message.to_string(),
            work.instruction,
            desk.original(&work.message)?,
            work.environment
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default(),
            Json::from(paths)
        ))
    }
}

impl RoleHarness {
    fn steward_summary(&self, ticket: &ObjectId, t: &Ticket) -> Result<Option<String>, String> {
        let desk = &self.desk;
        let mut members = desk.workers()?;
        let total = members.len();
        let recipients: Vec<_> = members.iter().map(|(m, _)| m.agent.clone()).collect();
        let assignments = desk
            .records
            .recipient_assignments(&desk.chat, &recipients)
            .map_err(err)?;
        // Keep the default worker, prior recipients of this message and the
        // steward's choices visible even in a chat with many retired tasks.
        let default = desk.member(Role::Worker)?.agent;
        let previous = desk.current(&t.message)?.map(|handoff| handoff.recipient);
        members.sort_by_cached_key(|(m, _)| {
            core::cmp::Reverse((
                previous.as_ref() == Some(&m.agent),
                m.agent == default,
                facade::candidate(&t.candidates, &m.agent),
                assignments.get(&m.agent).map(|load| load.last_position),
            ))
        });
        members.truncate(12);
        let roster: Vec<_> = members.iter().map(|(m, _)| OfferedWorker {
            recipient: m.agent.clone(),
            responsibility: m.duty.clone(),
        }).collect();
        // Numbered choices must keep the identities shown to this particular
        // model call, even if another assignment creates or deletes a worker.
        let saved = desk.ordered(&t.message, || {
            let mut live: Ticket = desk.get(ticket)?;
            if live.stage != Stage::Steward || !desk.eligible(&live, ticket)? {
                return Ok(None);
            }
            if live.offered.is_empty() && !roster.is_empty() {
                live.offered.clone_from(&roster);
                desk.put(ticket, &live, &[&live.message])?;
            }
            Ok(Some(live.offered))
        })?;
        let Some(offered) = saved else {
            return Ok(None);
        };
        let mut candidates = Vec::new();
        for (m, _) in &members {
            let Some(index) = offered.iter().position(|w| w.recipient == m.agent) else {
                continue;
            };
            let unused = RecipientAssignments::default();
            let load = assignments.get(&m.agent).unwrap_or(&unused);
            let active: Vec<_> = load.active_inputs.iter().map(ToString::to_string).collect();
            let history: Vec<_> = load.recent_subjects.iter().map(|(message, subject)|
                json!({"message": message.to_string(), "subject": subject})).collect();
            // Only callable bindings can carry a tool document. Listing all
            // bindings would also capture the trial's mounted files for writing.
            let mut tools: Vec<_> = desk
                .env
                .interface_bindings(&m.environment)
                .map_err(err)?
                .into_iter()
                .filter(|row| row.doc.is_some())
                .map(|row| row.binding.name)
                .collect();
            let tool_count = tools.len();
            tools.truncate(8);
            candidates.push(json!({"number":index+1,"recipient":m.agent.to_string(),"responsibility":offered[index].responsibility,"environment":m.environment.to_string(),
                        "tools":tools,"tool_count":tool_count,"active_inputs":active,"active_count":load.active_count,"history":history,"assignment_count":load.assignment_count}));
        }
        let original = desk.original(&t.message)?;
        Ok(Some(format!(
            "User message {}\n{original}\n{}\nAvailable workers: {total}. The following assignments list the workers related to this message and their recent assignments. \nAssignment and backlog\n{}\nSteward candidates\n{}",
            t.message.to_string(),
            t.reason,
            Json::Array(candidates),
            t.candidates
        )))
    }

    fn prepare(&self, caller: &CallContext, e: &mut Event) -> Result<bool, String> {
        let desk = &self.desk;
        let (source, summary) = match self.role {
            Role::Router | Role::Steward => {
                let Value::Object(ticket) = &e.content else {
                    return Ok(false);
                };
                if ticket.kind != "web-route" || e.source != desk.member(Role::Facade)?.agent {
                    return Ok(false);
                }
                let t: Ticket = desk.get(ticket)?;
                let stage = if self.role == Role::Steward {
                    Stage::Steward
                } else {
                    Stage::Router
                };
                if t.stage != stage || !desk.eligible(&t, ticket)? {
                    return Ok(false);
                }
                agent_base::timing::mark(
                    "route.message",
                    ticket.random as u64,
                    t.message.random as u64,
                );
                desk.timing(
                    &t.message,
                    if self.role == Role::Steward {
                        "steward-start"
                    } else {
                        "router-start"
                    },
                );
                let summary = if self.role == Role::Router {
                    let original = desk.original(&t.message)?;
                    let candidates = t
                        .candidates
                        .get("candidates")
                        .and_then(Json::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    format!(
                        "{}\n{original}\n{}\nWorker and Backlog\n{}\nSteward Candidates\n{}",
                        t.message.to_string(),
                        t.reason,
                        serde_json::to_string(candidates).map_err(err)?,
                        t.candidates
                    )
                } else {
                    let Some(summary) = self.steward_summary(ticket, &t)? else {
                        return Ok(false);
                    };
                    summary
                };
                desk.timing(
                    &t.message,
                    if self.role == Role::Router {
                        "router-prepared"
                    } else {
                        "steward-prepared"
                    },
                );
                (ticket.clone(), summary)
            }
            Role::Worker => {
                if let Value::Object(id) = &e.content
                    && id.kind == "web-input"
                {
                    let work: Assignment = desk.get(id)?;
                    if work.recipient != caller.agent
                        || e.source != desk.member(Role::Facade)?.agent
                        || desk.current(&work.message)?.as_ref().map(|h| &h.input) != Some(id)
                    {
                        return Ok(false);
                    }
                    if desk.linked("web-received", id)?.is_some() {
                        return Ok(false);
                    }
                    agent_base::timing::mark(
                        "worker.message",
                        id.random as u64,
                        work.message.random as u64,
                    );
                    (id.clone(), self.desk.assignment_text(&work, false)?)
                } else if e.source.kind == "display" {
                    let Some(Value::U64(version)) = attr(e, "version") else {
                        return Ok(false);
                    };
                    let rev = ObjectVersion {
                        id: e.source.clone(),
                        version: *version,
                    };
                    let Some(source) = desk.display_input(&rev)? else {
                        return Ok(false);
                    };
                    let display = desk.displays.read_version(&rev).map_err(err)?;
                    if display.owner != caller.agent {
                        return Ok(false);
                    }
                    let Some(Value::Text(operation)) = attr(e, "operation") else {
                        return Ok(false);
                    };
                    let content = match &e.content {
                        Value::Bytes(b) => serde_json::from_slice(b).unwrap_or_else(|_| {
                            model_harness::values_json(core::slice::from_ref(&e.content))[0].clone()
                        }),
                        Value::Text(s) => {
                            serde_json::from_str(s).unwrap_or_else(|_| Json::String(s.clone()))
                        }
                        v => model_harness::values_json(core::slice::from_ref(v))[0].clone(),
                    };
                    let revision = wire_revision(&rev);
                    let work: Assignment = desk.get(&source)?;
                    desk.timing(&work.message, "interaction");
                    desk.trace("interaction",|| json!({"activity":caller.activity.to_string(),"recipient":caller.agent.to_string(),"revision":revision,"operation":operation,"content":content}));
                    let assignment = self.desk.assignment_text(&work, true)?;
                    (
                        source,
                        format!(
                            "{assignment}\n user operates {operation} in the display {revision}, content {content}. Answer the user."
                        ),
                    )
                } else {
                    let Some(id) = handoff::for_event(desk.store.as_ref(), e)? else {
                        return Ok(false);
                    };
                    let work: Assignment = desk.get(&id)?;
                    if work.recipient != caller.agent
                        || desk.current(&work.message)?.as_ref().map(|h| &h.input) != Some(&id)
                    {
                        return Ok(false);
                    }
                    if desk.delegation_failed(&id)? || !desk.repair_pending(e)? {
                        return Ok(false);
                    }
                    if e.kind == "stream.code_missing" {
                        desk.timing(&work.message, "code-miss");
                    }
                    if e.kind == "environment.missing" {
                        desk.timing(&work.message, "binding-miss");
                    }
                    // Another assignment may have used this worker's context since
                    // this event was emitted. Name the work being resumed in the
                    // same turn as the event, including its original repair details.
                    let assignment = self.desk.assignment_text(&work, true)?;
                    let wake = model_harness::event_summary(e);
                    (id, format!("{assignment}\n{wake}"))
                }
            }
            Role::Facade | Role::Inspector => return Err("role has no model".into()),
        };
        set_delegation(e, source);
        e.content = Value::Bytes(serde_json::to_vec(&json!({"summary":summary})).map_err(err)?);
        Ok(true)
    }
}

fn set_delegation(event: &mut Event, source: ObjectId) {
    event.attributes.retain(|attr| attr.name != "delegation");
    event.attributes.push(Attribute {
        name: "delegation".into(),
        value: Value::Object(source),
    });
}

pub(super) struct RoleObserver {
    pub desk: Arc<Desk>,
    pub role: Role,
    pub history: worker_history::WorkerHistory,
}
impl Observer for RoleObserver {
    fn wake_parts(&self, source: &ObjectId, summary: String) -> Vec<Part> {
        if self.role == Role::Worker {
            worker_history::assignment_parts(source, summary)
        } else {
            vec![Part::Text(summary)]
        }
    }

    fn complete_tool(
        &self,
        caller: &CallContext,
        source: &ObjectId,
        kernel: Option<&str>,
        result: Result<Vec<Value>, CallError>,
    ) -> Result<Vec<Value>, CallError> {
        if self.role == Role::Worker && kernel == Some(compute::RUN_FILE.name) {
            return self.desk.finish_file_run(caller, source, result);
        }
        if self.role == Role::Worker && kernel == Some(compute::COMPUTE.name) {
            self.desk
                .recorded_scalar(source, caller, result.is_ok())
                .map_err(CallError::Failed)?;
        }
        result
    }

    fn missing_delivery(&self, source: &ObjectId) -> Result<Option<String>, String> {
        if self.role != Role::Worker {
            return Ok(None);
        }
        self.desk.missing_computed_file(source)
    }

    fn prepare_view(
        &self,
        source: &ObjectId,
        view: &mut iface_context::ContextView,
    ) -> Result<(), String> {
        if self.role == Role::Worker {
            self.history
                .focus(self.desk.contexts.as_ref(), view, source, || {
                    let work: Assignment = self.desk.get(source)?;
                    self.desk.assignment_text(&work, true)
                })?;
            // Show the actual outstanding publications while the worker can
            // still call tools, including the turn immediately before a stop.
            if let Some(hint) = self.desk.file_delivery_hint(source)? {
                use iface_context::{OpenSegment, Part, Segment, SegmentKind};
                view.segments.insert(
                    0,
                    Segment::Open(OpenSegment {
                        kind: SegmentKind::System,
                        parts: vec![Part::Text(hint)],
                    }),
                );
            }
        }
        Ok(())
    }

    fn accepts_event(
        &self,
        caller: &CallContext,
        source: &ObjectId,
        event: &Event,
    ) -> Result<bool, String> {
        if self.role == Role::Worker && !self.desk.repair_pending(event)? {
            return Ok(false);
        }
        if self.role != Role::Worker || !self.desk.delegation_failed(source)? {
            return Ok(true);
        }
        Ok(self
            .desk
            .linked("web-interaction-input", &caller.activity)?
            .as_ref()
            == Some(source))
    }

    fn returned(&self, source: &ObjectId, tool: &str) {
        if self.role != Role::Worker || !matches!(tool, "stream.edit" | "env.bind") {
            return;
        }
        let Ok(work) = self.desk.get::<Assignment>(source) else {
            return;
        };
        if tool == "stream.edit" {
            self.desk.timing(&work.message, "code-fill");
        } else if self
            .desk
            .stamps
            .with(|s| s.contains(&(work.message.clone(), "binding-miss")))
        {
            self.desk.timing(&work.message, "binding-fill");
        }
    }
    fn origin(&self, _: &CallContext, e: &Event) -> Result<ObjectId, String> {
        match attr(e, "delegation") {
            Some(Value::Object(id)) => Ok(id.clone()),
            _ => Err("wake has no delegation".into()),
        }
    }
    fn observe(
        &self,
        caller: &CallContext,
        source: &ObjectId,
        notice: Notice<'_>,
    ) -> Result<(), String> {
        if self.role == Role::Worker {
            agent_base::timing::mark("worker.notice", source.random as u64, 0);
        }
        match notice {
            Notice::Request { id, .. } => self.request(caller, source, id),
            Notice::Call {
                name, arguments, ..
            } if self.role == Role::Worker => {
                if self.desk.trace_enabled {
                    self.desk.metrics.call(source, name);
                }
                self.tool_trace(source, name, None, |row| {
                    row["arguments"] = tool_audit::arguments(arguments);
                })
            }
            Notice::Result {
                id,
                name,
                success,
                values,
                text,
                ..
            } if self.role == Role::Worker => {
                if success {
                    self.created(caller, source, name, values)?;
                }
                self.tool_trace(source, name, Some((success, text)), |row| {
                    tool_audit::outcome(row, name, success, text);
                    if name == "native_run" && success {
                        tool_audit::native_coordinate(row, id, text);
                    }
                })
            }
            Notice::Finished(text) if self.role == Role::Worker => {
                self.desk.report(caller, source, text, true).map(|_| ())
            }
            Notice::Finished(text) => {
                let ticket: Ticket = self.desk.get(source)?;
                self.desk
                    .ordered(&ticket.message, || self.finish_route(caller, source, text))
            }
            Notice::Failed(reason) => self.failed(caller, source, reason),
            _ => Ok(()),
        }
    }
}

impl RoleObserver {
    fn request(
        &self,
        caller: &CallContext,
        source: &ObjectId,
        id: &ObjectId,
    ) -> Result<(), String> {
        let desk = &self.desk;
        if self.role == Role::Worker {
            handoff::bind(desk.store.as_ref(), &caller.activity, source)?;
        }
        agent_base::timing::mark("role.model", id.random as u64, source.random as u64);
        if !desk.trace_enabled {
            return Ok(());
        }
        let message = if self.role == Role::Worker {
            desk.metrics.start(source);
            desk.get::<Assignment>(source)?.message
        } else {
            let ticket: Ticket = desk.get(source)?;
            ticket.message
        };
        let mut row = json!({"role":self.role.name(),"agent":caller.agent.to_string(),"activity":caller.activity.to_string(),
            "cpu":(desk.current_cpu)(),"request":id.to_string(),"message":message.to_string()});
        row[if self.role == Role::Worker {
            "input"
        } else {
            "ticket"
        }] = source.to_string().into();
        desk.model_requested(id, &message, row);
        Ok(())
    }

    fn created(
        &self,
        caller: &CallContext,
        source: &ObjectId,
        tool: &str,
        values: &[Value],
    ) -> Result<(), String> {
        let desk = &self.desk;
        handoff::created(
            desk.store.as_ref(),
            desk.activities.as_ref(),
            Some(source),
            tool,
            values,
        )?;
        if desk.trace_enabled && tool == "stream.submit" {
            desk.metrics.segment(source);
        }
        if desk.trace_enabled
            && tool == "env.create"
            && let [Value::Object(env)] = values
        {
            desk.subscribe(
                &caller.agent,
                Some("environment.missing"),
                ObjectScope::Source(env.clone()),
                Delivery::Inbox,
            )?;
        }
        Ok(())
    }

    fn tool_trace(
        &self,
        source: &ObjectId,
        tool: &str,
        result: Option<(bool, &str)>,
        audit: impl FnOnce(&mut Json),
    ) -> Result<(), String> {
        if !self.desk.trace_enabled {
            return Ok(());
        }
        let work: Assignment = self.desk.get(source)?;
        let mut row =
            json!({"tool":tool,"input":source.to_string(),"message":work.message.to_string()});
        if self.desk.audit_tools {
            audit(&mut row);
        }
        if let Some((success, text)) = result {
            row["success"] = success.into();
            if !success && !self.desk.audit_tools {
                row["detail"] = text.chars().take(180).collect::<String>().into();
            }
            self.desk.trace("tool", || row);
        } else {
            self.desk.trace("tool-call", || row);
        }
        Ok(())
    }

    fn failed(&self, caller: &CallContext, source: &ObjectId, reason: &str) -> Result<(), String> {
        let desk = &self.desk;
        if self.role == Role::Worker {
            desk.discard_pending_computation(caller, source)?;
            if desk.trace_enabled {
                let work: Assignment = desk.get(source)?;
                desk.trace("failure", || json!({"agent":caller.agent.to_string(),"message":work.message.to_string(),"input":source.to_string(),"reason":reason}));
            }
            let visible = facade::public_reason(reason);
            // Preserve this code across the asynchronous handoff. The facade
            // must reach the same decision from mail and from activity state.
            let stored = if facade::closes_request(reason) {
                reason
            } else {
                desk.report(caller, source, visible, false)?;
                visible
            };
            desk.put(&key("web-failure", source), &stored, &[source])?;
            desk.outbound.send(
                caller,
                desk.member(Role::Facade)?.agent,
                Value::Object(source.clone()),
            );
            Ok(())
        } else {
            let mut ticket: Ticket = desk.get(source)?;
            desk.trace("failure", || json!({"agent":caller.agent.to_string(),"message":ticket.message.to_string(),"ticket":source.to_string(),"reason":reason}));
            let stage = if self.role == Role::Steward {
                Stage::Steward
            } else {
                Stage::Router
            };
            if ticket.stage != stage {
                return Ok(());
            }
            let message = ticket.message.clone();
            desk.ordered(&message, || {
                ticket = desk.get(source)?;
                if ticket.stage != stage {
                    return Ok(());
                }
                let visible = facade::public_reason(reason);
                if facade::closes_request(reason) {
                    return desk.end_decision(source, &mut ticket, visible);
                }
                if matches!(
                    reason,
                    model_harness::EMPTY_MODEL_REPLY
                        | model_harness::UNEXPECTED_TOOL_REPLY
                        | "InvalidResponse"
                ) {
                    desk.retry_decision(caller, source, &mut ticket, self.role, visible)
                } else {
                    desk.backlog(source, &mut ticket, visible)
                }
            })
        }
    }
    fn finish_route(
        &self,
        caller: &CallContext,
        source: &ObjectId,
        text: &str,
    ) -> Result<(), String> {
        let desk = &self.desk;
        let mut t: Ticket = desk.get(source)?;
        desk.timing(
            &t.message,
            if self.role == Role::Steward {
                "steward-finished"
            } else {
                "router-finished"
            },
        );
        let stage = if self.role == Role::Steward {
            Stage::Steward
        } else {
            Stage::Router
        };
        if t.stage != stage || !desk.eligible(&t, source)? {
            return Ok(());
        }
        let mut result = match decision(text) {
            Ok(result) => result,
            Err(reason) => return desk.retry_decision(caller, source, &mut t, self.role, &reason),
        };
        if self.role == Role::Steward {
            let candidates = match steward_choices(&result, &t.offered) {
                Ok(candidates) => candidates,
                Err(reason) => {
                    return desk.retry_decision(caller, source, &mut t, self.role, reason);
                }
            };
            let direct = t.expected.is_none()
                && result.get("create").is_none()
                && candidates["candidates"]
                    .as_array()
                    .is_some_and(|c| c.len() == 1);
            if direct && !delivery_mode(&result) {
                return desk.retry_decision(caller, source, &mut t, self.role, DELIVERY_PROMPT);
            }
            t.offered.clear();
            t.candidates = candidates;
            // Recovery and reassignment retain the router even if only one
            // candidate survived. A new task uses the steward's actual choice.
            t.stage = if t.expected.is_none()
                && result.get("create").is_none()
                && let Some([only]) = t.candidates["candidates"].as_array().map(Vec::as_slice)
            {
                t.decision = json!({
                    "recipient": only["recipient"],
                    "reason": result.get("reason").and_then(Json::as_str).or_else(|| only["responsibility"].as_str()),
                    "environment": result.get("environment").and_then(Json::as_str),
                    "outputs": result.get("outputs")
                });
                Stage::Direct
            } else {
                Stage::Router
            };
            t.decision_retries = 0;
            t.deadline_ns = desk.role_deadline();
        } else {
            if !delivery_mode(&result) {
                return desk.retry_decision(caller, source, &mut t, self.role, DELIVERY_PROMPT);
            }
            if result.get("recipient").is_some()
                || (result.get("choice").is_some() == result.get("create").is_some())
            {
                return desk.retry_decision(caller, source, &mut t, self.role, "Please select a candidate number or declare a new responsibility.");
            }
            if let Some(choice) = result.get("choice") {
                let selected = choice_index(choice)
                    .and_then(|i| t.candidates.get("candidates")?.get(i)?.get("recipient"));
                let Some(recipient) = selected else {
                    return desk.retry_decision(
                        caller,
                        source,
                        &mut t,
                        self.role,
                        "Candidate number is invalid.",
                    );
                };
                result["recipient"] = recipient.clone();
            }
            t.decision = result;
            t.stage = Stage::Selected;
        }
        desk.put(source, &t, &[&t.message])?;
        desk.outbound.send(
            caller,
            desk.member(Role::Facade)?.agent,
            Value::Object(source.clone()),
        );
        Ok(())
    }
}

impl Desk {
    fn delegation_failed(&self, input: &ObjectId) -> Result<bool, String> {
        Ok(read::<String>(self.store.as_ref(), &key("web-failure", input))?.is_some())
    }

    pub fn drain_notices(&self) -> Result<(), String> {
        let agents = self.members.with(|m| m.clone());
        for agent in agents.iter().filter(|a| a.role != Role::Facade) {
            loop {
                let batch = self.events.drain(&agent.agent, Delivery::Inbox, 64);
                if batch.is_empty() {
                    break;
                }
                for e in batch {
                    if e.kind == "environment.missing"
                        && let Some(input) = handoff::for_event(self.store.as_ref(), &e)?
                    {
                        let work: Assignment = self.get(&input)?;
                        if work.recipient == agent.agent {
                            self.timing(&work.message, "binding-miss");
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod decision_tests {
    use super::*;

    #[test]
    fn numbered_choices_use_the_roster_seen_by_the_steward() {
        let a = ObjectId {
            kind: "agent".into(),
            random: 4,
        };
        let b = ObjectId {
            kind: "agent".into(),
            random: 33,
        };
        let ids = [
            OfferedWorker { recipient: a.clone(), responsibility: "Analyze".into() },
            OfferedWorker { recipient: b.clone(), responsibility: "Archive".into() },
        ];
        let result = steward_choices(
            &json!({"candidates":[2,1,2]}),
            &ids,
        )
        .unwrap();
        assert_eq!(result["candidates"][0]["recipient"], b.to_string());
        assert_eq!(result["candidates"][1]["recipient"], a.to_string());
        assert_eq!(result["candidates"].as_array().unwrap().len(), 2);
        for selection in [
            json!(0),
            json!(3),
            json!("agent_ffffffffffffffffffffffffffffffff"),
            json!(-1),
            json!("2"),
            json!({"recipient":a.to_string()}),
        ] {
            assert!(steward_choices(&json!({"candidates":[selection]}), &ids).is_err());
        }
        assert_eq!(choice_index(&json!(2)), Some(1));
        assert_eq!(choice_index(&json!(0)), None);
    }

    #[test]
    fn first_balanced_object_can_be_surrounded_by_prose_or_any_fence() {
        let payload = r#"{"recipient":"agent","detail":{"text":"a } \" { b"}}"#;
        for text in [
            format!("Instruction \n `` `JSON\n{payload}\n` `` \n ends"),
            format!("First check the candidate: {payload}, the rest please ignore."),
            format!("{payload}\n{{\"other\":true}}"),
            format!("Reference unbalanced {{ followed by {payload}"),
            format!("~~~whatever\n{payload}\n~~~"),
        ] {
            assert_eq!(
                decision(&text).unwrap(),
                serde_json::from_str::<Json>(payload).unwrap()
            );
        }
        for text in ["", " \n", "```JSON\n```", "{wrong}", "{\"recipient\":"] {
            assert!(decision(text).is_err());
        }
    }
}
