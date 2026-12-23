//! A native job and its foreground alarm run on independent scheduler turns.
//! Only the consumer holding the ticket can poll or interrupt. The alarm can
//! release a waiter, but only the running job can publish final bytes.
use super::*;
use iface_activity::{Activity, ReleaseWhen, ResumeState};
use wagent_native_core::Output;

pub(in crate::cli) const TOKEN: &str = "native-job";
pub(super) struct Command {
    pub(super) audit: Option<Box<wagent_native_core::DispatchLog>>,
    pub(super) src: String,
    pub(super) cwd: String,
    pub(super) mode: String,
    pub(super) saved: Option<Turn>,
}
pub(super) enum Turn {
    Sleep(Box<wagent_native_core::Script>, u64),
    Ready(Output),
}
impl Turn {
    // A finished script can only be parked for cancellation cleanup.
    // Its output belongs to the parent and must not be replayed or lost.
    fn waiting_for_child(&self) -> Option<Option<u32>> {
        match self {
            Self::Sleep(script, _) => script.waiting_for_child(),
            Self::Ready(_) => Some(None),
        }
    }
}
struct Reader {
    request: ObjectId,
    offset: u64,
    limit: usize,
    foreground: bool,
    keep: bool,
}
#[derive(Clone)]
struct Snapshot {
    version: u64,
    state: &'static str,
    code: Option<i64>,
    bytes: Vec<u8>,
}
impl Snapshot {
    // shell_output advertises an upper bound in raw bytes. The worker's
    // 64 KiB history also carries the escaped JSON string. An invalid UTF-8
    // page adds a decimal byte array alongside the lossily displayed text.
    // Leave 20 KiB for the envelope and prompt. Even a binary preview fits
    // (at most seven escaped text bytes and four array bytes per octet).
    fn page_len(&self, offset: u64, limit: usize) -> usize {
        let Some(rest) = self.bytes.get(offset as usize..) else {
            return 0; // response() rejects an invalid offset.
        };
        let bytes = &rest[..rest.len().min(limit)];
        let preview = OutputPage::PREVIEW.limit;
        if bytes.len() <= preview {
            return bytes.len();
        }
        if core::str::from_utf8(bytes).is_err() {
            return preview;
        }
        let mut cost = bytes.len();
        for &byte in bytes {
            cost += match byte {
                b'"' | b'\\' => 3,
                b'\t' | b'\n' | b'\r' | 8 | 12 => 2,
                0..=31 => 6,
                _ => 0,
            };
            if cost > 44 * 1024 {
                return preview;
            }
        }
        bytes.len()
    }
}

#[cfg(test)]
#[test]
fn page_cursor_advances_by_the_bytes_that_fit_in_the_envelope() {
    let mut output = Snapshot {
        version: 1,
        state: "completed",
        code: Some(9),
        bytes: vec![b'a'; 2 * OUTPUT_CHUNK + 1],
    };
    assert_eq!(output.page_len(0, OUTPUT_CHUNK), OUTPUT_CHUNK);
    assert_eq!(output.page_len(0, OutputPage::PREVIEW.limit), 4096);
    let mut bytes = Vec::new();
    for b in [0, b'\\', b'"', 255, b'a'] {
        output.bytes.fill(b);
        // Also test invalid UTF-8 combined with maximal JSON escaping.
        output.bytes[0] = 255;
        bytes.clear();
        while bytes.len() < output.bytes.len() {
            let begin = bytes.len();
            let count = output.page_len(begin as u64, OUTPUT_CHUNK);
            assert!((1..=OUTPUT_CHUNK).contains(&count));
            let part = &output.bytes[begin..begin + count];
            let page = file::reply("completed", Some(9), begin, output.bytes.len(), part);
            let encoded = serde_json::to_vec(&json!({"content":page.to_string()})).unwrap();
            assert!(encoded.len() < 45 * 1024);
            assert_eq!(page["next_offset"], begin + count);
            if let Some(raw) = page["bytes"].as_array() {
                bytes.extend(raw.iter().map(|n| n.as_u64().unwrap() as u8));
            } else {
                bytes.extend_from_slice(page["text"].as_str().unwrap().as_bytes());
            }
        }
        assert_eq!(bytes, output.bytes);
        assert_eq!(output.page_len(bytes.len() as u64, OUTPUT_CHUNK), 0);
    }
}
pub(in crate::cli) struct Job {
    caller: CallContext,
    label: Option<u64>,
    control_number: u64,
    consumed: u64,
    lifetime: Arc<dyn ReclamationResult>,
    command: Option<Command>,
    deadline: u64,
    wait_until: u64,
    sleeping: Option<u64>,
    reader: Option<Reader>,
    interrupted: Arc<AtomicBool>,
    alarm: ObjectId,
    worker: ObjectId,
    group: Arc<Group>,
    output: Arc<Snapshot>,
}

