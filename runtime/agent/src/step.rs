use crate::{Runtime, RuntimeError};
use alloc::{boxed::Box, format, sync::Arc, vec::Vec};
use iface_activity::{Activity, ActivityError, EndState, ResumeState, State, WaitCondition};
use iface_harness::{Continuation, Harness, Input, Reply, Step};
use iface_kernel::{CallContext, CallOutcome, KernelInterface};
use iface_object::{AgentImage, AgentPaging, ObjectError, ObjectId};
use iface_platform::Locked;

struct PreparedStep {
    caller: CallContext,
    number: u64,
    harness: Arc<dyn Harness>,
    input: Input,
    previous_wait: Option<WaitCondition>,
    pending_calls: Option<Box<PendingCalls>>,
    image: Option<Arc<AgentImage>>,
}

pub(super) struct PendingCalls {
    request: ObjectId,
    remaining: Step,
    results: Vec<Reply>,
}

fn completed_condition(reply: &Reply) -> Option<WaitCondition> {
    match reply {
        Reply::Interface {
            result: Ok(CallOutcome::Pending(_)),
            ..
        } => None,
        Reply::Interface { request, .. } => Some(WaitCondition::InterfaceReply(request.clone())),
        Reply::Model { request } => Some(WaitCondition::Model(request.clone())),
        Reply::Child { activity, .. } => Some(WaitCondition::Activity(activity.clone())),
    }
}

impl Runtime {
    /// Save the result before notifying the wait index. Results can arrive before the running harness registers its wait.
    pub fn deliver_reply(&self, activity: &ObjectId, reply: Reply) -> Result<(), RuntimeError> {
        let owner = match self.services.activities.get(activity) {
            Ok(a) => a.start.agent,
            Err(_) => self
                .host
                .owners
                .iter()
                .find_map(|shard| shard.with(|s| s.frames.get(activity).map(|f| f.owner.clone())))
                .ok_or(RuntimeError::UnknownActivation)?,
        };
        if self.activity_ended(activity) {
            return Err(RuntimeError::UnknownActivation);
        }
        let condition = completed_condition(&reply);
        self.host.owner(&owner).with(|s| {
            let frame = s
                .frames
                .get_mut(activity)
                .ok_or(RuntimeError::UnknownActivation)?;
            if let Some(on) = &condition
                && frame
                    .results
                    .iter()
                    .any(|r| completed_condition(r).as_ref() == Some(on))
            {
                return Ok(());
            }
            frame.results.push(reply);
            Ok::<(), RuntimeError>(())
        })?;
        if let Some(on) = condition {
            self.services.activities.signal(&on);
        }
        Ok(())
    }

    /// The caller claims the activity via Activities::next on a carrier. The harness and its interfaces run outside the host lock.
    pub fn run_step(&self, id: &ObjectId) -> Result<(), RuntimeError> {
        self.reap_deleted()?;
        let activity = self.services.activities.get_shared(id)?;
        self.run_activity(&activity)
    }

    /// Run the snapshot selected under the dispatcher's activity lock at entry.
    pub fn run_claimed(&self, activity: &Activity) -> Result<(), RuntimeError> {
        if self
            .host
            .cleanup_pending
            .load(core::sync::atomic::Ordering::Acquire)
        {
            // Cleanup may cancel this claim. Fetch its state after draining it.
            return self.run_step(&activity.id);
        }
        self.run_activity(activity)
    }

