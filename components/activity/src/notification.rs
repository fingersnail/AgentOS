use alloc::{sync::Arc, vec};
use iface_activity::{Activity, EndState, State, WaitCondition};
use iface_event::{Attribute, Cause, Event, UnobservedPublications};
use iface_kernel::Value;
use iface_measure::{FixedRecord, Measurements, TraceId};
use iface_object::ObjectId;
use iface_platform::{Clock, CpuId};

pub(super) const EVENT_KIND: &str = "activity.state";

#[derive(Clone, Copy)]
pub(super) struct Stamp {
    pub time_ns: u64,
    pub cpu: CpuId,
    pub manual_claims: bool,
}

pub(super) struct ReadyEndpoint {
    pub clock: Arc<dyn Clock>,
    pub cpu: fn() -> CpuId,
    pub measurements: Arc<dyn Measurements>,
    pub entropy: Arc<dyn iface_platform::Entropy>,
    pub observer: Option<iface_activity::ReadyObserver>,
}

impl ReadyEndpoint {
    #[cold]
    pub fn record_claim(&self, activity: &Activity, cpu: CpuId, time_ns: u64) {
        use iface_activity::ResumeState;
        let kind = match activity.start.resume {
            ResumeState::Stream { .. } => "activity.claim.stream",
            ResumeState::Linux { .. } => "activity.claim.linux",
            ResumeState::System { .. } => "activity.claim.system",
        };
        self.measurements.record_fixed(FixedRecord {
            time_ns,
            cpu,
            kind,
            object: Some(TraceId::from_object(&activity.start.environment)),
            activity: Some(TraceId::from_object(&activity.id)),
            cause: None,
            value: 0,
        });
    }

    pub fn record<'a>(&self, snapshot: impl FnOnce() -> &'a Activity) -> Option<u64> {
        let recording = self.measurements.enabled();
        if !recording && self.observer.is_none() {
            return None;
        }
        let time_ns = self.clock.now_ns();
        let cpu = (self.cpu)();
        let activity = snapshot();
        if let Some(observer) = &self.observer {
            observer(activity, time_ns, cpu);
        }
        if !recording {
            return Some(time_ns);
        }
        self.measurements.record_fixed(FixedRecord {
            time_ns,
            cpu,
            kind: "activity.carrier.ready",
            object: Some(TraceId::from_object(&activity.start.agent)),
            activity: Some(TraceId::from_object(&activity.id)),
            cause: activity.start.cause.as_ref().map(TraceId::from_object),
            value: 0,
        });
        Some(time_ns)
    }
}

pub(super) struct Identity {
    activity: ObjectId,
    owner: ObjectId,
    event: Option<ObjectId>,
}

impl Identity {
    pub fn new(activity: &Activity) -> Arc<Self> {
        Arc::new(Self {
            activity: activity.id.clone(),
            owner: activity.start.agent.clone(),
            event: activity.start.cause.clone(),
        })
    }
}

/// Reserve diagnostic notification identities before committing the count. An
/// entropy failure or concurrent subscription can still use normal publication.
pub(super) fn count_notices<const N: usize>(
    observer: Option<&dyn UnobservedPublications>,
    endpoint: Option<&ReadyEndpoint>,
    cpu: CpuId,
) -> Option<[Option<TraceId>; N]> {
    let observer = observer?;
    let mut ids = [None; N];
    if let Some(ep) = endpoint
        && (ep.measurements.enabled() || observer.traces_activity_events())
    {
        if !observer.is_unobserved() {
            return None;
        }
        for id in &mut ids {
            let mut bytes = [0; 16];
            ep.entropy.fill(&mut bytes).ok()?;
            *id = Some(TraceId {
                kind: "event",
                random: u128::from_le_bytes(bytes),
            });
        }
    }
    if !observer.count_activity_notices_on(cpu, N) {
        return None;
    }
    agent_base::timing::mark(agent_base::timing::tracepoint::event::UNOBSERVED_PUBLICATIONS, N as u64, 0);
    agent_base::timing::mark(agent_base::timing::tracepoint::event::UNOBSERVED_ALLOCATIONS, N as u64, 0);
    Some(ids)
}

impl ReadyEndpoint {
    pub fn counted_state(
        &self,
        id: TraceId,
        counter: &dyn UnobservedPublications,
        activity: &Activity,
        from: Option<&State>,
        to: &State,
        stamp: Stamp,
        since: u64,
    ) {
        let origin = match from {
            None | Some(State::Created) => activity.start.cause.as_ref(),
            Some(State::Running { .. }) => Some(&activity.id),
            _ => None,
        };
        counter.trace_activity_event(id.random, &activity.id, origin);
        if self.measurements.enabled() {
            self.measurements.record_fixed(state_sample(
                &activity.id,
                &activity.start.agent,
                from,
                to,
                stamp,
                stamp.time_ns.saturating_sub(since),
                id,
            ));
        }
    }
}

