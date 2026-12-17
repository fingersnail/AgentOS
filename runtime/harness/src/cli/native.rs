//! Foreground native commands use the worker's current activity and bound
//! regions. Never hold the session lock while dispatching or accessing a file.
use super::*;
mod jobs;
mod processes;
use core::sync::atomic::{AtomicBool, Ordering};
use iface_activity::{ReclamationResult, Start};
use iface_harness::FileResult;
pub(super) use jobs::{Job, TOKEN};
use processes::Group;
use wagent_native_core::{MAX_BYTES, Result as CmdResult, Session, Stat, Workspace};

pub(super) const SPEC: CallSpec = CallSpec {
    name: "native_run",
    description: "Run a bounded native shell command in this assignment. No external program launcher.",
    parameters: &[
        ("command", Text, "Native shell source."),
        ("cwd", Text, "Initial absolute working directory."),
        (
            "session",
            Text,
            "once, start, resume, end or open:N, poll:N, send:N, eof:N, join:N, interrupt:N. N is a positive private job label. Send takes terminal text, interrupt takes Ctrl-C. Poll, EOF and join require empty input.",
        ),
        ("wait_ms", U64, "Foreground wait in milliseconds."),
        ("lifetime_ms", U64, "Maximum job lifetime in milliseconds."),
    ],
    returns: &[Text],
};

pub(super) struct Shell {
    lifetime: Arc<dyn ReclamationResult>,
    // None while a command is using the session.
    value: Option<Session>,
}
struct View<'a> {
    cli: &'a CommandLine,
    caller: &'a CallContext,
    start: &'a Start,
    deadline: u64,
    interrupted: &'a Arc<AtomicBool>,
    group: &'a Group,
    signal: Option<&'a Arc<core::sync::atomic::AtomicU8>>,
}
// A pager must not re-resolve the path on every page. A concurrent
// replacement publishes a different revision for the next invocation.
struct Revision {
    slice: iface_harness::FileSlice,
    clock: Arc<dyn iface_platform::Clock>,
    deadline: u64,
    stop: Arc<AtomicBool>,
    signal: Option<Arc<core::sync::atomic::AtomicU8>>,
}
impl wagent_native_core::Pages for Revision {
    fn size(&self) -> u64 {
        self.slice.length as u64
    }
    fn read_exact_at(&self, offset: u64, dst: &mut [u8]) -> CmdResult<()> {
        if self.stop.load(Ordering::Acquire)
            || self
                .signal
                .as_ref()
                .is_some_and(|s| s.load(Ordering::Acquire) != 0)
            || self.clock.now_ns() >= self.deadline
        {
            return Err("cancelled".into());
        }
        if offset
            .checked_add(dst.len() as u64)
            .is_none_or(|end| end > self.size())
        {
            return Err("read past logical end".into());
        }
        let address = self
            .slice
            .region
            .offset
            .checked_add(offset)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or("region overflow")?;
        self.slice.source.read(address, dst).map_err(reason)
    }
}
fn reason(e: impl core::fmt::Debug) -> String {
    format!("{e:?}")
}
impl View<'_> {
    fn env(&self) -> &ObjectId {
        &self.start.environment
    }
    fn file(&self, path: &str, op: FileOperation) -> CmdResult<FileResult> {
        self.check()?;
        self.cli
            .execute_bound(
                self.caller,
                self.start,
                &FileCommand {
                    path: path.into(),
                    operation: op,
                },
            )
            .map_err(reason)
    }
    fn check(&self) -> CmdResult<()> {
        if self.cancelled() {
            Err("cancelled".into())
        } else {
            Ok(())
        }
    }
}