    fn run_activity(&self, activity: &Activity) -> Result<(), RuntimeError> {
        let id = &activity.id;
        // Release preparation and completion temporaries before entering the
        // Harness. Its synchronous tool calls run on this same carrier stack.
        let prepare = iface_object::TurnSpan::start(self.turn_probe(), "prepare", id, None);
        let prepared = match self.prepare_step(activity) {
            Ok(Some(prepared)) => prepared,
            Ok(None) => return Ok(()),
            Err(error) => {
                self.fail_activity_before_harness(activity, &error)?;
                return Err(error);
            }
        };
        drop(prepare);
        let PreparedStep {
            caller,
            number,
            harness,
            input,
            previous_wait,
            pending_calls,
            image: _image,
        } = prepared;
        if let Some(pending) = pending_calls {
            let result = self.resume_calls(&caller, number, pending);
            if let Err(err) = &result {
                self.end(&caller.agent, id, EndState::Failed(format!("{err:?}")))?;
            }
            return result;
        }
        let probe = self.turn_probe();
        let trigger = probe.and_then(|_| input.events.first().map(|event| event.id.clone()));
        // A synchronous Agent call carries the request and originating activity
        // in the published message. The environment verifies the actual reply
        // before we hand its receiver's completed turn to the dispatcher.
        let return_call = if let [event] = input.events.as_slice()
            && event.kind == iface_event::MESSAGE_KIND
            && event.related.as_slice() == core::slice::from_ref(&caller.agent)
            && let Some(iface_event::Cause::Activity(origin)) = &event.cause
            && let iface_kernel::Value::Object(request) = &event.content
            && request.kind == "interface-reply"
        {
            Some((origin.clone(), request.clone()))
        } else {
            None
        };
        let running = iface_object::TurnSpan::start(probe, "harness", id, trigger.as_ref());
        let output = self.run_harness(harness.as_ref(), input, previous_wait);
        drop(running);
        let execution = output.and_then(|output| {
            if let (Some(p), Continuation::Wait(WaitCondition::Model(request))) =
                (probe, &output.continuation)
            {
                let now = p.now_ns();
                p.span("request", request, Some(id), now, now, 0);
            }
            if let (Some(p), Continuation::Wait(WaitCondition::Timer { deadline_ns })) =
                (probe, &output.continuation)
            {
                let now = p.now_ns();
                p.span("timer", id, None, now, now, *deadline_ns);
            }
            let finished = matches!(&output.continuation, Continuation::Finished);
            let _complete = iface_object::TurnSpan::start(
                probe,
                if finished { "finish" } else { "suspend" },
                id,
                None,
            );
            if finished
                && output.calls.is_empty()
                && let Some((origin, request)) = return_call
                && self
                    .environments()
                    .is_some_and(|env| env.reply_ready(&origin, &request))
                && self.services.activities.finish_after_reply(id, origin)
            {
                return Ok(());
            }
            self.apply_step(&caller, number, output, Vec::new())
        });
        if let Err(err) = &execution {
            self.end(&caller.agent, id, EndState::Failed(format!("{err:?}")))?;
        }
        execution
    }