impl Job {
    fn observe(&mut self, reader: &mut Reader) -> Arc<Snapshot> {
        reader.limit = self.output.page_len(reader.offset, reader.limit);
        self.consumed = reader.offset + reader.limit as u64;
        self.output.clone()
    }
    // A foreground alarm and completion may race. A reader holds the
    // revision it observed while the worker resumes with a fresh cursor.
    pub(super) fn publish(&mut self, mut part: Output, state: &'static str, code: Option<i64>) {
        if state == "running" && part.stdout.is_empty() && part.stderr.is_empty() {
            return;
        }
        let next = Arc::make_mut(&mut self.output);
        next.state = state;
        next.code = code;
        next.version += 1;
        if next.bytes.is_empty() {
            next.bytes = part.stdout;
        } else {
            next.bytes.append(&mut part.stdout);
        }
        next.bytes.append(&mut part.stderr);
    }
}

fn response(
    id: &ObjectId,
    result: Option<&Snapshot>,
    offset: u64,
    limit: usize,
) -> Result<CallOutcome, CallError> {
    let start = usize::try_from(offset).map_err(error)?;
    let mut value = if let Some(r) = result {
        let end = page_end(start, r.bytes.len(), limit)?;
        file::reply(r.state, r.code, start, r.bytes.len(), &r.bytes[start..end])
    } else {
        if offset != 0 {
            return Err(CallError::InvalidArguments);
        }
        file::reply("running", None, 0, 0, &[])
    };
    value["activity"] = json!(id.to_string());
    value["output"] = json!(
        ObjectId {
            kind: "native-output".into(),
            random: id.random
        }
        .to_string()
    );
    value["version"] = json!(result.map_or(0, |s| s.version));
    Ok(answer(value))
}

