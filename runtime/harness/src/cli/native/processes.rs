//! A private child table for one native shell invocation. Pids never address
//! other assignments. Each child is a real bounded monitor activity sharing the
//! parent's file view and deadline. No table lock spans execution or a wait.
use super::*;
#[cfg(test)]
mod tests;
#[cfg(target_os = "none")]
use agent_base::carriers::Event;
// Host harness tests use a synthetic clock, without APIC carrier stacks.
// Return early so each waiter can recheck that clock and its stop token.
#[cfg(not(target_os = "none"))]
pub(super) struct Event(core::sync::atomic::AtomicU64);
#[cfg(not(target_os = "none"))]
impl Event {
    fn new() -> Self {
        Self(core::sync::atomic::AtomicU64::new(0))
    }
    pub(super) fn generation(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
    pub(super) fn signal(&self) {
        self.0.fetch_add(1, Ordering::Release);
    }
    pub(super) fn wait_until_ns(&self, observed: u64, _: u64) {
        if self.generation() == observed {
            core::hint::spin_loop();
        }
    }
}
use core::num::NonZeroU32;
use core::sync::atomic::AtomicU8;
use iface_activity::{Activity, ReleaseWhen, ResumeState};
use wagent_native_core::{
    ChildActivities, ChildError, ChildTask, DispatchLog, NativeContext, NativeResponse, Output,
    Script, Step, Timer,
};

enum Work {
    Shell(Script),
    Task(ChildTask),
}

// The owner survives the transition from queued to running. A package
// claim must never cancel or consume a background job (or vice versa).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    Shell,
    Package,
}

type Reply = Result<NativeResponse, ChildError>;

fn status(reply: &Reply) -> i32 {
    match reply {
        Ok(response) => response.status,
        Err(ChildError::Cancelled) => 130,
        Err(_) => 125,
    }
}

fn shell_reply(out: Output) -> Reply {
    Ok(NativeResponse {
        v: 1,
        status: out.status,
        stdout: out.stdout,
        stderr: out.stderr,
        ..Default::default()
    })
}

fn task_reply(r: NativeResponse) -> Reply {
    if r.v != 1 || !(0..=255).contains(&r.status) {
        return Err(ChildError::Failed);
    }
    // Only the package that made the claim receives the private delta.
    // Its final workspace publication still has to pass core authorization.
    let mut space = MAX_BYTES;
    if r.writes.len() + r.removes.len() + r.mkdirs.len() > 1024 {
        return Err(ChildError::Limit);
    }
    for n in [r.stdout.len(), r.stderr.len()]
        .into_iter()
        .chain(r.writes.iter().map(|(p, f)| p.len() + f.data.len()))
        .chain(r.removes.iter().chain(r.mkdirs.keys()).map(String::len))
    {
        space = space.checked_sub(n).ok_or(ChildError::Limit)?;
    }
    Ok(r)
}

struct Sleep {
    until: u64,
    log: Option<Box<DispatchLog>>,
}

struct Child {
    name: String,
    owner: Owner,
    ignore_int: bool,
    id: ObjectId,
    signal: Arc<AtomicU8>,
    state: ChildState,
}

