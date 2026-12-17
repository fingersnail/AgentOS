//! A private child table for one native shell invocation. Pids never address
//! other assignments. Each child is a real bounded monitor activity sharing the
//! parent's file view and deadline. No table lock spans execution or a wait.
use super::*;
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
use core::sync::atomic::AtomicU8;
use iface_activity::{Activity, ReleaseWhen, ResumeState};
use wagent_native_core::{Output, Script, Step, Timer};

struct Child {
    name: String,
    ignore_int: bool,
    id: ObjectId,
    signal: Arc<AtomicU8>,
    pending: Option<Script>,
    completed: Option<Output>,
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
    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let children = self.table.with(|t| core::mem::take(&mut t.children));
        // A pager holds its own reference to the signal and may outlive
        // the table entry. Stop its reads too, keeping any earlier signal.
        for child in children.values() {
            let _ = child
                .signal
                .compare_exchange(0, 15, Ordering::AcqRel, Ordering::Acquire);
        }
        self.changed.signal();
    }
    pub(super) fn list(&self) -> Vec<(u32, String, bool)> {
        self.table.with(|t| {
            t.children
                .iter()
                .map(|(&pid, c)| (pid, c.name.clone(), c.completed.is_some()))
                .collect()
        })
    }
    pub(super) fn pending(&self, pid: Option<u32>) -> bool {
        self.table.with(|t| match pid {
            Some(p) => t.children.get(&p).is_some_and(|c| c.completed.is_none()),
            None => t.children.values().any(|c| c.completed.is_none()),
        })
    }
    pub(super) fn signal(&self, pid: u32, sig: u8) -> CmdResult<()> {
        self.table.with(|t| {
            let c = t
                .children
                .get(&pid)
                .filter(|c| c.completed.is_none())
                .ok_or("kill: no such process")?;
            if sig != 0 && !(sig == 2 && c.ignore_int) {
                c.signal.store(sig, Ordering::Release);
            }
            Ok::<_, String>(())
        })?;
        self.changed.signal();
        Ok(())
    }
    pub(super) fn execute(
        &self,
        cli: &CommandLine,
        activity: &Activity,
        caller: &CallContext,
        deadline: u64,
        stop: &Arc<AtomicBool>,
    ) {
        let task = self.table.with(|t| {
            let (&pid, c) = t.children.iter_mut().find(|(_, c)| c.id == activity.id)?;
            Some((pid, c.pending.take()?, c.signal.clone()))
        });
        let Some((pid, mut script, signal)) = task else {
            return;
        };
        // The monitor's input identifies the job. Only the original private
        // assignment carries the authority to fill a missing destination.
        let owner = cli.s.activities.get_shared(&caller.activity);
        let Some(owner) = owner.ok().filter(|a| {
            a.start.environment == activity.start.environment && !matches!(a.state, State::Ended(_))
        }) else {
            // The child has been claimed. Its parent must see a terminal
            // result on every path, including failure to recover the owner.
            self.complete(pid, Output::error(125, "child assignment unavailable"));
            return;
        };
        let observer = cli.dispatch_observer.with(|slot| slot.clone());
        let mut log = observer
            .as_ref()
            .and_then(|_| wagent_native_core::DispatchLog::child(pid));
        let mut view = View {
            audit: log.as_mut(),
            cli,
            caller,
            start: &owner.start,
            deadline,
            interrupted: stop,
            group: self,
            pid: core::num::NonZeroU32::new(pid).expect("child ids start at two"),
            signal: Some(&signal),
        };
        let result = loop {
            if view.cancelled() || view.interrupted() {
                break Output {
                    status: 130,
                    ..Output::default()
                };
            }
            match script.advance(&mut view) {
                Step::Done(_, out) => break out,
                Step::Sleep {
                    script: s,
                    nanoseconds,
                } => {
                    script = s;
                    let until = view.now_ns().saturating_add(nanoseconds).min(deadline);
                    while !view.cancelled() && !view.interrupted() && view.now_ns() < until {
                        view.wait_until_ns(until);
                    }
                }
            }
        };
        if let Some(code) = self.complete(pid, result)
            && let (Some(log), Some(observer)) = (log, observer)
        {
            let mut record = log.close(code);
            record["activity"] = json!(self.job.to_string());
            record["child_pid"] = json!(pid);
            observer(record);
        }
    }
    fn complete(&self, pid: u32, mut result: Output) -> Option<i32> {
        let status = self.table.with(|t| {
            let child = t.children.get_mut(&pid)?;
            let sig = child.signal.load(Ordering::Acquire);
            if sig != 0 {
                result.status = 128 + i32::from(sig);
            }
            let code = result.status;
            child.completed = Some(result);
            Some(code)
        });
        self.changed.signal();
        status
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
impl View<'_> {
    pub(super) fn spawn_child(&self, name: &str, script: Script) -> CmdResult<u32> {
        self.check()?;
        if self.signal.is_some() || name.len() > 256 {
            return Err("invalid background command".into());
        }
        let a = &self.cli.s.activities;
        let pid = self.group.table.with(|t| {
            if t.children.len() >= 16 || t.next >= 1026 {
                return Err("background process limit");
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
            .map_err(reason)?;
        self.group.table.with(|t| {
            t.children.insert(
                pid,
                Child {
                    name: name.into(),
                    ignore_int: script.is_async_list(),
                    id: id.clone(),
                    pending: Some(script),
                    completed: None,
                    signal: Arc::new(AtomicU8::new(0)),
                },
            );
        });
        if let Err(e) = a.release(&id, ReleaseWhen::Now) {
            self.group.table.with(|t| t.children.remove(&pid));
            let _ = a.cancel(&id);
            return Err(reason(e));
        }
        a.delegate_to_executor(&id);
        Ok(pid)
    }
    pub(super) fn wait_child(&self, pid: Option<u32>) -> CmdResult<Output> {
        if self.signal.is_some() {
            return Err("wait: not a child process".into());
        }
        let mut result = Output::default();
        loop {
            let seen = self.group.changed.generation();
            self.check()?;
            let child = self.group.table.with(|t| {
                let Some(p) = pid.or_else(|| t.children.keys().next().copied()) else {
                    return Ok(None);
                };
                let c = t.children.get_mut(&p).ok_or("wait: not a child process")?;
                let ready = c.completed.take();
                if ready.is_some() {
                    t.children.remove(&p);
                }
                Ok::<_, String>(Some(ready))
            })?;
            match child {
                None => return Ok(result),
                Some(Some(mut out)) => {
                    if pid.is_some() {
                        return Ok(out);
                    }
                    if result.stdout.len()
                        + result.stderr.len()
                        + out.stdout.len()
                        + out.stderr.len()
                        > MAX_BYTES
                    {
                        return Err("wait: output limit".into());
                    }
                    result.stdout.append(&mut out.stdout);
                    result.stderr.append(&mut out.stderr);
                }
                Some(None) => {
                    // Completion, cancellation and closure all signal this
                    // event. Read its generation before testing the predicates.
                    self.group.changed.wait_until_ns(seen, self.deadline);
                }
            }
        }
    }
}
