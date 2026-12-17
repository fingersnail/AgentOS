//! Only the monitor for the changed job is scheduled. Registration is followed
//! by a predicate check to cover changes between observing the job and parking.
use super::*;
use alloc::sync::Weak;
use iface_activity::{
    Activity, ActivityError, EntryExecutor, ExecutorCategory, ExecutorClass, ReclamationWatch,
    ResumeState, Start,
};
use iface_event::EventSource;

struct Monitor(Weak<CommandLine>);
impl EntryExecutor for Monitor {
    fn execute(&self, activity: &Activity) -> Result<(), String> {
        let cli = self.0.upgrade().ok_or("shell service closed")?;
        #[cfg(feature = "native-tools")]
        if activity.start.input.as_ref().is_some_and(|i| i.kind == super::native::TOKEN) {
            return cli.advance_native(activity).map_err(|e| format!("{e:?}"));
        }
        cli.advance_monitor(activity).map_err(|e| format!("{e:?}"))
    }
}

impl CommandLine {
    pub(super) fn register_monitor(self: &Arc<Self>) -> Result<(), CallError> {
        let category = ExecutorCategory("cli.monitor");
        self.s
            .activities
            .register_category(
                ExecutorClass {
                    category,
                    precedence: 0,
                    entry: |_, _| false,
                    continuation: |_| false,
                },
                Arc::new(Monitor(Arc::downgrade(self))),
            )
            .map_err(error)?;
        self.s
            .activities
            .bind_program_category(&self.s.monitor_program, category)
            .map_err(error)
    }
    pub(super) fn start_monitor(&self, job: &Job) -> Result<(), CallError> {
        // The monitor must deliver the final reply even when the owning assignment ends.
        let start = Start {
            agent: job.owner.clone(),
            program: self.s.monitor_program.clone(),
            environment: job.environment.clone(),
            input: Some(job.activity.clone()),
            cause: None,
            parent: None,
            resume: ResumeState::System {
                step: 0,
                saved: Vec::new(),
            },
        };
        let activities = &self.s.activities;
        let watch = match activities.watch_reclamation(&job.activity) {
            Ok(watch) => watch,
            Err(ActivityError::Unknown) if self.saved_terminal(&job.activity)?.is_some() => None,
            Err(e) => return Err(error(e)),
        }.map(Arc::new);
        self.live.with(|jobs| {
            jobs.insert(
                job.activity.clone(),
                Live {
                    job: job.clone(),
                    reclamation: watch.clone(),
                    readers: vec![],
                    reader_revision: 0,
                    execution: 0,
                    waiting: None,
                },
            );
        });
        let id = match watch {
            Some(watch) => activities.create_with_attachment(start, watch),
            None => activities.create(start),
        }
        .map_err(error)?;
        activities
            .release(&id, iface_activity::ReleaseWhen::Now)
            .map_err(error)?;
        activities.delegate_to_executor(&id);
        Ok(())
    }

