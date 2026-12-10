use super::*;
use alloc::{format, vec};
use iface_environment::{Invocation, StreamInvocation};
use iface_event::{
    ActivityPublication, ActivityPublicationWait, Attribute, CandidateSink, CapacityNotice, Cause,
    Event, MESSAGE_KIND,
};

pub(super) struct Request {
    pub caller: ObjectId,
    recipient: Option<ObjectId>,
    caller_agent: u128,
    subscriptions: Option<Arc<dyn iface_event::AgentSubscriptions>>,
    returns: Vec<ValueType>,
    pub result: Option<Result<Vec<Value>, CallError>>,
    capacity: Option<CapacityNotice>,
}

impl Request {
    fn end_interest(&mut self) -> Option<ObjectId> {
        let recipient = self.recipient.take()?;
        if let Some(graph) = self.subscriptions.take() {
            graph.change(recipient.random, self.caller_agent, false);
        }
        Some(recipient)
    }
}

type RequestGroups = BTreeMap<ObjectId, BTreeSet<ObjectId>>;

// A lone request is its own caller and recipient index. On overlap, move it
// into the ordinary indexes under the same lock, retaining its graph edge.
#[derive(Default)]
pub(super) struct Requests {
    one: Option<(ObjectId, Request)>,
    rows: BTreeMap<ObjectId, Request>,
    callers: RequestGroups,
    recipients: RequestGroups,
}

impl Requests {
    pub(super) fn len(&self) -> usize {
        self.rows.len() + usize::from(self.one.is_some())
    }

    pub(super) fn get(&self, id: &ObjectId) -> Option<&Request> {
        match &self.one {
            Some((key, row)) => (key == id).then_some(row),
            None => self.rows.get(id),
        }
    }

    fn get_mut(&mut self, id: &ObjectId) -> Option<&mut Request> {
        match &mut self.one {
            Some((key, row)) => (key == id).then_some(row),
            None => self.rows.get_mut(id),
        }
    }

    fn next_after(&self, previous: Option<&ObjectId>) -> Option<(&ObjectId, &Request)> {
        use core::ops::Bound::{Excluded, Unbounded};
        if let Some((id, row)) = &self.one {
            return Some((id, row));
        }
        previous.and_then(|id| self.rows.range((Excluded(id), Unbounded)).next())
            .or_else(|| self.rows.first_key_value())
    }

    fn index(&mut self, id: ObjectId, row: Request) {
        self.callers.entry(row.caller.clone()).or_default().insert(id.clone());
        if let Some(recipient) = &row.recipient {
            self.recipients.entry(recipient.clone()).or_default().insert(id.clone());
        }
        self.rows.insert(id, row);
    }

    fn insert(&mut self, id: ObjectId, row: Request) {
        if let Some((previous_id, previous)) = self.one.take() {
            self.index(previous_id, previous);
        } else if self.rows.is_empty() {
            self.one = Some((id, row));
            return;
        }
        self.index(id, row);
    }

    fn unindex(groups: &mut RequestGroups, owner: &ObjectId, id: &ObjectId) {
        if let Some(group) = groups.get_mut(owner) {
            group.remove(id);
            if group.is_empty() {
                groups.remove(owner);
            }
        }
    }

    fn remove(&mut self, id: &ObjectId) -> Option<Request> {
        if let Some((key, _)) = &self.one {
            if key != id {
                return None;
            }
            let (_, mut row) = self.one.take()?;
            row.end_interest();
            return Some(row);
        }
        let mut row = self.rows.remove(id)?;
        Self::unindex(&mut self.callers, &row.caller, id);
        if let Some(recipient) = row.end_interest() {
            Self::unindex(&mut self.recipients, &recipient, id);
        }
        Some(row)
    }

    fn only_for(&self, recipient: &ObjectId, id: &ObjectId) -> bool {
        if let Some((key, row)) = &self.one {
            return key == id && row.recipient.as_ref() == Some(recipient);
        }
        self.recipients.get(recipient).is_some_and(|ids| ids.len() == 1 && ids.contains(id))
    }

    fn recipient_ids(&self, recipient: &ObjectId) -> impl Iterator<Item = &ObjectId> {
        self.one.as_ref().filter(|(_, r)| r.recipient.as_ref() == Some(recipient))
            .map(|(id, _)| id).into_iter()
            .chain(self.recipients.get(recipient).into_iter().flatten())
    }
}

