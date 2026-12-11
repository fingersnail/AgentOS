use super::*;
use agent_base::sync::ThreadLock;
use alloc::collections::BTreeMap;
use iface_event::Cause;
use iface_object::ObjectError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
enum Gap {
    Project,
    Route,
    Ticket(ObjectId, Stage),
    Deliver(ObjectId),
    Reassign(ObjectId, String),
}
#[derive(Serialize, Deserialize)]
struct Finding {
    subject: ObjectId,
    gap: Gap,
}

pub(super) struct PendingReports(ThreadLock<BTreeSet<ObjectId>>);

impl PendingReports {
    pub(super) fn new() -> Self {
        Self(ThreadLock::new(BTreeSet::new()))
    }

    pub(super) fn written(&self, id: &ObjectId) {
        self.0.with(|pending| pending.insert(id.clone()));
    }

    pub(super) fn projected(&self, id: &ObjectId) {
        self.0.with(|pending| pending.remove(id));
    }

    fn snapshot(&self) -> Vec<ObjectId> {
        self.0.with(|pending| pending.iter().cloned().collect())
    }
}

pub(super) struct Inspector(pub Arc<Desk>);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspection_retries_only_unacknowledged_reports() {
        let reports = PendingReports::new();
        let first = ObjectId {
            kind: "web-report".into(),
            random: 1,
        };
        let second = ObjectId {
            kind: "web-report".into(),
            random: 2,
        };
        reports.written(&first);
        let sweep = reports.snapshot();
        reports.written(&second);
        reports.projected(&first);
        assert_eq!(sweep, [first]);
        assert_eq!(reports.snapshot(), [second]);
    }
}

impl Harness for Inspector {
    fn step(&self, input: Input) -> Result<Step, String> {
        self.0
            .outbound
            .root_step(&input.caller.activity, || self.scan(&input))
    }
}

impl Inspector {
    fn scan(&self, input: &Input) -> Result<(), String> {
        let desk = &self.0;
        let boot = input
            .events
            .iter()
            .any(|e| e.source == desk.chat && matches!(&e.content, Value::Text(s) if s == "start"));
        let expired = input
            .events
            .iter()
            .any(|e| e.kind == iface_event::TIMER_EXPIRED && e.source == input.caller.agent);
        if !boot && !expired {
            return Ok(());
        }
        desk.trace("inspection", || json!({"agent":input.caller.agent.to_string(),"activity":input.caller.activity.to_string(),"boot":boot}));
        let mut awaiting_projection = BTreeSet::new();
        let entries = desk.records.entries(&desk.chat).map_err(err)?;
        for id in desk.pending_reports.snapshot() {
            let report: Report = desk.get(&id)?;
            // Progress is acknowledged by its published conversation revision.
            // Finished reports also select a display and mark the input replied.
            let projected = if report.finished {
                desk.linked("web-projected", &id)?.is_some()
            } else {
                entries.iter().any(|entry| {
                    matches!(entry, ConversationEntry::Output(p)
                    if p.handoff.input == report.input && p.content.id == report.output.id
                        && p.content.version >= report.output.version)
                })
            };
            if projected {
                desk.pending_reports.projected(&id);
            } else {
                if report.finished {
                    awaiting_projection.insert(report.input);
                }
                desk.notify(
                    &input.caller,
                    Finding {
                        subject: id,
                        gap: Gap::Project,
                    },
                )?;
            }
        }
        // Entries are in commit order. Use one conversation snapshot for the
        // whole sweep. Recipients recheck findings against the live handoff.
        let mut handoffs = BTreeMap::new();
        for entry in &entries {
            if let ConversationEntry::Handoff(link) = entry {
                handoffs.insert(&link.message, link);
            }
        }
        for row in &entries {
            if let ConversationEntry::Original { message, .. } = row
                && let Some(gap) = desk.gap(&message.id, handoffs.get(&message.id).copied())?
            {
                if matches!(&gap, Gap::Reassign(input, _) | Gap::Deliver(input) if awaiting_projection.contains(input))
                {
                    continue;
                }
                desk.notify(
                    &input.caller,
                    Finding {
                        subject: message.id.clone(),
                        gap,
                    },
                )?;
            }
        }
        Ok(())
    }
}