    fn reclaimed_job(
        &self,
        monitor: &ObjectId,
        prior: Option<&JobState>,
    ) -> Result<JobState, CallError> {
        if let Some(end) = prior {
            return Ok(end.clone());
        }
        let watch = self
            .s
            .activities
            .attachment(monitor)
            .and_then(|a| a.downcast::<ReclamationWatch>().ok());
        recovered_terminal(watch.as_deref()).ok_or_else(|| error(ActivityError::Unknown))
    }
    fn advance_monitor(&self, activity: &Activity) -> Result<(), CallError> {
        let id = activity
            .start
            .input
            .as_ref()
            .ok_or(CallError::InvalidArguments)?;
        let next = self.live.with(|jobs| {
            let live = jobs.get_mut(id)?;
            live.execution = live.execution.wrapping_add(1);
            Some((
                live.job.clone(),
                live.execution,
                live.waiting.take(),
                live.readers.len(),
                live.reader_revision,
            ))
        });
        let Some((mut job, execution, previous, reader_count, revision)) = next else {
            return self
                .s
                .activities
                .finish(&activity.id, EndState::Completed(None))
                .map_err(error);
        };
        if let Some(on) = previous {
            self.s
                .activities
                .set_wait_deadline(&on, None)
                .map_err(error)?;
        }
        let (mut observed, sources) = match self.watched_state(&job) {
            Ok(result) => result,
            Err(e) => {
                if !matches!(
                    self.s.activities.get_shared(id),
                    Err(ActivityError::Unknown)
                ) {
                    return Err(e);
                }
                (
                    self.reclaimed_job(&activity.id, self.saved_terminal(id)?.as_ref())?,
                    Vec::new(),
                )
            }
        };
        let terminal = !matches!(observed.0, "running" | "missing");
        if terminal {
            // A result written by this invocation cannot establish that another
            // path finished the job. Capture prior evidence before saving.
            let prior = self.saved_terminal(id)?;
            if let Some(end) = &prior {
                observed = end.clone();
            } else if matches!(
                self.s.activities.get_shared(id),
                Err(ActivityError::Unknown)
            ) {
                observed = self.reclaimed_job(&activity.id, None)?;
            } else if observed.0 == "timed_out" {
                match self.s.activities.cancel(id) {
                    Ok(()) => {}
                    Err(ActivityError::Unknown) => {
                        observed = self.reclaimed_job(&activity.id, None)?
                    }
                    Err(e) => return Err(error(e)),
                }
            }
            job.terminal = Some((observed.0.into(), observed.1));
            self.save(&job)?;
            match self
                .s
                .activities
                .release(id, iface_activity::ReleaseWhen::Now)
            {
                Ok(()) => {}
                Err(ActivityError::Unknown) => {
                    let end = self.reclaimed_job(&activity.id, prior.as_ref())?;
                    // Our deadline cancellation is reported as a timeout. An
                    // independently completed command keeps its real exit code.
                    if end != observed && !(observed.0 == "timed_out" && end.0 == "cancelled") {
                        observed = end;
                        job.terminal = Some((observed.0.into(), observed.1));
                        self.save(&job)?;
                    }
                }
                Err(e) => return Err(error(e)),
            }
        }
        let (state, code, missing) = &observed;
        let now = self.s.clock.now_ns();
        let (readers, deadline) = self.live.with(|jobs| {
            if terminal {
                return (jobs.remove(id).unwrap().readers, 0);
            }
            let live = jobs.get_mut(id).unwrap();
            // A new shell_output can follow a deny while this monitor holds an
            // older missing observation. Recheck it before waking that reader.
            let ready = live
                .readers
                .extract_if(..reader_count, |r| {
                    *state == "missing" || r.wait_deadline.is_some_and(|t| now >= t)
                })
                .collect();
            let deadline = live
                .readers
                .iter()
                .filter_map(|r| r.wait_deadline)
                .fold(job.deadline, u64::min);
            (ready, deadline)
        });
        self.deliver_readers(&job, state, *code, missing.as_deref(), readers)?;
        if terminal {
            return self
                .s
                .activities
                .finish(&activity.id, EndState::Completed(None))
                .map_err(error);
        }
        self.park_monitor(
            activity,
            &job,
            execution,
            revision,
            deadline,
            (observed, sources),
        )
    }
    fn watched_state(&self, job: &Job) -> Result<(JobState, Vec<EventSource>), CallError> {
        let mut sources = Vec::new();
        let observed = self.observe(job, |source, kind| {
            sources.push(EventSource {
                source: source.clone(),
                kind: kind.into(),
            })
        })?;
        Ok((observed, sources))
    }
    fn park_monitor(
        &self,
        activity: &Activity,
        job: &Job,
        execution: u64,
        revision: u64,
        deadline: u64,
        before: (JobState, Vec<EventSource>),
    ) -> Result<(), CallError> {
        let on = self
            .s
            .activities
            .wait_for_events(&activity.id, activity.resume.clone(), &before.1)
            .map_err(error)?;
        self.s
            .activities
            .set_wait_deadline(&on, Some(deadline))
            .map_err(error)?;
        let unchanged = self.live.with(|jobs| {
            let Some(live) = jobs.get_mut(&job.activity) else {
                return false;
            };
            if live.execution != execution {
                return false;
            }
            live.waiting = Some(on.clone());
            live.reader_revision == revision
        });
        let current = self.watched_state(job);
        if !unchanged || current.as_ref() != Ok(&before) || self.s.clock.now_ns() >= deadline {
            self.s.activities.interrupt_wait(&activity.id, &on);
        }
        // A hit can precede publication of its timer, even on another CPU.
        if !self
            .s
            .activities
            .get_shared(&activity.id)
            .is_ok_and(|a| a.state == State::Waiting(on.clone()))
        {
            self.s
                .activities
                .set_wait_deadline(&on, None)
                .map_err(error)?;
        }
        current.map(|_| ())
    }
    fn deliver_readers(
        &self,
        j: &Job,
        state: &str,
        code: Option<i64>,
        missing: Option<&str>,
        readers: Vec<Reader>,
    ) -> Result<(), CallError> {
        let mut delivery = Ok(());
        for reader in readers {
            let result = self.preview(j, state, code, missing, reader.page);
            agent_base::timing::mark(
                "cli.reply",
                j.activity.random as u64,
                reader.caller.random as u64,
            );
            let result = self
                .s
                .host
                .deliver_reply(
                    &reader.caller,
                    Reply::Interface {
                        request: reader.request,
                        result,
                    },
                )
                .map_err(CallError::Failed);
            delivery = delivery.and(result);
        }
        delivery
    }
}

pub(super) fn recovered_terminal(watch: Option<&ReclamationWatch>) -> Option<JobState> {
    let watch = watch?;
    match watch.result.terminal()? {
        EndState::Failed(_) => Some(("interrupted", None, None)),
        EndState::Cancelled => Some(("cancelled", None, None)),
        EndState::Completed(_) => {
            let status = watch
                .attachment
                .as_ref()?
                .downcast_ref::<iface_harness::CommandStatus>()?;
            let code = i64::from(status.get()?.code);
            Some((
                "completed",
                Some(if code < 0 { 128 - code } else { code }),
                None,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixed(Option<EndState>);
    impl iface_activity::ReclamationResult for Fixed {
        fn terminal(&self) -> Option<EndState> {
            self.0.clone()
        }
    }
    #[test]
    fn monitor_requires_reclamation_and_preserves_the_command_exit() {
        let status = Arc::new(iface_harness::CommandStatus::new());
        let mut watch = ReclamationWatch {
            result: Arc::new(Fixed(None)),
            attachment: Some(status.clone()),
        };
        assert_eq!(recovered_terminal(None), None);
        assert_eq!(recovered_terminal(Some(&watch)), None);
        watch.result = Arc::new(Fixed(Some(EndState::Completed(None))));
        assert_eq!(recovered_terminal(Some(&watch)), None);
        status.call_once(|| iface_harness::CommandExit {
            code: -9,
            diagnostic: None,
        });
        assert_eq!(
            recovered_terminal(Some(&watch)),
            Some(("completed", Some(137), None))
        );
        watch.result = Arc::new(Fixed(Some(EndState::Cancelled)));
        assert_eq!(
            recovered_terminal(Some(&watch)),
            Some(("cancelled", None, None))
        );
    }
}