impl EnvironmentState {
    fn finish_request(&mut self, id: &ObjectId, result: Result<Vec<Value>, CallError>) -> bool {
        let Some(request) = self.requests.get_mut(id) else { return false };
        if request.result.is_some() {
            return false;
        }
        request.result = Some(result);
        request.capacity = None;
        if let Some(recipient) = request.end_interest() {
            Requests::unindex(&mut self.requests.recipients, &recipient, id);
        }
        true
    }
}

impl<L: Locked<EnvironmentState> + Send + Sync + 'static> EnvironmentComponent<L> {
    pub(crate) fn recipient_deleted(&self, recipient: &ObjectId) {
        let ready = self.state.with(|s| {
            // A provider lookup started before deletion must not repopulate the live cache.
            s.target_delete_epoch = s.target_delete_epoch.wrapping_add(1);
            s.live_targets.remove(recipient);
            let ids: Vec<_> = s.requests.recipient_ids(recipient).cloned().collect();
            ids.into_iter().filter(|id| {
                s.finish_request(id, Err(CallError::Failed("receiving Agent was deleted".into())))
            }).collect::<Vec<_>>()
        });
        for id in ready {
            self.services.activities.signal(&WaitCondition::InterfaceReply(id));
        }
    }

    fn detach_caller(&self, caller: &ObjectId) {
        self.state.with(|s| {
            if let Some((id, _)) = s.requests.one.as_ref().filter(|(_, r)| &r.caller == caller) {
                s.requests.remove(&id.clone());
            } else if let Some(requests) = s.requests.callers.remove(caller) {
                for id in requests {
                    s.requests.remove(&id);
                }
            }
            if s.requests.len() == 0 {
                s.last_checked_request = None;
                s.requests_since_sweep = 0;
                self.watching_callers.store(false, Ordering::Release);
            }
        });
    }

    // The activity record is authoritative even when its terminal event was evicted.
    // A transient scheduler error does not invalidate outstanding requests.
    fn caller_ended(&self, caller: &ObjectId) -> Result<bool, iface_activity::ActivityError> {
        match self.services.activities.is_ended(caller) {
            Ok(ended) => Ok(ended),
            Err(iface_activity::ActivityError::Unknown) => Ok(true),
            Err(e) => Err(e),
        }
    }

    pub(super) fn check_reply_caller(&self, caller: &ObjectId, request: &ObjectId) {
        if self.watching_callers.load(Ordering::Acquire) && self.caller_ended(caller) == Ok(true) {
            self.remove_request(caller, request, false);
        }
    }

    pub(super) fn sweep_requests(&self) {
        if !self.watching_callers.load(Ordering::Acquire) {
            return;
        }
        // Pay for every arrival once, plus sixteen older requests per sweep.
        // The initial backlog bounds a single sweep even if producers continue.
        let budget = self.state.with(|s| {
            let arrivals = core::mem::take(&mut s.requests_since_sweep);
            arrivals.saturating_add(16).min(s.requests.len())
        });
        for _ in 0..budget {
            let next = self.state.with(|s| {
                let row = s.requests.next_after(s.last_checked_request.as_ref())?;
                let pair = (row.0.clone(), row.1.caller.clone());
                s.last_checked_request = Some(pair.0.clone());
                Some(pair)
            });
            let Some((request, caller)) = next else { break };
            self.check_reply_caller(&caller, &request);
        }
    }

    pub(super) fn remove_request(
        &self,
        caller: &ObjectId,
        id: &ObjectId,
        require_reply: bool,
    ) -> Option<Request> {
        self.state.with(|s| {
            let req = s.requests.get(id)?;
            if &req.caller != caller || (require_reply && req.result.is_none()) {
                return None;
            }
            let request = s.requests.remove(id)?;
            if s.requests.len() == 0 {
                s.last_checked_request = None;
                s.requests_since_sweep = 0;
                self.watching_callers.store(false, Ordering::Release);
            }
            Some(request)
        })
    }

    pub(super) fn request(
        &self,
        caller: &CallContext,
        recipient: Option<ObjectId>,
        returns: Vec<ValueType>,
    ) -> Result<ObjectId, CallError> {
        let id = self
            .new_id("interface-reply")
            .map_err(|e| CallError::Failed(format!("{e:?}")))?;
        let check_recipient = self.state.with(|s| {
            if s.requests.get(&id).is_some() {
                return Err(CallError::Failed("duplicate request ID".into()));
            }
            let check_recipient = recipient.as_ref().and_then(|agent| {
                (!s.live_targets.contains(agent)).then(|| agent.clone())
            });
            let subscriptions = recipient.as_ref().filter(|agent| agent.kind == "agent" && caller.agent.kind == "agent")
                .and_then(|_| self.services.activities.agent_subscriptions());
            if let (Some(graph), Some(callee)) = (&subscriptions, &recipient) {
                graph.change(callee.random, caller.agent.random, true);
            }
            s.requests.insert(
                id.clone(),
                Request {
                    caller: caller.activity.clone(),
                    caller_agent: caller.agent.random,
                    subscriptions,
                    recipient,
                    returns,
                    result: None,
                    capacity: None,
                },
            );
            s.requests_since_sweep = s.requests_since_sweep.saturating_add(1);
            self.watching_callers.store(true, Ordering::Release);
            Ok(check_recipient)
        })?;
        // Registration precedes the liveness check: a deletion on either side
        // completes this request, even if its binding snapshot predates deletion.
        if let Some(recipient) = check_recipient
            && let Err(error) = self.check_targets(BTreeSet::from([recipient]))
        {
            self.remove_request(&caller.activity, &id, false);
            return Err(CallError::Failed(format!("{error:?}")));
        }
        match self.caller_ended(&caller.activity) {
            Ok(false) => Ok(id),
            Ok(true) => {
                self.detach_caller(&caller.activity);
                Err(CallError::Failed("calling activity has ended".into()))
            }
            Err(e) => {
                self.remove_request(&caller.activity, &id, false);
                Err(CallError::Failed(format!("{e:?}")))
            }
        }
    }
    pub(crate) fn publish_event(
        &self,
        caller: &CallContext,
        event: Event,
    ) -> Result<CallOutcome, CallError> {
        match self
            .services
            .events
            .publish_activity(&event, None)
            .map_err(|e| CallError::Failed(format!("{e:?}")))?
        {
            ActivityPublication::Published(_) => {
                Ok(CallOutcome::Returned(vec![Value::Object(event.id)]))
            }
            ActivityPublication::AtCapacity => self.wait_to_publish(caller, event, None),
        }
    }

    /// The request owns the callback. Its weak references let caller retirement
    /// cancel the watch. Retrying after installation covers a dequeue between
    /// the original probe and capacity-watch registration.
    pub(super) fn retry_publication(
        &self,
        caller: &CallContext,
        request: &ObjectId,
        event: Arc<Event>,
        ack_on_publish: bool,
        candidates: Option<CandidateSink>,
    ) -> Result<(), CallError> {
        let state = Arc::downgrade(&self.state);
        let activities = Arc::downgrade(&self.services.activities);
        let events = Arc::downgrade(&self.services.events);
        let activity = caller.activity.clone();
        let pending = request.clone();
        let notify: CapacityNotice = Arc::new(move || {
            let (Some(state), Some(activities), Some(events)) =
                (state.upgrade(), activities.upgrade(), events.upgrade())
            else {
                return;
            };
            let Some(watch) = state.with(|s| s.requests.get(&pending)?.capacity.clone()) else {
                return;
            };
            match activities.get_shared(&activity) {
                Err(iface_activity::ActivityError::Unknown) => return,
                Ok(a) if matches!(a.state, iface_activity::State::Ended(_)) => return,
                _ => {}
            }
            let result = match events.retry_activity_publication(&event, &activity, &pending, &watch) {
                Ok(ActivityPublication::AtCapacity) => return,
                Ok(ActivityPublication::Published(found)) => {
                    if !found.is_empty()
                        && let Some(sink) = &candidates
                    {
                        sink(found);
                    }
                    ack_on_publish.then(|| Ok(vec![Value::Object(event.id.clone())]))
                }
                Err(e) => Some(Err(CallError::Failed(format!("{e:?}")))),
            };
            let signal = state.with(|s| {
                let Some(record) = s.requests.get_mut(&pending) else {
                    return false;
                };
                record.capacity = None;
                result.is_some_and(|result| s.finish_request(&pending, result))
            });
            if signal {
                activities.signal(&WaitCondition::InterfaceReply(pending.clone()));
            }
        });
        self.state.with(|s| {
            let record = s.requests.get_mut(request).ok_or(CallError::UnknownInterface)?;
            if record.result.is_none() {
                record.capacity = Some(notify.clone());
            }
            Ok(())
        })?;
        notify();
        Ok(())
    }

    pub(super) fn dispatch_call(
        &self,
        caller: &CallContext,
        interface: Interface,
        args: Vec<Value>,
    ) -> Result<Invocation, CallError> {
        if !arguments_match(&interface, &args) {
            return Err(CallError::InvalidArguments);
        }
        let returns = interface.signature.returns;
        let outcome = match interface.implementor {
            Implementor::Stream {
                flow,
                entry,
                environment,
            } => {
                return Ok(Invocation::Stream(StreamInvocation {
                    flow,
                    entry,
                    environment,
                    arguments: args,
                    returns,
                }));
            }
            Implementor::Kernel { name } => self.call_kernel(
                caller,
                Call {
                    name,
                    arguments: args,
                },
            )?,
            Implementor::Device(device) => {
                let mut arguments = vec![Value::Object(device)];
                arguments.extend(args);
                self.call_kernel(
                    caller,
                    Call {
                        name: "device.call".into(),
                        arguments,
                    },
                )?
            }
            Implementor::Agent(agent) => {
                return self.agent_call(caller, &agent, &interface.signature.parameters, returns, &mut args.into_iter());
            }
        };
        if let CallOutcome::Returned(values) = &outcome
            && !values.iter().map(value_type).eq(returns)
        {
            return Err(CallError::Failed(
                "interface return type differs from signature".into(),
            ));
        }
        Ok(Invocation::Outcome(outcome))
    }

    pub(super) fn agent_call(
        &self,
        caller: &CallContext,
        agent: &ObjectId,
        parameters: &[iface_environment::Parameter],
        returns: Vec<ValueType>,
        args: &mut dyn ExactSizeIterator<Item = Value>,
    ) -> Result<Invocation, CallError> {
        if args.len() != parameters.len() {
            return Err(CallError::InvalidArguments);
        }
        let mut attributes = Vec::with_capacity(3 + parameters.len());
        attributes.extend([
            Attribute { name: "request".into(), value: Value::Unit },
            Attribute { name: "recipient".into(), value: Value::Object(agent.clone()) },
            Attribute { name: "activity".into(), value: Value::Object(caller.activity.clone()) },
        ]);
        for (i, (value, parameter)) in args.zip(parameters).enumerate() {
            if value_type(&value) != parameter.kind {
                return Err(CallError::InvalidArguments);
            }
            attributes.push(Attribute { name: format!("argument.{i}"), value });
        }
        let event_id = self.new_id("event").map_err(|e| CallError::Failed(format!("{e:?}")))?;
        let request = self.request(caller, Some(agent.clone()), returns)?;
        attributes[0].value = Value::Object(request.clone());
        let event = Arc::new(Event {
            id: event_id,
            kind: MESSAGE_KIND.into(),
            source: caller.agent.clone(),
            related: vec![agent.clone()],
            time_ns: self.services.clock.now_ns(),
            cause: Some(Cause::Activity(caller.activity.clone())),
            attributes,
            content: Value::Object(request.clone()),
        });
        if let Some(direct) = self.services.events.direct_calls() {
            let mut retired = false;
            let mut first = || {
                if self.caller_ended(&caller.activity) == Ok(true) {
                    self.detach_caller(&caller.activity);
                    retired = true;
                    return false;
                }
                self.state.with(|s| {
                    retired = s.requests.get(&request).is_none_or(|r| r.result.is_some());
                    !retired && s.requests.only_for(agent, &request)
                })
            };
            if let Some(completion) = direct.try_call(caller, agent, &event, &mut first) {
                self.check_reply_caller(&caller.activity, &request);
                // Removing the caller's row commits the inline completion. An
                // already published reply or deletion still owns the result.
                let row = self.remove_request(&caller.activity, &request, false)
                    .ok_or(CallError::UnknownInterface)?;
                let result = row.result.unwrap_or_else(|| completion.result.and_then(|values| {
                    if values.iter().map(value_type).eq(row.returns.iter().copied()) {
                        Ok(values)
                    } else {
                        Err(CallError::InvalidArguments)
                    }
                }));
                return result.map(|values| Invocation::Outcome(CallOutcome::Returned(values)));
            }
            if retired {
                let result = self
                    .remove_request(&caller.activity, &request, false)
                    .and_then(|r| r.result)
                    .unwrap_or(Err(CallError::UnknownInterface));
                return result.map(|values| Invocation::Outcome(CallOutcome::Returned(values)));
            }
        }
        match self.services.events.publish_shared_activity(&event, None) {
            Ok(ActivityPublication::Published(_)) => {}
            Ok(ActivityPublication::AtCapacity) => {
                self.retry_publication(caller, &request, event, false, None)?;
            }
            Err(error) => {
                // The caller has not received a pending handle yet. Deliver the
                // first terminal result inline if deletion or a reply won the race.
                let result = self.remove_request(&caller.activity, &request, false)
                    .and_then(|record| record.result)
                    .unwrap_or_else(|| Err(CallError::Failed(format!("{error:?}"))));
                return result.map(|values| Invocation::Outcome(CallOutcome::Returned(values)));
            }
        }
        Ok(Invocation::Outcome(CallOutcome::Pending(request)))
    }

    pub(super) fn start_external(
        &self,
        caller: &CallContext,
        call: StreamInvocation,
    ) -> Result<CallOutcome, CallError> {
        let backend = self
            .state
            .with(|s| s.stream_calls.clone())
            .ok_or(CallError::UnknownInterface)?;
        backend.start_call(caller, call).map(CallOutcome::Pending)
    }

    pub(super) fn complete_agent(
        &self,
        activity: &ObjectId,
        request: &ObjectId,
        agent: &ObjectId,
        values: &[Value],
    ) -> Result<(), CallError> {
        self.check_reply_caller(activity, request);
        self.state.with(|s| {
            let r = s
                .requests
                .get_mut(request)
                .ok_or(CallError::UnknownInterface)?;
            if r.result.is_some()
                || &r.caller != activity
                || r.recipient.as_ref() != Some(agent)
                || !values.iter().map(value_type).eq(r.returns.iter().copied())
            {
                return Err(CallError::InvalidArguments);
            }
            s.finish_request(request, Ok(values.to_vec()));
            Ok(())
        })?;
        self.services
            .activities
            .signal(&WaitCondition::InterfaceReply(request.clone()));
        Ok(())
    }
}