impl CommandLine {
    pub(in crate::cli) fn native_run(
        &self,
        c: &CallContext,
        start: &Start,
        src: &str,
        cwd: &str,
        mode: &str,
        wait: u64,
        life: u64,
    ) -> Result<CallOutcome, CallError> {
        if !self.s.workspaces.owns_view(start)?
            || life == 0
            || src.contains('\0')
            || src.len() > MAX_BYTES
            || cwd.len() > 4096
            || self.s.max_job_lifetime_ms.is_some_and(|max| life > max)
        {
            return Err(CallError::InvalidArguments);
        }
        let now = self.s.clock.now_ns();
        let until = |ms: u64| {
            ms.checked_mul(1_000_000)
                .and_then(|t| now.checked_add(t))
                .ok_or(CallError::InvalidArguments)
        };
        let deadline = until(life)?;
        let wait_until = until(wait)?.min(deadline);
        let request = self.request_id()?;
        let (op, label) = match mode.split_once(':') {
            Some((op, n))
                if matches!(op, "open" | "poll" | "send" | "eof" | "join" | "interrupt") =>
            {
                (
                    op,
                    Some(
                        n.parse::<u64>()
                            .ok()
                            .filter(|v| *v != 0)
                            .ok_or(CallError::InvalidArguments)?,
                    ),
                )
            }
            None if matches!(mode, "start" | "resume" | "end" | "once") => (mode, None),
            #[cfg(feature = "native-observation")]
            None if mode == "plain" && self.dispatch_observer.with(|slot| slot.is_some()) => {
                (mode, None)
            }
            _ => return Err(CallError::InvalidArguments),
        };
        let control = label.is_some() && op != "open";
        let (id, offset, number) = if control {
            if match op {
                "interrupt" => src != "\x03",
                "send" => src.is_empty() || src.contains(['\x03', '\x04']),
                _ => !src.is_empty(),
            } {
                return Err(CallError::InvalidArguments);
            }
            self.native_jobs
                .with(|all| {
                    all.iter_mut()
                        .find(|(_, j)| {
                            j.label == label
                                && j.caller.agent == c.agent
                                && j.caller.activity == c.activity
                        })
                        .map(|(id, j)| {
                            j.control_number = j.control_number.saturating_add(1);
                            (id.clone(), j.consumed, j.control_number)
                        })
                })
                .ok_or(CallError::InvalidArguments)?
        } else {
            (
                ObjectId::generate(TOKEN, self.s.entropy.as_ref()).map_err(error)?,
                0,
                0,
            )
        };
        let a = &self.s.activities;
        let lifetime = a
            .watch_reclamation(&c.activity)
            .map_err(error)?
            .ok_or(CallError::InvalidArguments)?
            .result;
        let create = |step| -> Result<ObjectId, CallError> {
            let child = a
                .create(Start {
                    agent: c.agent.clone(),
                    program: self.s.monitor_program.clone(),
                    environment: start.environment.clone(),
                    input: Some(id.clone()),
                    cause: None,
                    parent: Some(c.activity.clone()),
                    resume: ResumeState::System {
                        step,
                        saved: vec![],
                    },
                })
                .map_err(error)?;
            if let Err(e) = a.release(&child, ReleaseWhen::Now) {
                let _ = a.cancel(&child);
                return Err(error(e));
            }
            Ok(child)
        };
        if control {
            // A poll can be accepted before the original shell returns.
            // Number controls on the ticket, independent of flush order.
            // Status here is the control API result; the worker's process
            // status remains in its own trace and in the response page.
            let observe = |result: Result<CallOutcome, CallError>| {
                if let Some((observer, _)) = self.dispatch_observer.with(|slot| slot.clone())
                    && let Some(log) = wagent_native_core::DispatchLog::terminal(src, op)
                {
                    let mut record = log.close(i32::from(result.is_err()));
                    record["activity"] = json!(id.to_string());
                    record["control_number"] = json!(number);
                    record["control_pending"] =
                        json!(matches!(&result, Ok(CallOutcome::Pending(_))));
                    observer(record);
                }
                result
            };
            if matches!(op, "send" | "eof") {
                let channel = self
                    .native_jobs
                    .with(|all| {
                        let j = all.get(&id)?;
                        (j.reader.is_none() && j.output.state == "running").then(|| j.group.clone())
                    })
                    .ok_or(CallError::InvalidArguments)?;
                channel.send(src, op == "eof")?;
            }
            let poll = matches!(op, "poll" | "send" | "eof");
            if !poll || wait == 0 {
                return observe(self.read_native(c, &id, offset, !poll, op == "interrupt", poll));
            }
            // A poll gets its own foreground alarm, but never a new worker or
            // a new lifetime. Arm while holding the same lock as completion.
            let timer = create(1)?;
            let old = self.native_jobs.with(|all| {
                let j = all.get_mut(&id)?;
                if j.reader.is_some() || j.output.state != "running" {
                    return None;
                }
                j.wait_until = wait_until.min(j.deadline);
                j.reader = Some(Reader {
                    request: request.clone(),
                    offset,
                    limit: OUTPUT_CHUNK,
                    foreground: true,
                    keep: true,
                });
                Some(core::mem::replace(&mut j.alarm, timer.clone()))
            });
            if let Some(old) = old {
                let _ = a.cancel(&old);
                a.delegate_to_executor(&timer);
                return observe(Ok(CallOutcome::Pending(request)));
            }
            let _ = a.cancel(&timer);
            return observe(self.read_native(c, &id, offset, false, false, true));
        }
        let worker = create(0)?;
        let alarm = match create(1) {
            Ok(id) => id,
            Err(e) => {
                let _ = a.cancel(&worker);
                return Err(e);
            }
        };
        let directory_times = self.dispatch_observer.with(|slot| slot.as_ref().map(|(_, times)| *times));
        let audit = directory_times.map(|times| {
            let mut log = wagent_native_core::DispatchLog::new(src);
            if times && mode == "once" && !cfg!(feature = "native-observation") {
                log.audit_directory_times(&start.environment.to_string());
            }
            #[cfg(feature = "native-observation")]
            let log = observation::attach(log);
            Box::new(log)
        });
        let job = Job {
            command: Some(Command {
                audit,
                src: src.into(),
                cwd: cwd.into(),
                mode: if label.is_some() { "once" } else { mode }.into(),
                saved: None,
            }),
            caller: c.clone(),
            label,
            control_number: 0,
            consumed: 0,
            lifetime,
            deadline,
            wait_until,
            sleeping: None,
            reader: (wait != 0).then(|| Reader {
                request: request.clone(),
                offset: 0,
                limit: OutputPage::PREVIEW.limit,
                foreground: true,
                keep: label.is_some(),
            }),
            interrupted: Arc::new(AtomicBool::new(false)),
            alarm: alarm.clone(),
            worker: worker.clone(),
            group: Arc::new(Group::new(id.clone(), worker.clone(), label.is_some())),
            output: Arc::new(Snapshot {
                version: 0,
                state: "running",
                code: None,
                bytes: vec![],
            }),
        };
        let mut retired = Vec::new();
        let inserted = self.native_jobs.with(|all| {
            // Detached readers may still be parked on the group or on the
            // scheduler's timer. Remove tickets under the lock and perform
            // all wakeups and child cleanup after releasing it.
            retired.extend(all.extract_if(.., |_, j| {
                j.lifetime.ended_at_ns().is_some() || j.lifetime.terminal().is_some()
            }));
            if all.len() >= 1024
                || all.contains_key(&id)
                || (label.is_some()
                    && all
                        .values()
                        .any(|j| j.caller.activity == c.activity && j.label == label))
            {
                return false;
            }
            all.insert(id.clone(), job);
            true
        });
        for (_, stale) in retired {
            if stale.output.state == "running" {
                stale.interrupted.store(true, Ordering::Release);
                stale.group.close(a.as_ref());
                if let Some(deadline_ns) = stale.sleeping {
                    a.interrupt_wait(&stale.worker, &WaitCondition::Timer { deadline_ns });
                }
                let _ = a.cancel(&stale.alarm);
            }
        }
        if !inserted {
            let _ = a.cancel(&alarm);
            let _ = a.cancel(&worker);
            return Err(error("native job limit"));
        }
        a.delegate_to_executor(&alarm);
        a.delegate_to_executor(&worker);
        if wait == 0 {
            response(&id, None, 0, 0)
        } else {
            Ok(CallOutcome::Pending(request))
        }
    }