enum ChildState {
    Queued(Work, Option<Sleep>),
    Running,
    // Once returned, signals can no longer change the exit status. Waiters
    // can consume it only after the worker finishes publishing its trace.
    Returned { result: Reply, ready: bool },
}
impl Child {
    fn ready(&self) -> bool {
        matches!(self.state, ChildState::Returned { ready: true, .. })
    }
    fn timer(&self) -> Option<(ObjectId, u64)> {
        match &self.state {
            ChildState::Queued(_, Some(s)) => Some((self.id.clone(), s.until)),
            _ => None,
        }
    }
    fn claim(&mut self) -> Option<(Work, Option<Sleep>)> {
        if !matches!(self.state, ChildState::Queued(..)) {
            return None;
        }
        let ChildState::Queued(work, sleep) =
            core::mem::replace(&mut self.state, ChildState::Running)
        else {
            unreachable!()
        };
        Some((work, sleep))
    }
}
struct Table {
    next: u32,
    children: BTreeMap<u32, Child>,
}
pub(super) struct Group {
    pub(super) job: ObjectId,
    worker: ObjectId,
    input: Option<ThreadLock<Input>>,
    table: ThreadLock<Table>,
    pub(super) closed: AtomicBool,
    pub(super) changed: Event,
}
#[derive(Default)]
struct Input {
    // Keep one bounded log. Each byte is scanned for a newline just once.
    bytes: Vec<u8>,
    consumed: usize,
    scanned: usize,
    eof: bool,
}
impl Input {
    fn line(&mut self) -> Option<Option<Vec<u8>>> {
        let rest = &self.bytes[self.scanned..];
        if let Some(i) = rest.iter().position(|&c| c == b'\n') {
            self.scanned += i + 1;
        } else {
            self.scanned = self.bytes.len();
            if !self.eof {
                return None;
            }
            if self.consumed == self.scanned {
                return Some(None);
            }
        }
        let line = self.bytes[self.consumed..self.scanned].to_vec();
        self.consumed = self.scanned;
        Some(Some(line))
    }
}
impl Group {
    pub(super) fn new(job: ObjectId, worker: ObjectId, terminal: bool) -> Self {
        Self {
            job,
            worker,
            input: terminal.then(|| ThreadLock::new(Input::default())),
            table: ThreadLock::new(Table {
                next: 2,
                children: BTreeMap::new(),
            }),
            closed: AtomicBool::new(false),
            changed: Event::new(),
        }
    }
    pub(super) fn terminal(&self) -> bool {
        self.input.is_some()
    }
    pub(super) fn send(&self, text: &str, eof: bool) -> Result<(), CallError> {
        self.input
            .as_ref()
            .ok_or(CallError::InvalidArguments)?
            .with(|input| {
                if input.eof
                    || self.closed.load(Ordering::Acquire)
                    || input.bytes.len() + text.len() > MAX_BYTES
                {
                    return Err(CallError::InvalidArguments);
                }
                input.bytes.extend_from_slice(text.as_bytes());
                input.eof = eof;
                Ok(())
            })?;
        self.changed.signal();
        Ok(())
    }
    /// Called only after the job stop token is set. Reap actual returns and
    /// wake stopped children without removing their tickets. The parent parks
    /// on its original deadline while any worker still owns a continuation.
    pub(super) fn reap_interrupted(&self, activities: &dyn Activities) -> bool {
        let (pending, timers) = self.table.with(|t| {
            t.children.retain(|_, c| !c.ready());
            (
                !t.children.is_empty(),
                t.children
                    .values()
                    .filter_map(Child::timer)
                    .collect::<Vec<_>>(),
            )
        });
        for (id, deadline_ns) in timers {
            activities.interrupt_wait(&id, &WaitCondition::Timer { deadline_ns });
        }
        pending
    }
    pub(super) fn close(&self, activities: &dyn Activities) {
        self.closed.store(true, Ordering::Release);
        let children = self.table.with(|t| core::mem::take(&mut t.children));
        // A pager holds its own reference to the signal and may outlive
        // the table entry. Stop its reads too, keeping any earlier signal.
        for child in children.values() {
            let _ = child
                .signal
                .compare_exchange(0, 15, Ordering::AcqRel, Ordering::Acquire);
            if let Some((id, deadline_ns)) = child.timer() {
                activities.interrupt_wait(&id, &WaitCondition::Timer { deadline_ns });
            }
        }
        self.changed.signal();
    }
    pub(super) fn list(&self) -> Vec<(u32, String, bool)> {
        self.table.with(|t| {
            t.children
                .iter()
                .map(|(&pid, c)| (pid, c.name.clone(), c.ready()))
                .collect()
        })
    }
    pub(super) fn pending(&self, pid: Option<u32>) -> bool {
        self.table.with(|t| match pid {
            Some(p) => t.children.get(&p).is_some_and(|c| !c.ready()),
            None => t.children.values().any(|c| !c.ready()),
        })
    }
    pub(super) fn signal(&self, pid: u32, sig: u8, activities: &dyn Activities) -> CmdResult<()> {
        let wake = self.table.with(|t| {
            let c = t
                .children
                .get(&pid)
                .filter(|c| !matches!(c.state, ChildState::Returned { .. }))
                .ok_or("kill: no such process")?;
            if sig != 0 && !(sig == 2 && c.ignore_int) {
                c.signal.store(sig, Ordering::Release);
                return Ok(c.timer());
            }
            Ok::<_, String>(None)
        })?;
        if let Some((id, deadline_ns)) = wake {
            activities.interrupt_wait(&id, &WaitCondition::Timer { deadline_ns });
        }
        self.changed.signal();
        Ok(())
    }
    /// True means the scheduler now owns this continuation. The caller
    /// must leave the activity alive and must not wake its parent yet.
    pub(super) fn execute(
        &self,
        cli: &CommandLine,
        activity: &Activity,
        caller: &CallContext,
        deadline: u64,
        stop: &Arc<AtomicBool>,
    ) -> bool {
        let task = self.table.with(|t| {
            let (&pid, c) = t.children.iter_mut().find(|(_, c)| c.id == activity.id)?;
            let (work, sleep) = c.claim()?;
            Some((pid, work, c.signal.clone(), sleep))
        });
        let Some((pid, work, signal, sleep)) = task else {
            return false;
        };
        // The monitor's input identifies the job. Only the original private
        // assignment carries the authority to fill a missing destination.
        let owner = cli.s.activities.get_shared(&caller.activity);
        let Some(owner) = owner.ok().filter(|a| {
            a.start.environment == activity.start.environment && !matches!(a.state, State::Ended(_))
        }) else {
            // The child has been claimed. Its parent must see a terminal
            // result on every path, including failure to recover the owner.
            self.complete(pid, Err(ChildError::Unavailable), |_| {});
            return false;
        };
        let observer = cli.dispatch_observer.with(|slot| slot.as_ref().map(|(emit, _)| emit.clone()));
        let mut log = match sleep {
            Some(s) => s.log,
            None => observer
                .as_ref()
                .and_then(|_| DispatchLog::child(pid))
                .map(|log| {
                    #[cfg(feature = "native-observation")]
                    let log = observation::attach(log);
                    Box::new(log)
                }),
        };
        let mut view = View {
            output: RefCell::new(None),
            audit: RefCell::new(log.as_deref_mut()),
            cli,
            caller,
            start: &owner.start,
            deadline,
            interrupted: stop,
            group: self,
            pid: core::num::NonZeroU32::new(pid).expect("child ids start at two"),
            signal: Some(&signal),
        };
        let result = match work {
            Work::Task(task) => {
                let stop = || view.cancelled() || view.interrupted();
                if stop() {
                    Err(ChildError::Cancelled)
                } else {
                    if let Some(log) = view.audit.borrow_mut().as_deref_mut() {
                        log.begin_task();
                    }
                    let reply = task(NativeContext {
                        pid: Some(view.pid),
                        timer: Some(&view),
                        cancelled: &stop,
                        snapshot: None,
                    });
                    let result = if stop() {
                        Err(ChildError::Cancelled)
                    } else {
                        task_reply(reply)
                    };
                    if let Some(log) = view.audit.borrow_mut().as_deref_mut() {
                        log.finish(status(&result));
                    }
                    result
                }
            }
            Work::Shell(_) if view.cancelled() || view.interrupted() => Err(ChildError::Cancelled),
            Work::Shell(script) => match script.advance(&mut view) {
                Step::Done(_, out) => shell_reply(out),
                Step::Sleep {
                    script,
                    nanoseconds,
                } => {
                    let until = view.now_ns().saturating_add(nanoseconds).min(deadline);
                    // Sleeping children must release their carrier stacks too.
                    // Publish before registering the wait, then recheck both
                    // cancellation sources so a signal cannot miss the timer.
                    let saved = self.table.with(|t| {
                        let child = t.children.get_mut(&pid)?;
                        child.state = ChildState::Queued(
                            Work::Shell(script),
                            Some(Sleep {
                                until,
                                log: log.take(),
                            }),
                        );
                        Some(())
                    });
                    if saved.is_none() {
                        return false;
                    }
                    let timer = WaitCondition::Timer { deadline_ns: until };
                    let a = &cli.s.activities;
                    if a.wait(&activity.id, activity.resume.clone(), timer.clone())
                        .is_ok()
                    {
                        if signal.load(Ordering::Acquire) != 0
                            || stop.load(Ordering::Acquire)
                            || self.closed.load(Ordering::Acquire)
                        {
                            a.interrupt_wait(&activity.id, &timer);
                        }
                        return true;
                    }
                    log = self.table.with(|t| {
                        let child = t.children.get_mut(&pid)?;
                        child.claim()?.1?.log
                    });
                    shell_reply(Output::error(125, "child timer unavailable"))
                }
            },
        };
        let exit = status(&result);
        self.complete(pid, result, |published| {
            if let (Some(log), Some(observer)) = (log, observer) {
                let mut record = log.close(published.unwrap_or(exit));
                if published.is_none() {
                    // This is the worker's own return, never a reaped exit code.
                    record["detached"] = true.into();
                    record["complete"] = false.into();
                }
                record["activity"] = json!(self.job.to_string());
                record["child_pid"] = json!(pid);
                observer(record);
            }
        });
        false
    }
    fn complete(&self, pid: u32, mut result: Reply, report: impl FnOnce(Option<i32>)) {
        let status = self.table.with(|t| {
            let child = t.children.get_mut(&pid)?;
            let sig = child.signal.load(Ordering::Acquire);
            if sig != 0 {
                match (&mut result, child.owner) {
                    (_, Owner::Package) => result = Err(ChildError::Cancelled),
                    (Ok(out), Owner::Shell) => out.status = 128 + i32::from(sig),
                    (Err(_), Owner::Shell) => {
                        result = shell_reply(Output {
                            status: 128 + i32::from(sig),
                            ..Default::default()
                        })
                    }
                }
            }
            let code = status(&result);
            child.state = ChildState::Returned {
                result,
                ready: false,
            };
            Some(code)
        });
        // The observer may allocate or call back into the runtime. Keep it
        // outside the lock, but do not let a racing wait overtake it.
        report(status);
        if status.is_some() {
            self.table.with(|t| {
                if let Some(Child {
                    state: ChildState::Returned { ready, .. },
                    ..
                }) = t.children.get_mut(&pid)
                {
                    *ready = true;
                }
            });
        }
        self.changed.signal();
    }
}

