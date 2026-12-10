//! Only the receiver prepares storage. The publisher may commit one already
//! accepted head while the owner, pager, scheduler row and queue all agree.
use super::*;

pub(super) struct PreparedWake {
    pub owner: ObjectId,
    pub frame: Option<Frame>,
    dispatch: Option<ObjectId>,
    ticket: iface_activity::WakeReservation,
    program: iface_object::WeakVersion,
    agent_version: u64,
    context_version: u64,
}

impl PreparedWake {
    pub(super) fn bytes(&self) -> usize {
        core::mem::size_of::<Self>()
            + self.ticket.bytes
            + self.owner.kind.capacity()
            + self.program.retained_bytes()
            + core::mem::size_of::<iface_harness::TurnSlot>()
            + self.dispatch.as_ref().map_or(0, |id| id.kind.capacity())
            + self
                .frame
                .as_ref()
                .map_or(0, |f| f.owner.kind.capacity() + f.context.kind.capacity())
    }
}

impl OwnerState {
    pub(super) fn invalidate_prepared(&mut self, owner: &ObjectId) {
        self.revision = self.revision.wrapping_add(1);
        if self.prepared.as_ref().is_some_and(|p| &p.owner == owner) {
            self.prepared = None;
        }
    }
}

impl Runtime {
    pub(super) fn prepare_next_wake(
        &self,
        activity: &Activity,
        previous: Frame,
        revision: u64,
        retired: Option<PreparedWake>,
    ) {
        let owner = &activity.start.agent;
        let next = self.next_reservation(activity, previous, retired);
        self.host.owner(owner).with(|s| {
            s.preparing = false;
            if revision == s.revision
                && s.last_finished == Some(owner.random)
                && s.live.contains(owner)
                && s.warm.contains_key(owner)
                && s.starting.is_empty()
                && s.frames.is_empty()
            {
                s.prepared = next;
            }
        });
    }

    fn next_reservation(
        &self,
        activity: &Activity,
        previous: Frame,
        retired: Option<PreparedWake>,
    ) -> Option<PreparedWake> {
        let owner = &activity.start.agent;
        let (agent_version, context_version, program, reservation_owner) = if let Some(last) =
            retired.filter(|p| p.frame.is_none() && p.ticket.id == activity.id)
        {
            // This exact activity consumed the ticket. Its revision numbers and
            // weak program handle can be reused. Each admission still validates
            // the resident image and pins the program under the original locks.
            (
                last.agent_version,
                last.context_version,
                last.program,
                last.owner,
            )
        } else {
            let mut versions = None;
            self.lifecycle
                .as_ref()?
                .pager
                .try_with_resident(owner, &mut |image| {
                    if image.context.revision.id != previous.context
                        || !AgentSpec::matches_wake(
                            &image.agent.data,
                            &activity.start,
                            &previous.context,
                        )
                    {
                        return false;
                    }
                    versions = Some((image.agent.revision.version, image.context.revision.version));
                    true
                });
            let (agent, context) = versions?;
            (
                agent,
                context,
                self.services
                    .objects
                    .weak_version(&activity.start.program)?,
                owner.clone(),
            )
        };
        let start = Start {
            agent: owner.clone(),
            program: activity.start.program.clone(),
            environment: activity.start.environment.clone(),
            input: None,
            parent: None,
            cause: Some(ObjectId {
                kind: "event".into(),
                random: 0,
            }),
            resume: ResumeState::System {
                step: 0,
                saved: Vec::new(),
            },
        };
        let ticket = self
            .services
            .activities
            .prepare_wake(start, Arc::new(iface_harness::TurnSlot::default()))?;
        let frame = Frame {
            owner: previous.owner,
            context: previous.context,
            harness: previous.harness,
            trigger: None,
            wake_inputs: iface_event::WakeInputs::Single,
            wake_root: true,
            batch_permit: None,
            pending_calls: None,
            results: Vec::new(),
            step: 0,
            executing: false,
            waiting_on: None,
        };
        Some(PreparedWake {
            owner: reservation_owner,
            frame: Some(frame),
            dispatch: Some(ticket.id.clone()),
            ticket,
            program,
            agent_version,
            context_version,
        })
    }

    pub(super) fn try_transfer_wake(
        &self,
        partition: usize,
        consumer: iface_activity::WakeConsumer,
        dispatch: &mut Option<(usize, ObjectId)>,
    ) -> bool {
        let Some(lifecycle) = &self.lifecycle else {
            return false;
        };
        if dispatch.is_some()
            || self.host.deliveries.has_held()
            || self.turn_probe().is_some()
        {
            return false;
        }
        let mut sample = None;
        let transferred = self.services.events.try_transfer_head(partition, &mut |owner, event| {
            self.host
                .owner(owner)
                .try_with(|s| {
                    if !s.frames.is_empty() || !s.starting.is_empty() {
                        return false;
                    }
                    let Some(slot) = s.prepared.as_mut() else {
                        return false;
                    };
                    // Installation checks live and warm under this shard lock. Removing
                    // either invalidates the preparation under the same lock.
                    if slot.owner != *owner || slot.frame.is_none() {
                        return false;
                    }
                    lifecycle.pager.try_with_resident(owner, &mut |image| {
                        if image.agent.revision.version != slot.agent_version
                            || image.context.revision.version != slot.context_version
                        {
                            return false;
                        }
                        let admitted = self.services.activities.try_admit_wake_for(
                            consumer,
                            &mut slot.ticket,
                            &event.id,
                            &slot.program,
                            &mut || {
                                let mut frame = slot.frame.take().expect("one-shot wake");
                                frame.trigger = Some(event.clone());
                                s.turns.add(&frame);
                                s.starting.push(frame);
                                *dispatch = slot.dispatch.take().map(|id| (partition, id));
                            },
                        );
                        if admitted {
                            sample = self.wake_sample(lifecycle, owner, &slot.ticket.id, event);
                        }
                        admitted
                    })
                })
                .unwrap_or(false)
        });
        if let Some(sample) = sample {
            lifecycle.measurements.record_fixed(sample);
        }
        transferred
    }
}