    pub(in crate::cli) fn native_page(
        &self,
        c: &CallContext,
        id: &ObjectId,
        offset: u64,
        wait: bool,
        cancel: bool,
    ) -> Result<CallOutcome, CallError> {
        self.read_native(c, id, offset, wait, cancel, false)
    }
    fn read_native(
        &self,
        c: &CallContext,
        id: &ObjectId,
        offset: u64,
        wait: bool,
        cancel: bool,
        keep: bool,
    ) -> Result<CallOutcome, CallError> {
        let request = self.request_id()?;
        let mut wake = None;
        let mut limit = OUTPUT_CHUNK;
        let (result, pending) = self.native_jobs.with(|all| {
            let j = all.get_mut(id).ok_or(CallError::InvalidArguments)?;
            if j.caller.agent != c.agent || j.caller.activity != c.activity {
                return Err(CallError::InvalidArguments);
            }
            if offset > j.output.bytes.len() as u64 {
                return Err(CallError::InvalidArguments);
            }
            if j.output.state != "running" {
                let done = j.output.clone();
                limit = done.page_len(offset, limit);
                if keep {
                    j.consumed = offset + limit as u64;
                } else if offset + limit as u64 == done.bytes.len() as u64 {
                    all.remove(id);
                }
                return Ok((Some(done), false));
            }
            if wait && j.reader.is_some() {
                return Err(CallError::InvalidArguments);
            }
            if cancel {
                j.interrupted.store(true, Ordering::Release);
                j.group.changed.signal();
                wake = j
                    .sleeping
                    .map(|deadline_ns| (j.worker.clone(), WaitCondition::Timer { deadline_ns }));
            }
            if wait {
                j.reader = Some(Reader {
                    request: request.clone(),
                    offset,
                    limit: OUTPUT_CHUNK,
                    foreground: false,
                    keep,
                });
            }
            if !wait {
                limit = j.output.page_len(offset, limit);
                if keep {
                    j.consumed = offset + limit as u64;
                }
            }
            Ok(((!wait).then(|| j.output.clone()), wait))
        })?;
        if let Some((worker, timer)) = wake {
            self.s.activities.interrupt_wait(&worker, &timer);
        }
        if pending {
            Ok(CallOutcome::Pending(request))
        } else {
            response(id, result.as_deref(), offset, limit)
        }
    }