pub(super) struct Change {
    pub event_id: Option<ObjectId>,
    identity: Arc<Identity>,
    from: Option<State>,
    to: State,
    stamp: Stamp,
    elapsed: u64,
}

fn state_names(state: &State) -> (&'static str, &'static str) {
    match state {
        State::Created => ("created", "activity.state.created"),
        State::Waiting(_) => ("waiting", "activity.state.waiting"),
        State::Ready => ("ready", "activity.state.ready"),
        State::Running { .. } => ("running", "activity.state.running"),
        State::Ended(EndState::Completed(_)) => ("completed", "activity.state.completed"),
        State::Ended(EndState::Failed(_)) => ("failed", "activity.state.failed"),
        State::Ended(EndState::Cancelled) => ("cancelled", "activity.state.cancelled"),
    }
}

fn wait_names(wait: &WaitCondition) -> (&'static str, &'static str) {
    match wait {
        WaitCondition::Event { .. } | WaitCondition::EventSources(_) => ("event", "activity.wait.event"),
        WaitCondition::Activity(_) => ("activity", "activity.wait.activity"),
        WaitCondition::BorrowReleased { .. } => ("borrow_released", "activity.wait.borrow_released"),
        WaitCondition::Model(_) => ("model", "activity.wait.model"),
        WaitCondition::Timer { .. } => ("timer", "activity.wait.timer"),
        WaitCondition::InterfaceReply(_) => ("interface", "activity.wait.interface"),
        WaitCondition::Code { .. } => ("code", "activity.wait.code"),
        WaitCondition::Binding { .. } => ("binding", "activity.wait.binding"),
        WaitCondition::StreamFault { .. } => ("stream_fault", "activity.wait.stream_fault"),
    }
}

impl Change {
    pub fn new(
        identity: &Arc<Identity>,
        to: &State,
        from: Option<State>,
        stamp: Stamp,
        since: u64,
    ) -> Self {
        Self {
            event_id: None,
            identity: identity.clone(),
            from,
            to: to.clone(),
            stamp,
            elapsed: stamp.time_ns.saturating_sub(since),
        }
    }

    pub fn activity_id(&self) -> &ObjectId {
        &self.identity.activity
    }

    pub fn header(&self, id: &ObjectId) -> Event {
        Event {
            id: id.clone(),
            kind: EVENT_KIND.into(),
            source: self.identity.activity.clone(),
            related: alloc::vec::Vec::new(),
            time_ns: self.stamp.time_ns,
            cause: match &self.from {
                None | Some(State::Created) => self.identity.event.clone().map(Cause::Event),
                Some(State::Running { .. }) => {
                    Some(Cause::Activity(self.identity.activity.clone()))
                }
                _ => None,
            },
            attributes: alloc::vec::Vec::new(),
            content: Value::Unit,
        }
    }

    pub fn detail(&self, event: &mut Event) {
        let mut attributes = vec![Attribute {
            name: "to".into(),
            value: Value::Text(state_names(&self.to).0.into()),
        }];
        if let Some(from) = &self.from {
            attributes.push(Attribute {
                name: "from".into(),
                value: Value::Text(state_names(from).0.into()),
            });
        }
        if let State::Waiting(on) = &self.to {
            attributes.push(Attribute {
                name: "wait".into(),
                value: Value::Text(wait_names(on).0.into()),
            });
        }
        if let State::Running { cpu } = self.to {
            attributes.push(Attribute {
                name: "cpu".into(),
                value: Value::U64(cpu.into()),
            });
        }
        let content = match &self.to {
            State::Ended(EndState::Completed(Some(result))) => Value::Object(result.clone()),
            State::Ended(EndState::Failed(reason)) => Value::Text(reason.clone()),
            _ => Value::Unit,
        };
        event.related.push(self.identity.owner.clone());
        event.attributes = attributes;
        event.content = content;
    }

    pub fn measurement(&self, event: &ObjectId) -> FixedRecord {
        state_sample(
            &self.identity.activity,
            &self.identity.owner,
            self.from.as_ref(),
            &self.to,
            self.stamp,
            self.elapsed,
            TraceId::from_object(event),
        )
    }
}

fn state_sample(
    activity: &ObjectId,
    owner: &ObjectId,
    from: Option<&State>,
    to: &State,
    stamp: Stamp,
    elapsed: u64,
    event: TraceId,
) -> FixedRecord {
    let kind = match from {
            Some(State::Waiting(on)) => wait_names(on).1,
            _ => state_names(to).1,
        };
    FixedRecord {
        time_ns: stamp.time_ns,
        cpu: match to {
            State::Running { cpu } => *cpu,
            _ => stamp.cpu,
        },
        kind,
        object: Some(TraceId::from_object(owner)),
        activity: Some(TraceId::from_object(activity)),
        cause: Some(event),
        value: elapsed,
    }
}
