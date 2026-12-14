use super::*;
use iface_activity::{ActivityError, EndState, State};
use iface_object::ObjectError;

pub(super) const RETRY_NS: u64 = 30_000_000_000;
const ROLE_TIMEOUT_NS: u64 = 660_000_000_000;
pub(super) const MAX_BACKLOG_RETRIES: u8 = 2;
const MAX_ASSIGNMENTS: usize = 3;

pub(super) struct Facade(pub Arc<Desk>);
impl Harness for Facade {
    fn step(&self, input: Input) -> Result<Step, String> {
        self.0.outbound.root_step(&input.caller.activity, || {
            self.receive(&input.caller, input.events)
        })
    }
}

impl Facade {
    fn receive(&self, caller: &CallContext, events: Vec<Event>) -> Result<(), String> {
        for event in events {
            if self.0.inspector_event(&event)? {
                self.0.repair(caller, &event)?;
                continue;
            }
            let Value::Object(id) = event.content else {
                continue;
            };
            match id.kind.as_str() {
                "web-route" => {
                    let ticket: Ticket = self.0.get(&id)?;
                    self.0.ordered(&ticket.message, || {
                        self.0.route_result(caller, &id, &event.source)
                    })?;
                }
                "web-report" => self.0.project(&id, &event.source)?,
                "web-input" => {
                    let work: Assignment = self.0.get(&id)?;
                    self.0
                        .ordered(&work.message, || self.0.failed(caller, &id, &event.source))?;
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl Desk {
    // Order timeouts, late decisions and reassignment for the same message.
    // The carrier can park on this queue while the current writer does I/O.
    pub(super) fn ordered<T>(
        &self,
        message: &ObjectId,
        work: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let lane = &self.route_writers[message.random as usize % self.route_writers.len()];
        let _turn = lane.enter(Some(&*self.route_wait));
        work()
    }
    pub(super) fn route(
        &self,
        caller: &CallContext,
        message: &ObjectId,
        expected: Option<ObjectId>,
        reason: &str,
    ) -> Result<(), String> {
        let ticket = self.batch(|| self.stage_route(message, expected, reason, None))?;
        self.outbound.send(
            caller,
            self.member(Role::Steward)?.agent,
            Value::Object(ticket),
        );
        Ok(())
    }
    pub(super) fn stage_route(
        &self,
        message: &ObjectId,
        expected: Option<ObjectId>,
        reason: &str,
        addressed: Option<&ObjectId>,
    ) -> Result<ObjectId, String> {
        let id = self.new_id("web-route")?;
        let (stage, candidates, decision) = match addressed {
            Some(agent) => {
                let selection = json!({"recipient":agent.to_string(),"worker_declares":true});
                (Stage::Direct, json!({"candidates":[&selection]}), selection)
            }
            None => (Stage::Steward, Json::Null, Json::Null),
        };
        let ticket = Ticket {
            message: message.clone(),
            expected,
            candidates,
            decision,
            stage,
            reason: reason.into(),
            available: Vec::new(),
            deadline_ns: self.role_deadline(),
            decision_retries: 0,
            offered: Vec::new(),
            backlog_retries: 0,
        };
        self.put(&id, &ticket, &[message])?;
        self.put(&key("web-current-route", message), &id, &[message, &id])?;
        Ok(id)
    }
    pub(super) fn send_route(&self, id: &ObjectId, to: Role) -> Result<(), String> {
        // A browser submission has no sending Harness activity.
        self.host.send(
            &self.member(Role::Facade)?.agent,
            &self.member(to)?.agent,
            None,
            Value::Object(id.clone()),
        )?;
        Ok(())
    }
    pub fn eligible(&self, ticket: &Ticket, id: &ObjectId) -> Result<bool, String> {
        Ok(
            self.linked("web-current-route", &ticket.message)?.as_ref() == Some(id)
                && self.current(&ticket.message)?.map(|h| h.input) == ticket.expected,
        )
    }
    fn live_worker(&self, member: Member) -> Result<Option<(Member, u64)>, String> {
        match self.store.latest_version(&member.agent) {
            Ok(_) => {}
            Err(ObjectError::NotFound) => return Ok(None),
            Err(e) => return Err(err(e)),
        }
        match self.store.latest_version(&member.environment) {
            Ok(version) => Ok(Some((member, version))),
            Err(ObjectError::NotFound) => Ok(None),
            Err(e) => Err(err(e)),
        }
    }
    pub(super) fn named_worker(&self, id: &ObjectId) -> Result<Option<Member>, String> {
        let member = self.members.with(|members| {
            members
                .iter()
                .find(|member| member.role == Role::Worker && &member.agent == id)
                .cloned()
        });
        let Some(member) = member else { return Ok(None) };
        // Recheck both live objects at assignment, including after a direct ticket was staged.
        Ok(self.live_worker(member)?.map(|(worker, _)| worker))
    }
    pub fn workers(&self) -> Result<Vec<(Member, u64)>, String> {
        let mut available = Vec::new();
        for member in self
            .members
            .with(|m| m.clone())
            .into_iter()
            .filter(|m| m.role == Role::Worker)
        {
            if let Some(live) = self.live_worker(member)? {
                available.push(live);
            }
        }
        available.sort_by(|a, b| a.0.agent.cmp(&b.0.agent));
        Ok(available)
    }
    pub(super) fn availability(&self) -> Result<Vec<(ObjectId, u64)>, String> {
        Ok(self
            .workers()?
            .into_iter()
            .map(|(m, v)| (m.agent, v))
            .collect())
    }
    // A retry from the backlog would submit another decision for the same input.
    pub(super) fn end_decision(
        &self,
        id: &ObjectId,
        t: &mut Ticket,
        reason: &str,
    ) -> Result<(), String> {
        if !self.eligible(t, id)? {
            return Ok(());
        }
        let link = self.status_handoff(t)?;
        t.stage = Stage::Exhausted;
        t.reason = reason.into();
        self.put(id, t, &[&t.message])?;
        self.status_line(&link, reason.into(), true)
    }
    pub fn backlog(&self, id: &ObjectId, t: &mut Ticket, reason: &str) -> Result<(), String> {
        if !self.eligible(t, id)? || matches!(t.stage, Stage::Backlog | Stage::Exhausted) {
            return Ok(());
        }
        let link = self.status_handoff(t)?;
        let exhausted = t.defer(self.clock.now_ns());
        t.reason = reason.into();
        t.available = self.availability()?;
        self.put(id, t, &[&t.message])?;
        self.trace("backlog", || {
            json!({"message":t.message.to_string(),"ticket":id.to_string(),
            "retry":t.backlog_retries,"exhausted":exhausted,"reason":reason})
        });
        let text = if exhausted {
            format!("No retries remain for this assignment. Request closed. {reason}")
        } else {
            format!("Message has entered the pending assignment queue, will retry in 30 seconds. {reason}")
        };
        self.status_line(&link, text, exhausted)
    }
    pub(super) fn role_deadline(&self) -> u64 {
        self.clock.now_ns().saturating_add(ROLE_TIMEOUT_NS)
    }

    // While no worker owns the message, the facade owns its queue notices.
    // This keeps progress and the final failure in ordinary, replayable handoff order.
    fn status_handoff(&self, t: &mut Ticket) -> Result<Handoff, String> {
        if let Some(current) = self.current(&t.message)? {
            return Ok(current);
        }
        let facade = self.member(Role::Facade)?;
        let input = self.create_input(Assignment {
            message: t.message.clone(),
            recipient: facade.agent.clone(),
            instruction: "Report task assignment progress".into(),
            environment: None,
            subscriptions: Vec::new(),
        })?;
        let link = Handoff {
            message: t.message.clone(),
            input: input.clone(),
            recipient: facade.agent,
        };
        if let Err(error) = self.records.replace_handoff(None, link.clone())
            && self
                .records
                .handoff_for_input(&input)
                .map_err(err)?
                .as_ref()
                != Some(&link)
        {
            self.objects.delete(&input).map_err(err)?;
            return Err(err(error));
        }
        t.expected = Some(input);
        Ok(link)
    }

    fn status_line(&self, link: &Handoff, text: String, done: bool) -> Result<(), String> {
        let output = self
            .outputs
            .write_output(
                None,
                TextOutput {
                    text: text.clone(),
                    displays: Vec::new(),
                },
            )
            .map_err(err)?;
        let kind = if done {
            ProjectionKind::Reply
        } else {
            ProjectionKind::Progress
        };
        self.records
            .project_version(VersionedProjection {
                handoff: link.clone(),
                kind: kind.clone(),
                content: output.clone(),
            })
            .map_err(err)?;
        if done {
            self.link("web-replied", &link.input, &output.id)?;
            self.pending_pins.with(|pins| pins.remove(&link.input));
        }
        self.emit(Update::Projection {
            message: link.message.clone(),
            output,
            kind,
            text,
            displays: Vec::new(),
        });
        Ok(())
    }

    pub(super) fn retry_decision(
        &self,
        caller: &CallContext,
        id: &ObjectId,
        t: &mut Ticket,
        role: Role,
        reason: &str,
    ) -> Result<(), String> {
        if !self.eligible(t, id)? {
            return Ok(());
        }
        if !t.correct_decision(reason) {
            return self.backlog(id, t, reason);
        }
        self.restart_ticket(caller, t, role)
    }

    pub(super) fn restart_ticket(
        &self,
        caller: &CallContext,
        t: &mut Ticket,
        role: Role,
    ) -> Result<(), String> {
        // A new ticket identity prevents a late response from the expired request being accepted.
        let next = self.new_id("web-route")?;
        t.stage = if role == Role::Steward {
            t.offered.clear();
            Stage::Steward
        } else {
            Stage::Router
        };
        t.deadline_ns = self.role_deadline();
        self.put(&next, t, &[&t.message])?;
        self.link("web-current-route", &t.message, &next)?;
        let facade = self.member(Role::Facade)?.agent;
        // The facade forwards a correction. Otherwise a role with a full inbox
        // could suspend the only root that can make room for its next ticket.
        let target = if caller.agent == facade {
            self.member(role)?.agent
        } else {
            facade
        };
        self.outbound.send(caller, target, Value::Object(next));
        Ok(())
    }

    fn forward_ticket(
        &self,
        caller: &CallContext,
        role: Role,
        id: &ObjectId,
    ) -> Result<(), String> {
        self.outbound
            .send(caller, self.member(role)?.agent, Value::Object(id.clone()));
        Ok(())
    }

    pub(super) fn route_result(
        &self,
        caller: &CallContext,
        id: &ObjectId,
        from: &ObjectId,
    ) -> Result<(), String> {
        let mut t: Ticket = self.get(id)?;
        if !self.eligible(&t, id)? {
            return Ok(());
        }
        match t.stage {
            Stage::Steward
                if t.decision_retries > 0 && &self.member(Role::Steward)?.agent == from =>
            {
                self.forward_ticket(caller, Role::Steward, id)
            }
            Stage::Router
                if &self.member(Role::Steward)?.agent == from
                    || (t.decision_retries > 0 && &self.member(Role::Router)?.agent == from) =>
            {
                self.forward_ticket(caller, Role::Router, id)
            }
            Stage::Candidates if &self.member(Role::Steward)?.agent == from => {
                t.stage = Stage::Router;
                t.deadline_ns = self.role_deadline();
                t.decision_retries = 0;
                self.put(id, &t, &[&t.message])?;
                self.forward_ticket(caller, Role::Router, id)
            }
            Stage::Selected if &self.member(Role::Router)?.agent == from => {
                self.assign_selected(caller, id, &mut t)
            }
            Stage::Direct
                if from == &self.member(Role::Steward)?.agent
                    || from == &self.member(Role::Facade)?.agent =>
            {
                self.assign_selected(caller, id, &mut t)
            }
            _ => Ok(()),
        }
    }

    fn assign_selected(
        &self,
        caller: &CallContext,
        id: &ObjectId,
        t: &mut Ticket,
    ) -> Result<(), String> {
        let selected = t
            .decision
            .get("recipient")
            .and_then(Json::as_str)
            .and_then(ObjectId::parse);
        let mut recipient = match selected.as_ref().filter(|id| candidate(&t.candidates, id)) {
            Some(id) => self.named_worker(id)?,
            None => None,
        };
        if t.stage == Stage::Selected
            && t.decision.get("recipient").is_none()
            && let Some(duty) = t
                .decision
                .pointer("/create/responsibility")
                .and_then(Json::as_str)
                .filter(|s| !s.trim().is_empty())
        {
            recipient =
                Some(self.create_member(Role::Worker, self.member(Role::Worker)?.program, duty)?);
        }
        let Some(recipient) = recipient else {
            if t.stage == Stage::Direct {
                // The selected worker vanished after the decision was published.
                t.candidates = json!({"candidates":[]});
            }
            return self.retry_decision(
                caller,
                id,
                t,
                Role::Router,
                "The selected worker is not in the available candidates.",
            );
        };
        self.timing(&t.message, "routed");
        let compute = t.decision.get("environment").and_then(Json::as_str) == Some("compute");
        if compute && self.streams.is_none() {
            return Err("This calculation delivery requires program stream service".into());
        }
        let mut trial = self.work_environment(caller, &recipient, &t.message)?;
        let mut instruction = t
            .decision
            .get("reason")
            .and_then(Json::as_str)
            .unwrap_or(&recipient.duty)
            .to_string();
        if t.decision.get("worker_declares") == Some(&Json::Bool(true)) {
            trial.require_worker_declaration();
            instruction.push_str("\nThis is a direct named delegation. First use work.declare_delivery to declare the delivery method. When computing results on input data, select compute, list the result file, execute with work.run_file and export from the area; use work.compute for pure numerical values. For other tasks, select ordinary.");
        }
        if compute {
            let paths = t.decision["outputs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Json::as_str)
                .map(String::from)
                .collect();
            trial.use_compute_environment(paths)?;
            instruction.push_str("\nCompute delegate. Use work.compute to return the register when only numerical values are delivered. Call work.run_file(name, source, path, capacity) directly when needing result files. Read the original bytes by the area name in the attachment, write the actual output to the provided work_result area, and r8 returns the number of bytes. Each result file is exported by a successfully executed interface; the same interface can be called again with changed inputs. No output buffer needs to be created, and no additional file writing is required.");
        }
        let Some(input) = trial.handoff(
            &t.message,
            &recipient.agent,
            instruction,
            t.expected.as_ref(),
        )?
        else {
            return Ok(());
        };
        if self.trace_enabled {
            self.metrics.ready(&input, self.clock.now_ns());
        }
        t.stage = Stage::Assigned;
        self.put(id, t, &[&t.message, &input])?;
        self.timing(&t.message, "handoff");
        self.trace("handoff",|| json!({"message":t.message.to_string(),"recipient":recipient.agent.to_string(),"input":input.to_string(),"environment": t.decision.get("environment"),"compute_delivery":compute}));
        self.outbound
            .send(caller, recipient.agent, Value::Object(input));
        Ok(())
    }
    fn failed(
        &self,
        caller: &CallContext,
        input: &ObjectId,
        from: &ObjectId,
    ) -> Result<(), String> {
        let work: Assignment = self.get(input)?;
        let Some(link) = self.current(&work.message)? else {
            return Ok(());
        };
        if &work.recipient != from || &link.input != input {
            return Ok(());
        }
        let reason: String = self.get(&key("web-failure", input))?;
        self.reassign(caller, &link, &reason)
    }
    pub(super) fn reassign(
        &self,
        caller: &CallContext,
        link: &Handoff,
        reason: &str,
    ) -> Result<(), String> {
        let terminal = closes_request(reason);
        let reason = public_reason(reason);
        // A later wake of the same worker can fail after it delivered the answer.
        if self.linked("web-replied", &link.input)?.is_some()
            || read::<ObjectVersion>(
                self.store.as_ref(),
                &key("web-delegation-answer", &link.input),
            )?
            .is_some()
        {
            return Ok(());
        }
        if let Some(id) = self.linked("web-current-route", &link.message)? {
            let pending: Ticket = self.get(&id)?;
            if pending.expected.as_ref() == Some(&link.input) {
                return Ok(());
            }
        }
        if terminal {
            return self.status_line(link, reason.into(), true);
        }
        let entries = self.records.entries(&self.chat).map_err(err)?;
        let facade = self.member(Role::Facade)?.agent;
        let attempts = entries
            .iter()
            .filter(|entry| {
                matches!(entry, ConversationEntry::Handoff(h)
            if h.message == link.message && h.recipient != facade)
            })
            .count();
        if attempts >= MAX_ASSIGNMENTS {
            return self.status_line(
                link,
                format!(
                    "The reassignment of roles has reached the upper limit, and this request has ended. {}",
                    reason
                ),
                true,
            );
        }
        let previous = entries.iter().rev().find_map(|row| match row {
            ConversationEntry::Output(p) if p.handoff == *link => Some(&p.content),
            _ => None,
        });
        let mut reason = format!(
            "Old input {}, worker Agent {}. {}",
            link.input.to_string(),
            link.recipient.to_string(),
            reason
        );
        if let Some(revision) = previous {
            let output = self.outputs.read_output(revision).map_err(err)?;
            reason.push_str(&format!(
                " Recently output {}@{}: {}",
                revision.id.to_string(),
                revision.version,
                output.text.chars().take(512).collect::<String>()
            ));
        }
        self.status_line(
            link,
            "The interruption has been taken over, existing progress has been preserved, and the task is being reallocated.".into(),
            false,
        )?;
        self.route(caller, &link.message, Some(link.input.clone()), &reason)
    }
    pub fn report(
        &self,
        caller: &CallContext,
        input: &ObjectId,
        text: &str,
        done: bool,
    ) -> Result<Option<ObjectVersion>, String> {
        self.report_inner(caller, input, text, done, false)
    }
    pub fn receive_work(&self, caller: &CallContext, input: &ObjectId) -> Result<(), String> {
        self.report_inner(caller, input, "The task has been received and is being processed.", false, true)
            .map(|_| ())
    }
    fn report_inner(
        &self,
        caller: &CallContext,
        input: &ObjectId,
        text: &str,
        done: bool,
        receipt: bool,
    ) -> Result<Option<ObjectVersion>, String> {
        if done && text.trim().is_empty() {
            return Err("The model did not return any content that can be displayed.".into());
        }
        let work: Assignment = self.get(input)?;
        if work.recipient != caller.agent
            || self.current(&work.message)?.as_ref().map(|h| &h.input) != Some(input)
        {
            return Ok(None);
        }
        let previous: Option<LiveOutput> = read(
            self.store.as_ref(),
            &key("web-live-output", &caller.activity),
        )?;
        if previous.as_ref().is_some_and(|state| state.finished) {
            return Ok(None);
        }
        let display: Option<Link> = read(self.store.as_ref(), &key("web-input-display", input))?;
        let links = display
            .filter(|_| done)
            .map(|d| vec![d.display()])
            .unwrap_or_default();
        let content = TextOutput {
            text: text.into(),
            displays: links,
        };
        // A missing binding or open stream exit can resume the same delegation
        // on another activity. Its new result revises the delegation answer.
        // A subsequent user interaction has an independent answer of its own.
        let answer = key("web-delegation-answer", input);
        let delegation_answer = done
            && self
                .linked("web-interaction-input", &caller.activity)?
                .as_ref()
                != Some(input);
        let canonical: Option<ObjectVersion> = if delegation_answer {
            read(self.store.as_ref(), &answer)?
        } else {
            None
        };
        if let Some(rev) = &canonical
            && self.outputs.read_output(rev).map_err(err)? == content
        {
            return Ok(None);
        }
        let base = canonical.or_else(|| {
            previous.map(|p| ObjectVersion {
                id: p.id,
                version: p.version,
            })
        });
        let report = self.new_id("web-report")?;
        let output = self.batch(|| {
            let output: ObjectVersion = self
                .outputs
                .write_output(base.as_ref(), content)
                .map_err(err)?;
            if delegation_answer {
                self.put(&answer, &output, &[input, &output.id])?;
            }
            self.put(
                &report,
                &Report {
                    input: input.clone(),
                    from: caller.agent.clone(),
                    output: output.clone(),
                    finished: done,
                },
                &[input, &output.id],
            )?;
            // A later write or notification can fail after the report already exists.
            self.pending_reports.written(&report);
            self.put(
                &key("web-live-output", &caller.activity),
                &LiveOutput {
                    id: output.id.clone(),
                    version: output.version,
                    finished: done,
                },
                &[&output.id, input],
            )?;
            if receipt {
                self.put(
                    &key("web-received", input),
                    &caller.activity,
                    &[input, &caller.activity],
                )?;
            }
            Ok(output)
        })?;
        if done {
            self.trace("reply",|| json!({"activity":caller.activity.to_string(),"input":input.to_string(),"output":wire_revision(&output)}));
        }
        self.outbound.send(
            caller,
            self.member(Role::Facade)?.agent,
            Value::Object(report),
        );
        Ok(Some(output))
    }
    pub(super) fn project(&self, id: &ObjectId, from: &ObjectId) -> Result<(), String> {
        let report: Report = self.get(id)?;
        if &report.from != from || (report.finished && self.linked("web-projected", id)?.is_some())
        {
            return Ok(());
        }
        let Some(link) = self.records.handoff_for_input(&report.input).map_err(err)? else {
            return Ok(());
        };
        self.ordered(&link.message, || self.project_handoff(id, &report, &link))
    }

    fn project_handoff(
        &self,
        id: &ObjectId,
        report: &Report,
        link: &Handoff,
    ) -> Result<(), String> {
        if link.recipient != report.from || self.current(&link.message)?.as_ref() != Some(link) {
            self.pending_reports.projected(id);
            return Ok(());
        }
        let revision = &report.output;
        let output = self.outputs.read_output(revision).map_err(err)?;
        let kind = if report.finished {
            ProjectionKind::Reply
        } else {
            ProjectionKind::Progress
        };
        let message = link.message.clone();
        // Recovered outbox entries can arrive in another order. The highest
        // visible version of this output remains authoritative.
        let already = self
            .records
            .projected_version(&self.chat, &revision.id)
            .map_err(err)?;
        if already.is_some_and(|version| version > revision.version) {
            self.pending_reports.projected(id);
            return Ok(());
        }
        if report.finished {
            let start = agent_base::timing::now();
            let pinned = self.pin_reply_files(link);
            if start != 0 {
                agent_base::timing::at(
                    start,
                    "artifact.facade",
                    message.random as u64,
                    agent_base::timing::now().saturating_sub(start),
                );
            }
            if let Err(reason) = pinned {
                self.trace("artifact-error", || {
                    json!({"message":message.to_string(),
                    "input":report.input.to_string(), "reason":reason})
                });
                // Inspection will retry this report against the same input.
                return Ok(());
            }
        }
        // Inspection can replay the same report while the facade handles the
        // original wake. Only the caller that appends the row publishes it.
        let projection = if already != Some(revision.version)
            && self
                .records
                .project_version_once(VersionedProjection {
                    handoff: link.clone(),
                    kind: kind.clone(),
                    content: revision.clone(),
                })
                .map_err(err)?
        {
            Some(Update::Projection {
                message: message.clone(),
                output: revision.clone(),
                kind,
                text: output.text,
                displays: output.displays.clone(),
            })
        } else {
            None
        };
        let selection = if report.finished {
            let selection = self.batch(|| {
                self.link("web-replied", &report.input, id)?;
                let mut selection = None;
                if let Some(display) = output.displays.first() {
                    let announced = key(
                        &format!("web-selected-{}", display.revision.version),
                        &display.revision.id,
                    );
                    if read::<ObjectId>(self.store.as_ref(), &announced)?.is_none() {
                        selection = Some(self.save_selection(Some(display.revision.clone()))?);
                        self.put(&announced, &report.input, &[&report.input])?;
                    }
                }
                self.link("web-delivered", &report.input, &report.output.id)?;
                self.link("web-projected", id, &report.output.id)?;
                Ok(selection)
            })?;
            agent_base::timing::mark("reply.committed", id.random as u64, message.random as u64);
            selection
        } else {
            None
        };
        if report.finished || projection.is_some() {
            self.pending_reports.projected(id);
        }
        // A client can request the files as soon as it sees the reply.
        if let Some(update) = projection {
            self.emit(update);
        }
        if let Some(update) = selection {
            self.emit(update);
            self.timing(&message, "current");
        }
        Ok(())
    }
    pub(super) fn select(&self, revision: Option<ObjectVersion>) -> Result<(), String> {
        self.emit(self.save_selection(revision)?);
        Ok(())
    }
    fn save_selection(&self, revision: Option<ObjectVersion>) -> Result<Update, String> {
        let display = match revision {
            Some(revision) => {
                self.displays
                    .select(&self.chat, revision.clone())
                    .map_err(err)?;
                let title = read::<String>(
                    self.store.as_ref(),
                    &key(&format!("web-title-{}", revision.version), &revision.id),
                )?
                .unwrap_or_else(|| "Show".into());
                Some(DisplayLink { revision, title })
            }
            None => {
                self.displays.clear_selection(&self.chat).map_err(err)?;
                None
            }
        };
        Ok(Update::Current { display })
    }
}

impl Ticket {
    fn correct_decision(&mut self, reason: &str) -> bool {
        if self.decision_retries != 0 {
            return false;
        }
        self.decision_retries += 1;
        self.reason = format!("The last decision was invalid. {reason} Please provide a JSON object again.");
        true
    }
    fn defer(&mut self, now: u64) -> bool {
        let exhausted = self.backlog_retries >= MAX_BACKLOG_RETRIES;
        self.stage = if exhausted {
            Stage::Exhausted
        } else {
            Stage::Backlog
        };
        self.deadline_ns = now.saturating_add(RETRY_NS);
        exhausted
    }
    pub(super) fn resume_backlog(&mut self) -> bool {
        if self.stage != Stage::Backlog || self.backlog_retries >= MAX_BACKLOG_RETRIES {
            return false;
        }
        self.backlog_retries += 1;
        self.stage = Stage::Steward;
        self.decision_retries = 0;
        self.candidates = Json::Null;
        self.decision = Json::Null;
        true
    }
    pub(super) fn timer_due(&self, now: u64) -> bool {
        match self.stage {
            // Older tickets have no deadline. A saved monotonic deadline can also
            // refer to a previous boot. Both are eligible for recovery immediately.
            Stage::Backlog => now >= self.deadline_ns || self.deadline_ns - now > RETRY_NS,
            Stage::Steward | Stage::Router => {
                now >= self.deadline_ns || self.deadline_ns - now > ROLE_TIMEOUT_NS
            }
            _ => false,
        }
    }
}
pub(super) fn candidate(candidates: &Json, agent: &ObjectId) -> bool {
    candidates
        .get("candidates")
        .and_then(Json::as_array)
        .is_some_and(|rows| {
            rows.iter().any(|row| {
                row.get("recipient")
                    .and_then(Json::as_str)
                    .and_then(ObjectId::parse)
                    .as_ref()
                    == Some(agent)
            })
        })
}

// Both activity inspection and worker mail reach this decision. Match only
// stable failure codes, never the visible text or the failed tool's output.
pub(super) fn closes_request(reason: &str) -> bool {
    matches!(
        reason,
        model_harness::MODEL_OUTCOME_UNKNOWN | model_harness::MODEL_REQUEST_REJECTED
    )
}

pub(super) fn public_reason(reason: &str) -> &'static str {
    // Stored failures may contain either a code or its public description.
    // Reassignment and inspection use the same allowlist across boots.
    const KNOWN: &[(&[&str], &str)] = &[
        (
            &["OutputLimit"],
            "Model output has reached the maximum length limit and could not complete the response.",
        ),
        (
            &["ContentFiltered"],
            "The model service's content filtering has stopped the response.",
        ),
        (
            &["InvalidResponse", "incomplete model reply"],
            "The response format returned by the model is invalid.",
        ),
        (
            &["model round limit"],
            "The maximum number of model processing rounds has been reached.",
        ),
        (
            &["consecutive tool failure limit"],
            "Tool call failed consecutively.",
        ),
        (
            &["Transport"],
            "Model service connection interrupted or timeout.",
        ),
        (
            &[model_harness::MODEL_REQUEST_REJECTED],
            "The model service rejected the request.",
        ),
        (
            &[model_harness::MODEL_OUTCOME_UNKNOWN],
            "The model request was sent, but its outcome is unknown. This turn will not be retried automatically.",
        ),
        (&["QueueFull"], "The model request queue is full."),
        (&["Cancelled"], "The model request was canceled."),
        (&[], model_harness::EMPTY_MODEL_REPLY),
        (&[], model_harness::UNEXPECTED_TOOL_REPLY),
        (&[], "Activity has been canceled"),
        (&[], "Assigned agent was deleted"),
    ];
    KNOWN
        .iter()
        .find_map(|&(codes, public)| {
            (reason == public || codes.contains(&reason)).then_some(public)
        })
        .unwrap_or("This processing failed and the response could not be completed.")
}

pub(super) fn interrupted(state: Result<State, ActivityError>) -> Option<String> {
    match state {
        Ok(State::Ended(EndState::Failed(reason))) => Some(reason),
        Ok(State::Ended(EndState::Cancelled)) => Some("Activity has been canceled".into()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iface_activity::WaitCondition;
    fn ticket() -> Ticket {
        Ticket {
            message: ObjectId {
                kind: "message".into(),
                random: 5,
            },
            expected: None,
            stage: Stage::Router,
            reason: String::new(),
            candidates: Json::Null,
            decision: Json::Null,
            available: Vec::new(),
            deadline_ns: 10,
            decision_retries: 0,
            offered: Vec::new(),
            backlog_retries: 0,
        }
    }

    #[test]
    fn invalid_recipient_has_one_correction_and_backlog_has_a_finite_timer() {
        let mut ticket = ticket();
        let worker = ObjectId {
            kind: "agent".into(),
            random: 7,
        };
        let other = ObjectId {
            kind: "agent".into(),
            random: 8,
        };
        ticket.candidates = json!({"candidates":[{"recipient":worker.to_string()}]});
        assert!(candidate(&ticket.candidates, &worker));
        assert!(!candidate(&ticket.candidates, &other));
        assert!(!ticket.timer_due(9));
        assert!(ticket.timer_due(10));
        let mut now = 10;
        for attempt in 0..=MAX_BACKLOG_RETRIES {
            assert!(ticket.correct_decision("承接者不在候选中"));
            assert!(ticket.reason.contains("承接者不在候选中"));
            assert!(!ticket.correct_decision("同一个错误"));
            let exhausted = ticket.defer(now);
            assert_eq!(exhausted, attempt == MAX_BACKLOG_RETRIES);
            assert!(!ticket.timer_due(now + RETRY_NS - 1));
            now += RETRY_NS;
            assert_eq!(ticket.timer_due(now), !exhausted);
            assert_eq!(ticket.resume_backlog(), !exhausted);
            assert!(!ticket.resume_backlog());
        }
        assert_eq!(ticket.stage, Stage::Exhausted);
        assert_eq!(ticket.backlog_retries, MAX_BACKLOG_RETRIES);
        for reason in ["InvalidResponse", "OutputLimit", "ContentFiltered"] {
            assert_ne!(public_reason(reason), public_reason("unknown"));
            assert!(public_reason(reason).is_ascii());
        }
    }

    #[test]
    fn inspect_preserves_waiters_and_recovers_interrupted_assignments() {
        let resource = ObjectId {
            kind: "model-request".into(),
            random: 9,
        };
        assert_eq!(
            interrupted(Ok(State::Waiting(WaitCondition::Model(resource)))),
            None
        );
        assert_eq!(interrupted(Ok(State::Ready)), None);
        assert_eq!(interrupted(Err(ActivityError::Unknown)), None);
        assert_eq!(
            interrupted(Ok(State::Ended(EndState::Failed("failure".into())))),
            Some("failure".into())
        );
    }
}