impl<L: Locked<EnvironmentState> + Send + Sync + 'static> ActivityPublicationWait
    for EnvironmentComponent<L>
{
    fn call_recipient(&self, activity: &ObjectId, request: &ObjectId) -> Option<ObjectId> {
        self.state
            .try_with(|s| {
                let row = s.requests.get(request)?;
                if &row.caller == activity && row.result.is_none() {
                    row.recipient.clone()
                } else {
                    None
                }
            })
            .flatten()
    }

    fn with_call_subscribers(&self, callees: &[u128], visit: &mut dyn FnMut(&[(u128, u128)])) -> bool {
        self.state.with(|s| {
            let mut pairs = Vec::new();
            let mut callee = ObjectId { kind: "agent".into(), random: 0 };
            for &number in callees {
                callee.random = number;
                pairs.extend(s.requests.recipient_ids(&callee).filter_map(|id| {
                    let request = s.requests.get(id)?;
                    request.subscriptions.as_ref().map(|_| (number, request.caller_agent))
                }));
            }
            visit(&pairs);
        });
        true
    }

    fn wait_to_publish(
        &self,
        caller: &CallContext,
        event: iface_event::Event,
        candidates: Option<iface_event::CandidateSink>,
    ) -> Result<CallOutcome, CallError> {
        let request = self.request(caller, None, alloc::vec![ValueType::Object])?;
        self.retry_publication(caller, &request, Arc::new(event), true, candidates)?;
        Ok(CallOutcome::Pending(request))
    }
}