impl wagent_native_core::Terminal for View<'_> {
    fn read_line(&self) -> CmdResult<Option<Vec<u8>>> {
        let input = self.group.input.as_ref().ok_or("no terminal")?;
        loop {
            let observed = self.group.changed.generation();
            self.check()?;
            if let Some(line) = input.with(Input::line) {
                return Ok(line);
            }
            self.group.changed.wait_until_ns(observed, self.deadline);
        }
    }
    fn publish(&self, part: Output) -> CmdResult<()> {
        self.check()?;
        self.cli.native_jobs.with(|jobs| {
            let job = jobs.get_mut(&self.group.job).ok_or("job ended")?;
            job.publish(part, "running", None);
            Ok(())
        })
    }
}

#[cfg(test)]
#[test]
fn interrupt_one_sleeping_child_and_close_the_rest() {
    use crate::tests::{test_registry, wake_start};
    let registry = test_registry();
    let a = registry.require::<Arc<dyn Activities>>().as_ref();
    let env = registry
        .require::<Arc<dyn Environments>>()
        .create()
        .unwrap();
    a.set_manual_claims(true);
    let start = wake_start(&env);
    let group = Group::new(start.agent.clone(), start.agent.clone(), false);
    let until = 9_000_000_000;
    let timer = WaitCondition::Timer { deadline_ns: until };
    let child = |pid, ignore_int| {
        let id = a.create(start.clone()).unwrap();
        assert_eq!(a.next_shared(0).unwrap().id, id);
        a.wait(&id, start.resume.clone(), timer.clone()).unwrap();
        group.table.with(|t| {
            t.children.insert(
                pid,
                Child {
                    name: "sleep".into(),
                    id: id.clone(),
                    signal: Arc::new(AtomicU8::new(0)),
                    owner: Owner::Shell,
                    ignore_int,
                    state: ChildState::Queued(
                        Work::Shell(Script::new(Session::new("/").unwrap(), "echo awake").unwrap()),
                        Some(Sleep { until, log: None }),
                    ),
                },
            );
        });
        id
    };
    let first = child(2, false);
    let second = child(3, true);
    group.signal(2, 0, a).unwrap();
    group.signal(3, 2, a).unwrap();
    assert!(a.next_shared(0).is_none());
    group.signal(2, 2, a).unwrap();
    assert_eq!(a.next_shared(0).unwrap().id, first);
    group.complete(2, shell_reply(Output::default()), |status| {
        assert_eq!(status, Some(130))
    });
    assert!(group.signal(2, 15, a).is_err());
    assert!(a.next_shared(0).is_none());
    // Cancellation wakes a parked child, but the parent cannot reclaim
    // its ticket before the real worker has returned and reported.
    assert!(group.reap_interrupted(a));
    assert_eq!(a.next_shared(0).unwrap().id, second);
    assert!(group.pending(Some(3)));
    group
        .table
        .with(|t| assert!(t.children.get_mut(&3).unwrap().claim().is_some()));
    group.complete(3, shell_reply(Output::error(130, "stopped")), |status| {
        assert_eq!(status, Some(130));
        assert!(group.reap_interrupted(a));
        assert!(group.pending(None));
        assert!(group.signal(3, 15, a).is_err());
    });
    assert!(!group.reap_interrupted(a));
    assert!(group.list().is_empty());

    // Forced owner teardown still detaches an outstanding worker.
    let last = child(4, false);
    group.close(a);
    assert_eq!(a.next_shared(0).unwrap().id, last);
    group.complete(4, shell_reply(Output::default()), |status| {
        assert_eq!(status, None)
    });
    assert!(!group.pending(None));
    assert!(a.signal(&timer).is_empty());
}
impl View<'_> {
    pub(super) fn spawn_child(&self, name: &str, script: Script) -> CmdResult<u32> {
        self.check()?;
        if self.signal.is_some() || name.len() > 256 {
            return Err("invalid background command".into());
        }
        self.launch(name, Work::Shell(script))
            .map(NonZeroU32::get)
            .map_err(|e| {
                match e {
                    ChildError::Limit => "background process limit",
                    ChildError::Cancelled => "cancelled",
                    ChildError::Unavailable => "job ended",
                    ChildError::Failed => "child activity failed",
                }
                .into()
            })
    }

    fn launch(&self, name: &str, work: Work) -> Result<NonZeroU32, ChildError> {
        if self.signal.is_some() {
            return Err(ChildError::Unavailable);
        }
        if self.cancelled() {
            return Err(ChildError::Cancelled);
        }
        let (owner, ignore_int) = match &work {
            Work::Shell(script) => (Owner::Shell, script.is_async_list()),
            Work::Task(_) => (Owner::Package, false),
        };
        let a = &self.cli.s.activities;
        let pid = self.group.table.with(|t| {
            if t.children.len() >= 16 || t.next >= 1026 {
                return Err(ChildError::Limit);
            }
            let pid = t.next;
            t.next += 1;
            Ok(pid)
        })?;
        let id = a
            .create(Start {
                agent: self.caller.agent.clone(),
                program: self.cli.s.monitor_program.clone(),
                environment: self.start.environment.clone(),
                input: Some(self.group.job.clone()),
                cause: None,
                parent: Some(self.group.worker.clone()),
                resume: ResumeState::System {
                    step: 2,
                    saved: vec![],
                },
            })
            .map_err(|_| ChildError::Failed)?;
        let attached = self.group.table.with(|t| {
            if self.group.closed.load(Ordering::Acquire) {
                return false;
            }
            t.children.insert(
                pid,
                Child {
                    name: name.into(),
                    owner,
                    ignore_int,
                    id: id.clone(),
                    state: ChildState::Queued(work, None),
                    signal: Arc::new(AtomicU8::new(0)),
                },
            );
            true
        });
        if !attached {
            let _ = a.cancel(&id);
            return Err(ChildError::Unavailable);
        }
        if a.release(&id, ReleaseWhen::Now).is_err() {
            self.group.table.with(|t| t.children.remove(&pid));
            let _ = a.cancel(&id);
            return Err(ChildError::Failed);
        }
        a.delegate_to_executor(&id);
        Ok(NonZeroU32::new(pid).expect("child ids start at two"))
    }
    // Both APIs wait for publication, including the observer's return.
    // Check the generation before the predicate so a racing wake is not
    // lost. A package claim is single-use even if its owner is interrupted.
    fn wait_one(&self, pid: u32, owner: Owner) -> Reply {
        if self.signal.is_some() {
            return Err(ChildError::Unavailable);
        }
        loop {
            let seen = self.group.changed.generation();
            if owner == Owner::Shell && self.cancelled() {
                return Err(ChildError::Cancelled);
            }
            let expired = self.now_ns() >= self.deadline;
            let result = self.group.table.with(|t| {
                let Some(c) = t.children.get(&pid).filter(|c| c.owner == owner) else {
                    return Err(ChildError::Unavailable);
                };
                if !c.ready() {
                    if !expired {
                        return Ok(None);
                    }
                    let _ = c
                        .signal
                        .compare_exchange(0, 15, Ordering::AcqRel, Ordering::Acquire);
                }
                Ok(t.children.remove(&pid))
            })?;
            if let Some(c) = result {
                return match c.state {
                    ChildState::Returned {
                        result,
                        ready: true,
                    } => result,
                    _ => Err(ChildError::Cancelled),
                };
            }
            self.group.changed.wait_until_ns(seen, self.deadline);
        }
    }

    pub(super) fn wait_child(&self, pid: Option<u32>) -> CmdResult<Output> {
        if self.signal.is_some() {
            return Err("wait: not a child process".into());
        }
        let mut result = Output::default();
        loop {
            self.check()?;
            let Some(p) = pid.or_else(|| {
                self.group.table.with(|t| {
                    t.children
                        .iter()
                        .find_map(|(&p, c)| (c.owner == Owner::Shell).then_some(p))
                })
            }) else {
                return Ok(result);
            };
            let mut out = match self.wait_one(p, Owner::Shell) {
                Ok(out) => out,
                Err(ChildError::Unavailable) => return Err("wait: not a child process".into()),
                Err(e) => return Ok(Output::error(status(&Err(e)), "child activity stopped")),
            };
            if pid.is_some() {
                return Ok(Output {
                    status: out.status,
                    stdout: out.stdout,
                    stderr: out.stderr,
                });
            }
            if result.stdout.len() + result.stderr.len() + out.stdout.len() + out.stderr.len()
                > MAX_BYTES
            {
                return Err("wait: output limit".into());
            }
            result.stdout.append(&mut out.stdout);
            result.stderr.append(&mut out.stderr);
        }
    }
}

impl ChildActivities for View<'_> {
    fn submit(&self, task: ChildTask) -> Result<NonZeroU32, ChildError> {
        let pid = self.launch("native.task", Work::Task(task))?;
        if let Some(log) = self.audit.borrow_mut().as_deref_mut() {
            log.spawned(pid.get());
        }
        Ok(pid)
    }

    fn cancel(&self, pid: NonZeroU32) {
        if self.signal.is_some() {
            return;
        }
        self.group.table.with(|t| {
            if let Some(c) = t.children.get(&pid.get())
                && c.owner == Owner::Package
                && !matches!(c.state, ChildState::Returned { .. })
            {
                let _ = c
                    .signal
                    .compare_exchange(0, 15, Ordering::AcqRel, Ordering::Acquire);
            }
        });
        self.group.changed.signal();
    }

    fn reap(&self, pid: NonZeroU32) -> Reply {
        if let Some(log) = self.audit.borrow_mut().as_deref_mut() {
            log.begin_wait();
        }
        let result = self.wait_one(pid.get(), Owner::Package);
        if let Some(log) = self.audit.borrow_mut().as_deref_mut() {
            log.finish(status(&result));
        }
        result
    }
}