    fn fail_activity_before_harness(
        &self,
        activity: &Activity,
        error: &RuntimeError,
    ) -> Result<(), RuntimeError> {
        let id = &activity.id;
        match self.services.activities.finish(id, EndState::Failed(format!("{error:?}"))) {
            Ok(()) => Ok(()),
            Err(ActivityError::Unknown) => Ok(()),
            Err(ActivityError::InvalidTransition)
                if self
                    .services
                    .activities
                    .get_shared(id)
                    .is_ok_and(|current| matches!(current.state, State::Ended(_))) =>
            {
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }

    fn wait_for_image(
        &self,
        activity: &Activity,
        pager: &dyn AgentPaging,
    ) -> Result<(), RuntimeError> {
        let activities = &self.services.activities;
        let on = WaitCondition::InterfaceReply(self.host.id("image-request")?);
        let dispatcher = Arc::downgrade(activities);
        let waiting = activity.id.clone();
        let expected = on.clone();
        let wake = Arc::new(move || {
            if let Some(activities) = dispatcher.upgrade() {
                activities.interrupt_wait(&waiting, &expected);
            }
        });

        // Park first. The pager then checks the last pin under the same lock as
        // release. A late notification can only match this particular wait.
        activities.wait(&activity.id, activity.resume.clone(), on.clone())?;
        match pager.wait_for_image(&activity.start.agent, &activity.id, wake) {
            Ok(true) => {}
            Ok(false) => {
                activities.interrupt_wait(&activity.id, &on);
            }
            Err(error) => {
                activities.signal(&on);
                if error != ObjectError::Unsupported {
                    return Err(error.into());
                }
            }
        }
        Ok(())
    }

    fn prepare_step(&self, activity: &Activity) -> Result<Option<PreparedStep>, RuntimeError> {
        let id = &activity.id;
        let ResumeState::System { step, .. } = activity.resume else {
            return Err(RuntimeError::UnknownActivation);
        };
        if !matches!(activity.state, State::Running { .. }) {
            return Err(ActivityError::InvalidTransition.into());
        }
        let cause = activity.start.cause.as_ref();
        let caller = CallContext {
            agent: activity.start.agent.clone(),
            activity: id.clone(),
        };
        // The executing carrier alone pins the working set. A suspended frame keeps identifiers.
        let image = if let Some(lifecycle) = &self.lifecycle {
            match self.image(&caller.agent) {
                Ok(image) => Some(image),
                Err(RuntimeError::Object(ObjectError::Conflict)) => {
                    self.wait_for_image(activity, lifecycle.pager.as_ref())?;
                    return Ok(None);
                }
                Err(e) => return Err(e),
            }
        } else {
            None
        };
        // A public program.run has a parent and input but no wake event. Construct
        // its first frame on the carrier so another CPU cannot outrun activation.
        let initial = if cause.is_none() && step == 0 {
            Some(crate::Frame {
                wake_root: false,
                owner: caller.agent.clone(),
                context: self.description(&caller.agent)?.context,
                harness: self.host.program(&activity.start.program)?,
                trigger: None,
                wake_inputs: iface_event::WakeInputs::Single,
                batch_permit: None,
                pending_calls: None,
                results: Vec::new(),
                step: 0,
                executing: false,
                waiting_on: None,
            })
        } else {
            None
        };
        let (harness, mut input, trigger, batch_permit, previous_wait, pending_calls) =
            self.host.owner(&caller.agent).with(|s| {
                if let Some(cause) = cause {
                    s.bind(&caller.agent, cause, id);
                }
                if let Some(frame) = initial
                    && let alloc::collections::btree_map::Entry::Vacant(slot) =
                        s.frames.entry(id.clone())
                {
                    s.turns.add(&frame);
                    slot.insert(frame);
                }
                let frame = s
                    .frames
                    .get_mut(id)
                    .ok_or(RuntimeError::UnknownActivation)?;
                if frame.executing || frame.step != step {
                    return Err(RuntimeError::Busy);
                }
                frame.executing = true;
                let parked = if frame.trigger.is_some()
                    && frame.wake_inputs == iface_event::WakeInputs::Batch
                {
                    s.parked_wakes.remove(&caller.agent)
                } else {
                    None
                };
                Ok((
                    frame.harness.clone(),
                    Input {
                        caller: caller.clone(),
                        context: frame.context.clone(),
                        environment: activity.start.environment.clone(),
                        events: Vec::new(),
                        results: if frame.pending_calls.is_some() {
                            Vec::new()
                        } else {
                            core::mem::take(&mut frame.results)
                        },
                    },
                    frame.trigger.take(),
                    (frame.wake_inputs, frame.batch_permit.take(), parked),
                    frame.waiting_on.take(),
                    frame.pending_calls.take(),
                ))
            })?;
        if let Some(event) = trigger {
            input.events.push(Arc::unwrap_or_clone(event));
            if let (iface_event::WakeInputs::Batch, batch_permit, parked) = batch_permit {
                input.events.extend(self.host.deliveries.following(
                    self.services.events.as_ref(),
                    &caller.agent,
                    batch_permit,
                    parked,
                ));
            }
        }
        Ok(Some(PreparedStep {
            caller,
            number: step,
            harness,
            input,
            previous_wait,
            pending_calls,
            image,
        }))
    }

    pub(super) fn run_harness(
        &self,
        harness: &dyn Harness,
        mut input: Input,
        previous_wait: Option<WaitCondition>,
    ) -> Result<Step, RuntimeError> {
        if let Some(on @ WaitCondition::Activity(_)) = previous_wait
            && !input
                .results
                .iter()
                .any(|reply| completed_condition(reply).as_ref() == Some(&on))
            && let WaitCondition::Activity(child) = on
        {
            match self.services.activities.get(&child) {
                Ok(activity) => {
                    if let State::Ended(result) = activity.state {
                        input.results.push(Reply::Child {
                            activity: child,
                            result,
                        });
                    }
                }
                // Reclamation only removes terminal activities. Their result
                // is no longer available, so resume without a child reply.
                Err(ActivityError::Unknown) => {}
                Err(error) => return Err(error.into()),
            }
        }
        harness.step(input).map_err(RuntimeError::Failed)
    }

    fn resume_calls(
        &self,
        caller: &CallContext,
        step: u64,
        pending: Box<PendingCalls>,
    ) -> Result<(), RuntimeError> {
        let reply = self
            .environments()
            .and_then(|env| env.take_reply_result(&caller.activity, &pending.request));
        let Some(reply) = reply else {
            let on = WaitCondition::InterfaceReply(pending.request.clone());
            return self.suspend_step(caller, step, on, Vec::new(), Some(pending));
        };
        let PendingCalls {
            request,
            remaining,
            mut results,
        } = *pending;
        if matches!(remaining.continuation, Continuation::Wait(_)) {
            results.push(Reply::Interface {
                request,
                result: reply.map(CallOutcome::Returned),
            });
        } else {
            reply.map_err(|e| RuntimeError::Failed(format!("{e:?}")))?;
        }
        self.apply_step(caller, step, remaining, results)
    }

    fn apply_step(
        &self,
        caller: &CallContext,
        step: u64,
        output: Step,
        mut results: Vec<Reply>,
    ) -> Result<(), RuntimeError> {
        let id = &caller.activity;
        let mut calls = output.calls.into_iter();
        while let Some(call) = calls.next() {
            // Deleting the current agent in an interface call terminates subsequent calls in this activity.
            if !self
                .host
                .owner(&caller.agent)
                .with(|s| s.frames.contains_key(id))
                || self.activity_ended(id)
            {
                return Ok(());
            }
            let request = if matches!(output.continuation, Continuation::Wait(_)) {
                Some(self.host.id("request")?)
            } else {
                None
            };
            let publication = matches!(call.name.as_str(), crate::SEND | "event.publish");
            let result = self.invoke(caller, call);
            if publication && let Ok(CallOutcome::Pending(request)) = &result {
                // The call's side effect has not happened. Keep later calls
                // behind it even when the Harness already returned Finished.
                let pending = PendingCalls {
                    request: request.clone(),
                    results,
                    remaining: Step {
                        calls: calls.collect(),
                        continuation: output.continuation,
                    },
                };
                return self.suspend_step(
                    caller,
                    step,
                    WaitCondition::InterfaceReply(request.clone()),
                    Vec::new(),
                    Some(Box::new(pending)),
                );
            }
            if let Some(request) = request {
                let request = match &result {
                    Ok(CallOutcome::Pending(pending)) => pending.clone(),
                    _ => request,
                };
                results.push(Reply::Interface { request, result });
            } else {
                result.map_err(|err| RuntimeError::Failed(format!("{err:?}")))?;
            }
        }
        match output.continuation {
            Continuation::Finished => self.end(&caller.agent, id, EndState::Completed(None)),
            Continuation::Wait(on) => {
                if matches!(&on, WaitCondition::Activity(_)) {
                    self.suspend_join(caller, step, on, results)
                } else {
                    self.suspend_step(caller, step, on, results, None)
                }
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn suspend_join(
        &self,
        caller: &CallContext,
        step: u64,
        on: WaitCondition,
        results: Vec<Reply>,
    ) -> Result<(), RuntimeError> {
        self.suspend_step(caller, step, on, results, None)?;
        if let Ok(parent) = self.services.activities.get_shared(&caller.activity)
            && matches!(parent.resume, ResumeState::System { step: next, .. } if next == step + 1)
            && let State::Waiting(WaitCondition::Activity(child)) = &parent.state
        {
            self.services.events.recheck_joined_publisher(child);
        }
        Ok(())
    }

    fn suspend_step(
        &self,
        caller: &CallContext,
        step: u64,
        on: WaitCondition,
        mut results: Vec<Reply>,
        pending: Option<Box<PendingCalls>>,
    ) -> Result<(), RuntimeError> {
        let id = &caller.activity;
        let next = step.checked_add(1).ok_or(ActivityError::Exhausted)?;
        let live = self.host.owner(&caller.agent).with(|s| {
            let Some(frame) = s.frames.get_mut(id) else {
                return false;
            };
            // Queue synchronous receipts before asynchronous replies received during execution.
            results.append(&mut frame.results);
            frame.results = results;
            frame.pending_calls = pending;
            frame.waiting_on = Some(on.clone());
            frame.step = next;
            frame.executing = false;
            true
        });
        if !live {
            return Ok(());
        }
        self.services.activities.wait(
            id,
            ResumeState::System {
                step: next,
                saved: Vec::new(),
            },
            on.clone(),
        )?;
        // Check for the result after registering the wait to cover replies racing with registration.
        let environment_ready = matches!(&on, WaitCondition::InterfaceReply(request)
                    if self.environments().is_some_and(|env| env.reply_ready(id, request)));
        if environment_ready
            || self.host.owner(&caller.agent).with(|s| {
                s.frames.get(id).is_some_and(|f| {
                    f.results
                        .iter()
                        .any(|r| completed_condition(r).as_ref() == Some(&on))
                })
            })
        {
            self.services.activities.signal(&on);
        }
        Ok(())
    }

    fn end(&self, owner: &ObjectId, id: &ObjectId, result: EndState) -> Result<(), RuntimeError> {
        if !self.host.owner(owner).with(|s| s.frames.contains_key(id)) {
            return Ok(());
        }
        let finished = self.services.activities.finish(id, result);
        if finished.is_err()
            && !matches!(
                self.services.activities.get_shared(id)?.state,
                State::Ended(_)
            )
        {
            finished?;
        }
        Ok(())
    }
}