impl wagent_native_core::Timer for View<'_> {
    fn now_ns(&self) -> u64 {
        self.cli.s.clock.now_ns()
    }
    fn wait_until_ns(&self, deadline: u64) {
        let observed = self.group.changed.generation();
        if !self.cancelled() && !self.interrupted() {
            self.group
                .changed
                .wait_until_ns(observed, deadline.min(self.deadline));
        }
    }
}
impl Workspace for View<'_> {
    fn terminal(&self) -> Option<&dyn wagent_native_core::Terminal> {
        (self.signal.is_none() && self.group.terminal()).then_some(self)
    }
    fn timer(&self) -> Option<&dyn wagent_native_core::Timer> {
        Some(self)
    }
    fn interrupted(&self) -> bool {
        self.signal.is_some_and(|s| s.load(Ordering::Acquire) != 0)
    }
    fn spawn(&self, name: &str, script: wagent_native_core::Script) -> CmdResult<u32> {
        self.spawn_child(name, script)
    }
    fn signal(&self, pid: u32, sig: u8) -> CmdResult<()> {
        self.group.signal(pid, sig)
    }
    fn reap(&self, pid: Option<u32>) -> CmdResult<wagent_native_core::Output> {
        self.wait_child(pid)
    }
    fn processes(&self) -> CmdResult<Vec<(u32, String, bool)>> {
        Ok(self.group.list())
    }
    fn cancelled(&self) -> bool {
        self.interrupted.load(Ordering::Acquire)
            || self.group.closed.load(Ordering::Acquire)
            || self.cli.s.clock.now_ns() >= self.deadline
            || !self
                .cli
                .s
                .activities
                .get_shared(&self.caller.activity)
                .is_ok_and(|a| !matches!(a.state, State::Ended(_)))
    }
    fn unix_time(&self) -> Option<u64> {
        let (unix, base) = self.cli.s.env.file_time_origin()?;
        Some(unix.saturating_add(self.cli.s.clock.now_ns().saturating_sub(base)) / 1_000_000_000)
    }
    fn stat(&self, p: &str) -> CmdResult<Option<Stat>> {
        let env = self.cli.s.env.as_ref();
        let (dir, len) = if p == "/" {
            (true, 0)
        } else {
            match env.observe_native_file(self.env(), p).map_err(reason)? {
                FileEntry::Directory => (true, 0),
                FileEntry::File(b) => match b.target {
                    Target::Region(r) => (
                        false,
                        self.cli
                            .files
                            .get()
                            .ok_or("unbound file service")?
                            .logical_size(&r) as usize,
                    ),
                    Target::Open(_) => return Ok(None),
                    _ => return Err("not a region".into()),
                },
                FileEntry::Absent => return Ok(None),
            }
        };
        let mode = env
            .file_mode(self.env(), p)
            .map_err(reason)?
            .unwrap_or(if dir { 0o777 } else { 0o666 });
        Ok(Some(Stat { dir, mode, len }))
    }
    fn snapshot(&self, p: &str) -> CmdResult<Option<alloc::rc::Rc<dyn wagent_native_core::Pages>>> {
        match self.file(p, FileOperation::Read)? {
            FileResult::Read(slice) if slice.length as u64 <= slice.region.length => {
                Ok(Some(alloc::rc::Rc::new(Revision {
                    slice,
                    clock: self.cli.s.clock.clone(),
                    deadline: self.deadline,
                    stop: self.interrupted.clone(),
                    signal: self.signal.cloned(),
                })))
            }
            FileResult::Completed { text, .. } => Err(text),
            _ => Err(format!("{p}: invalid revision")),
        }
    }
    fn read(&self, p: &str) -> CmdResult<Vec<u8>> {
        match self.file(p, FileOperation::Read)? {
            FileResult::Read(slice)
                if slice.length <= MAX_BYTES && slice.length as u64 <= slice.region.length =>
            {
                let mut bytes = vec![0; slice.length];
                slice
                    .source
                    .read(slice.region.offset as usize, &mut bytes)
                    .map_err(reason)?;
                Ok(bytes)
            }
            FileResult::Completed { text, .. } => Err(text),
            _ => Err(format!("{p}: missing or too large")),
        }
    }
    fn list(&self, p: &str) -> CmdResult<Vec<String>> {
        self.check()?;
        let mut names = vec![];
        let prefix = format!("{}/", p.trim_end_matches('/'));
        self.cli
            .s
            .env
            .visit_directory_children(self.env(), &prefix, &mut |name, _| {
                if names.len() >= 4096 {
                    return Err(iface_environment::EnvironmentError::Exhausted);
                }
                names.push(name.into());
                Ok(())
            })
            .map_err(reason)?;
        Ok(names)
    }
    fn write(&mut self, p: &str, data: &[u8], mode: u16) -> CmdResult<()> {
        let previous = self.stat(p)?;
        match self.file(p, FileOperation::WriteBytes(data.to_vec()))? {
            FileResult::Completed { code: 0, .. } if previous.is_some_and(|s| s.mode == mode) => {
                Ok(())
            }
            FileResult::Completed { code: 0, .. } => self.chmod(p, mode),
            FileResult::Completed { text, .. } if !text.is_empty() => Err(text),
            _ => Err(format!("{p}: write failed")),
        }
    }
    fn mkdir(&mut self, p: &str, mode: u16) -> CmdResult<()> {
        self.check()?;
        self.cli.s.env.mkdir(self.env(), p, mode).map_err(reason)
    }
    fn chmod(&mut self, p: &str, mode: u16) -> CmdResult<()> {
        self.check()?;
        self.cli.s.env.chmod(self.env(), p, mode).map_err(reason)
    }
    fn rename(&mut self, from: &str, to: &str) -> CmdResult<()> {
        self.check()?;
        self.cli
            .s
            .env
            .rename_path(self.env(), from, to)
            .map_err(reason)
    }
    fn touch(&mut self, path: &str) -> CmdResult<()> {
        self.check()?;
        use iface_environment::{FileTime, FileTimeEdit, FileTimeTarget};
        let (unix, base) = self
            .cli
            .s
            .env
            .file_time_origin()
            .ok_or("clock unavailable")?;
        let ns = unix.saturating_add(self.cli.s.clock.now_ns().saturating_sub(base));
        let now = FileTime {
            seconds: (ns / 1_000_000_000) as _,
            nanoseconds: (ns % 1_000_000_000) as u32,
        };
        self.cli
            .s
            .env
            .set_file_times(
                self.env(),
                FileTimeTarget::Path(path),
                FileTimeEdit {
                    accessed: Some(now),
                    modified: Some(now),
                    changed: now,
                },
            )
            .map_err(reason)
    }
    fn remove(&mut self, p: &str) -> CmdResult<()> {
        self.check()?;
        if self.stat(p)?.is_some_and(|s| s.dir) {
            self.cli.s.env.rmdir(self.env(), p)
        } else {
            self.cli.s.env.unlink_file(self.env(), p)
        }
        .map_err(reason)
    }
}