impl Desk {
    fn gap(&self, message: &ObjectId, current: Option<&Handoff>) -> Result<Option<Gap>, String> {
        if let Some(link) = current
            && self.linked("web-replied", &link.input)?.is_some()
        {
            return Ok(None);
        }
        if let Some(id) = self.linked("web-current-route", message)? {
            let ticket: Ticket = self.get(&id)?;
            if current.map(|h| &h.input) == ticket.expected.as_ref() {
                let needs_delivery = match ticket.stage {
                    Stage::Backlog => {
                        ticket.timer_due(self.clock.now_ns())
                            || self.availability()? != ticket.available
                    }
                    Stage::Steward | Stage::Router => ticket.timer_due(self.clock.now_ns()),
                    Stage::Candidates | Stage::Selected | Stage::Direct => true,
                    Stage::Assigned | Stage::Exhausted => false,
                };
                return Ok(needs_delivery.then_some(Gap::Ticket(id, ticket.stage)));
            }
        }
        let Some(link) = current else {
            return Ok(Some(Gap::Route));
        };
        if matches!(
            self.store.latest_version(&link.recipient),
            Err(ObjectError::NotFound)
        ) {
            return Ok(Some(Gap::Reassign(
                link.input.clone(),
                "Assigned agent was deleted".into(),
            )));
        }
        let Some(activity) = self.linked("web-received", &link.input)? else {
            return Ok(Some(Gap::Deliver(link.input.clone())));
        };
        let state = self.activities.get(&activity).map(|a| a.state);
        Ok(facade::interrupted(state).map(|reason| Gap::Reassign(link.input.clone(), reason)))
    }

    fn notify(&self, caller: &CallContext, finding: Finding) -> Result<(), String> {
        let content = Value::Bytes(serde_json::to_vec(&finding).map_err(err)?);
        self.outbound
            .send(caller, self.member(Role::Facade)?.agent, content);
        Ok(())
    }

    pub fn inspector_event(&self, event: &Event) -> Result<bool, String> {
        Ok(matches!(event.cause, Some(Cause::Activity(_)))
            && event.source == self.member(Role::Inspector)?.agent)
    }

    pub fn record_repair(&self, caller: &CallContext, e: &Event, subject: &ObjectId) {
        if let Some(Cause::Activity(cause)) = &e.cause {
            self.trace("inspection-repair", || json!({"event":e.id.to_string(),"cause":cause.to_string(),
                "activity":caller.activity.to_string(),"recipient":caller.agent.to_string(),"subject":subject.to_string()}));
        }
    }

    pub fn repair(&self, caller: &CallContext, event: &Event) -> Result<(), String> {
        let Value::Bytes(bytes) = &event.content else {
            return Ok(());
        };
        let finding: Finding = serde_json::from_slice(bytes).map_err(err)?;
        let subject = finding.subject.clone();
        if let Some(Cause::Activity(cause)) = &event.cause {
            self.trace("inspection-message", || {
                json!({"event":event.id.to_string(),"cause":cause.to_string(),
                "recipient":Role::Facade.name(),"subject":subject.to_string(),"gap":finding.gap})
            });
        }
        if finding.gap == Gap::Project {
            let report: Report = self.get(&subject)?;
            self.project(&subject, &report.from)?;
            self.record_repair(caller, event, &subject);
            return Ok(());
        }
        self.ordered(&subject, || self.repair_finding(caller, event, finding))
    }

    fn repair_finding(
        &self,
        caller: &CallContext,
        event: &Event,
        Finding { subject, gap }: Finding,
    ) -> Result<(), String> {
        // A normal delivery or another scan can complete the work in transit.
        if gap != Gap::Project
            && self
                .gap(&subject, self.current(&subject)?.as_ref())?
                .as_ref()
                != Some(&gap)
        {
            return Ok(());
        }
        match gap {
            Gap::Project => unreachable!(),
            Gap::Route => self.route(caller, &subject, None, "Resume routing the original message")?,
            Gap::Ticket(id, stage) => match stage {
                Stage::Backlog => {
                    let mut ticket: Ticket = self.get(&id)?;
                    if ticket.resume_backlog() {
                        self.restart_ticket(caller, &mut ticket, Role::Steward)?;
                    }
                }
                Stage::Steward | Stage::Router => {
                    let mut ticket: Ticket = self.get(&id)?;
                    self.backlog(&id, &mut ticket, "Timed out waiting for an assignment decision.")?;
                }
                Stage::Candidates => {
                    self.route_result(caller, &id, &self.member(Role::Steward)?.agent)?
                }
                Stage::Direct => {
                    self.route_result(caller, &id, &self.member(Role::Facade)?.agent)?
                }
                Stage::Selected => {
                    self.route_result(caller, &id, &self.member(Role::Router)?.agent)?
                }
                _ => return Ok(()),
            },
            Gap::Deliver(input) => {
                let work: Assignment = self.get(&input)?;
                self.outbound
                    .send(caller, work.recipient, Value::Object(input));
            }
            Gap::Reassign(input, reason) => {
                if let Some(link) = self.current(&subject)?
                    && link.input == input
                {
                    self.reassign(caller, &link, &reason)?;
                }
            }
        }
        self.record_repair(caller, event, &subject);
        Ok(())
    }
}