    pub(in crate::cli) fn advance_native(&self, activity: &Activity) -> Result<(), CallError> {
        let id = activity
            .start
            .input
            .as_ref()
            .ok_or(CallError::InvalidArguments)?;
        let a = &self.s.activities;
        let now = self.s.clock.now_ns();
        if matches!(activity.resume, ResumeState::System { step: 2, .. }) {
            let parent = self.native_jobs.with(|all| {
                let j = all.get(id)?;
                Some((
                    j.caller.clone(),
                    j.deadline,
                    j.interrupted.clone(),
                    j.group.clone(),
                ))
            });
            if let Some((c, deadline, stop, group)) = parent {
                if group.execute(self, activity, &c, deadline, &stop) {
                    return Ok(());
                }
                // Reap on the shell worker. Never wake an independent sleep
                // or a wait whose other selected children are still live.
                let waiter = self.native_jobs.with(|all| {
                    let job = all.get(id)?;
                    let pid = job.command.as_ref()?.saved.as_ref()?.waiting_for_child()?;
                    Some((job.worker.clone(), job.sleeping?, pid))
                });
                if let Some((worker, deadline_ns, pid)) = waiter
                    && !group.pending(pid)
                {
                    a.interrupt_wait(&worker, &WaitCondition::Timer { deadline_ns });
                }
            }
            return a
                .finish(&activity.id, EndState::Completed(None))
                .map_err(error);
        }
        let alarm = self.native_jobs.with(|all| {
            let j = all.get_mut(id)?;
            if activity.id != j.alarm {
                return None;
            }
            let reader = if now >= j.wait_until
                && j.wait_until < j.deadline
                && j.output.state == "running"
                && j.reader.as_ref().is_some_and(|r| r.foreground)
            {
                j.reader.take().map(|mut r| {
                    let stream = j.observe(&mut r);
                    (r, stream)
                })
            } else {
                None
            };
            Some((j.caller.activity.clone(), j.wait_until, reader))
        });
        if let Some((owner, until, reader)) = alarm {
            if now < until {
                return a
                    .wait(
                        &activity.id,
                        activity.resume.clone(),
                        WaitCondition::Timer { deadline_ns: until },
                    )
                    .map_err(error);
            }
            if let Some((r, stream)) = reader {
                self.send_native(
                    &owner,
                    r.request,
                    response(id, Some(&stream), r.offset, r.limit),
                )?;
            }
            return a
                .finish(&activity.id, EndState::Completed(None))
                .map_err(error);
        }
        let task = self.native_jobs.with(|all| {
            let j = all.get_mut(id)?;
            if j.worker != activity.id {
                return None;
            }
            j.sleeping = None;
            Some((
                j.caller.clone(),
                j.command.take()?,
                j.deadline,
                j.interrupted.clone(),
                j.group.clone(),
            ))
        });
        let Some((caller, mut command, deadline, interrupted, group)) = task else {
            return a
                .finish(&activity.id, EndState::Completed(None))
                .map_err(error);
        };
        let turn = match a.get_shared(&caller.activity) {
            Ok(parent) if !matches!(parent.state, State::Ended(_)) => self
                .execute_native(
                    &caller,
                    &parent.start,
                    &mut command,
                    deadline,
                    &interrupted,
                    &group,
                )
                .unwrap_or_else(|e| Turn::Ready(Output::error(125, reason(e)))),
            _ => Turn::Ready(Output::error(130, "owner ended")),
        };
        let result = match turn {
            Turn::Ready(o)
                if !interrupted.load(Ordering::Acquire)
                    || self.s.clock.now_ns() >= deadline
                    || !group.reap_interrupted(a.as_ref()) =>
            {
                o
            }
            mut parked => {
                let target = parked.waiting_for_child();
                let draining = matches!(parked, Turn::Ready(_));
                let (deadline_ns, part) = match &mut parked {
                    Turn::Sleep(script, ns) => {
                        let until = if target.is_some() {
                            deadline
                        } else {
                            self.s.clock.now_ns().saturating_add(*ns).min(deadline)
                        };
                        (until, Some(script.take_output()))
                    }
                    Turn::Ready(_) => (deadline, None),
                };
                command.saved = Some(parked);
                let armed = self.native_jobs.with(|all| {
                    let Some(j) = all.get_mut(id) else {
                        return false;
                    };
                    if let Some(part) = part {
                        j.publish(part, "running", None);
                    }
                    j.command = Some(command);
                    j.sleeping = Some(deadline_ns);
                    true
                });
                if !armed {
                    return a
                        .finish(&activity.id, EndState::Completed(None))
                        .map_err(error);
                }
                let on = WaitCondition::Timer { deadline_ns };
                a.wait(&activity.id, activity.resume.clone(), on.clone())
                    .map_err(error)?;
                // Completion, closure and interruption can race registration.
                // A cleanup wait has already handled the interrupt. Waking it
                // for the same bit again would spin until the last child exits.
                if (!draining && interrupted.load(Ordering::Acquire))
                    || target.is_some_and(|pid| !group.pending(pid))
                {
                    a.interrupt_wait(&activity.id, &on);
                }
                return Ok(());
            }
        };
        group.close(a.as_ref());
        let finished = self.s.clock.now_ns();
        let status = result.status;
        let mut stop_timer = None;
        // Deciding who owns the first reply and publishing the result are
        // one operation. A late alarm cannot send another running response.
        let ready = self.native_jobs.with(|all| {
            let j = all.get_mut(id)?;
            stop_timer = Some(j.alarm.clone());
            let state = if finished >= deadline {
                "timed_out"
            } else if interrupted.load(Ordering::Acquire) {
                "cancelled"
            } else {
                "completed"
            };
            let code = if j.label.is_some() && state == "cancelled" {
                Some(130)
            } else {
                (state == "completed").then_some(result.status as i64)
            };
            let mut reader = j.reader.take();
            let late = reader
                .as_mut()
                .filter(|r| r.foreground && finished >= j.wait_until && finished < deadline)
                .map(|r| j.observe(r));
            j.publish(result, state, code);
            let mut r = reader?;
            if let Some(stream) = late {
                return Some((r, stream));
            }
            let stream = j.observe(&mut r);
            if !r.keep && j.consumed == stream.bytes.len() as u64 {
                all.remove(id);
            }
            Some((r, stream))
        });
        if let Some(timer) = stop_timer {
            let _ = a.cancel(&timer);
        }
        // Publish and disarm before formatting trace data. A foreground
        // alarm must not win simply because a large audit took time to encode.
        if let Some(log) = command.audit.take()
            && let Some((observer, _)) = self.dispatch_observer.with(|slot| slot.clone())
        {
            let mut record = log.close(status);
            record["activity"] = json!(id.to_string());
            observer(record);
        }
        if let Some((r, done)) = ready {
            self.send_native(
                &caller.activity,
                r.request,
                response(id, Some(&done), r.offset, r.limit),
            )?;
        }
        a.finish(&activity.id, EndState::Completed(None))
            .map_err(error)
    }
    fn send_native(
        &self,
        owner: &ObjectId,
        request: ObjectId,
        result: Result<CallOutcome, CallError>,
    ) -> Result<(), CallError> {
        if !self
            .s
            .activities
            .get_shared(owner)
            .is_ok_and(|a| !matches!(a.state, State::Ended(_)))
        {
            return Ok(());
        }
        self.s
            .host
            .deliver_reply(owner, Reply::Interface { request, result })
            .map_err(CallError::Failed)
    }
}