impl CommandLine {
    fn execute_native(
        &self,
        c: &CallContext,
        start: &Start,
        command: &mut jobs::Command,
        deadline: u64,
        interrupted: &Arc<AtomicBool>,
        group: &Group,
    ) -> Result<jobs::Turn, CallError> {
        use jobs::Turn;
        use wagent_native_core::{Output, Script, Step};
        let mode = command.mode.as_str();
        let cwd = command.cwd.as_str();
        let mut view = View {
            cli: self,
            caller: c,
            start,
            deadline,
            interrupted,
            group,
            signal: None,
        };
        let script = if let Some(saved) = command.saved.take() {
            *saved
        } else {
            let shell = match mode {
                "once" | "start" => {
                    let mut session = Session::new(cwd).map_err(error)?;
                    if !view
                        .stat(cwd)
                        .map_err(error)?
                        .is_some_and(|s| s.dir && s.mode & 0o100 != 0)
                    {
                        return Ok(Turn::Ready(Output::error(1, "invalid working dir")));
                    }
                    session.env.insert("HOME".into(), "/tmp".into());
                    session.env.insert("TMPDIR".into(), "/tmp".into());
                    session.env.insert("PATH".into(), "/usr/bin:/bin".into());
                    session.env.insert("LANG".into(), "en_US.UTF-8".into());
                    if mode == "start" {
                        let lifetime = self
                            .s
                            .activities
                            .watch_reclamation(&c.activity)
                            .map_err(error)?
                            .ok_or(CallError::InvalidArguments)?
                            .result;
                        self.native_sessions.with(|all| {
                            all.retain(|_, s| s.lifetime.terminal().is_none());
                            if all.len() >= 1024 || all.contains_key(&c.activity) {
                                return Err(CallError::InvalidArguments);
                            }
                            all.insert(
                                c.activity.clone(),
                                Shell {
                                    lifetime,
                                    value: None,
                                },
                            );
                            Ok(())
                        })?;
                    }
                    session
                }
                "resume" | "end" => self
                    .native_sessions
                    .with(|all| all.get_mut(&c.activity)?.value.take())
                    .ok_or(CallError::InvalidArguments)?,
                _ => return Err(CallError::InvalidArguments),
            };
            let compiled = Script::new(shell, &command.src);
            command.src = String::new();
            match compiled {
                Ok(program) => program,
                Err(e) => {
                    if mode != "once" {
                        self.native_sessions.with(|all| all.remove(&c.activity));
                    }
                    return Ok(Turn::Ready(Output::error(2, e)));
                }
            }
        };
        let (shell, result) = match script.advance(&mut view) {
            Step::Done(shell, o) => (shell, o),
            Step::Sleep {
                script,
                nanoseconds,
            } => {
                command.saved = Some(Box::new(script));
                return Ok(Turn::Sleep(nanoseconds));
            }
        };
        let cancelled = view.cancelled();
        if mode != "once" {
            self.native_sessions.with(|all| {
                if cancelled || mode == "end" {
                    all.remove(&c.activity);
                } else if let Some(s) = all.get_mut(&c.activity) {
                    s.value = Some(shell);
                }
            });
        }
        Ok(Turn::Ready(result))
    }
}
