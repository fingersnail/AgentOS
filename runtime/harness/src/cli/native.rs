//! Foreground native commands use the worker's current activity and bound
//! regions. Never hold the session lock while dispatching or accessing a file.
use super::*;
use core::cell::RefCell;
mod jobs;
#[cfg(feature = "native-observation")]
mod observation;
mod output;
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
    output: RefCell<Option<alloc::rc::Rc<RefCell<output::Batch>>>>,
    // Package callbacks borrow this view through the clock. Never retain
    // a trace borrow across submission, task execution or a blocking wait.
    audit: RefCell<Option<&'a mut wagent_native_core::DispatchLog>>,
    cli: &'a CommandLine,
    caller: &'a CallContext,
    start: &'a Start,
    deadline: u64,
    interrupted: &'a Arc<AtomicBool>,
    group: &'a Group,
    pid: core::num::NonZeroU32,
    signal: Option<&'a Arc<core::sync::atomic::AtomicU8>>,
}
// A pager must not re-resolve the path on every page. A concurrent
// replacement publishes a different revision for the next invocation.
struct Revision {
    #[cfg(feature = "native-observation")]
    reader: Option<(wagent_native_core::Observation, String)>,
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
        let result = self.read_page(offset, dst);
        #[cfg(feature = "native-observation")]
        if let Some((log, path)) = &self.reader {
            observation::read(Some(log), path, offset, dst, &result);
        }
        result
    }
}
impl Revision {
    fn read_page(&self, offset: u64, dst: &mut [u8]) -> CmdResult<()> {
        use wagent_native_core::Pages;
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
        #[cfg(feature="native-observation")]
        let operation = self.observation().map(|_| {
            use wagent_native_core::Observation;
            match &op {
                FileOperation::Read=>json!({"op":"open"}),
                FileOperation::WriteWithMode{bytes,create_mode} | FileOperation::Append{bytes,create_mode,..} =>
                    json!({"op":if matches!(op,FileOperation::Append{..}){"append"}else{"write"},
                           "create_mode":create_mode,"bytes":bytes.len(),"sha256":Observation::digest(bytes)}),
                _=>json!({"op":"unknown"}),
            }
        });
        let outcome = self.check().and_then(|_| {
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
        });
        #[cfg(feature = "native-observation")]
        if let Some(op) = operation {
            self.opened(path, op, &outcome);
        }
        outcome
    }
    fn inspect_path(&self, p: &str) -> CmdResult<Option<(Stat, Option<Region>)>> {
        let env = self.cli.s.env.as_ref();
        let files = self.cli.files.get().ok_or("unbound file service")?;
        let region = if p == "/" {
            None
        } else {
            match env.observe_native_file(self.env(), p).map_err(reason)? {
                FileEntry::Directory => None,
                FileEntry::File(b) => match b.target {
                    Target::Region(r) => Some(r),
                    Target::Open(_) => return Ok(None),
                    _ => return Err("not a region".into()),
                },
                FileEntry::Absent => return Ok(None),
            }
        };
        let mode = env
            .file_mode(self.env(), p)
            .map_err(reason)?
            .unwrap_or_else(|| files.default_mode(region.as_ref()));
        let len = region
            .as_ref()
            .map_or(0, |r| files.logical_size(r) as usize);
        Ok(Some((
            Stat {
                dir: region.is_none(),
                mode,
                len,
            },
            region,
        )))
    }
    fn stat_at(&self, path: &str, _op: &'static str) -> CmdResult<Option<Stat>> {
        let r = self.inspect_path(path);
        #[cfg(feature = "native-observation")]
        if let Some(log) = self.observation() {
            let (status, entry) = match &r {
                Ok(Some((st, region))) => (
                    0,
                    json!({"directory":st.dir,"mode":st.mode,"size":st.size(),
                    "owner_bits":(st.mode >> 6)&7,"links":Stat::LINKS,
                    "backing":region.as_ref().map(observation::backing)}),
                ),
                Ok(None) => (2, Json::Null),
                Err(_) => (1, Json::Null),
            };
            log.record(
                _op,
                json!({"path":path,"status":status,"entry":entry,"error":r.as_ref().err()}),
            );
        }
        r.map(|entry| entry.map(|(st, _)| st))
    }
    fn check(&self) -> CmdResult<()> {
        if self.cancelled() || self.interrupted() {
            Err("cancelled".into())
        } else {
            Ok(())
        }
    }

    // The invocation sees the original command bytes. A preceding stream
    // can pass values through explicitly named, pinned private files. Never
    // enumerate a directory or evaluate their contents as shell source.
    fn import(&mut self, shell: &mut Session) -> CmdResult<()> {
        let bindings = self
            .cli
            .s
            .workspaces
            .shell_inputs(self.start)
            .map_err(reason)?;
        let mut pending = Vec::new();
        let mut left = MAX_BYTES;
        for input in bindings {
            self.check()?;
            let Some(info) = self.stat(&input.path)? else {
                // An earlier shell turn already consumed this channel.
                continue;
            };
            let (parent, _) = input.path.rsplit_once('/').ok_or("invalid shell input")?;
            let parent = if parent.is_empty() { "/" } else { parent };
            if info.dir
                || info.mode & 0o400 == 0
                || !self
                    .stat(parent)?
                    .is_some_and(|s| s.dir && s.mode & 0o300 == 0o300)
            {
                return Err("shell input: permission denied".into());
            }
            let FileResult::Read(slice) = self.file(&input.path, FileOperation::Read)? else {
                return Err("shell input unavailable".into());
            };
            if slice.source.revision() != &input.version
                || slice.region.offset != 0
                || slice.length as u64 > slice.region.length
            {
                return Err("shell input revision changed".into());
            }
            left = left.checked_sub(slice.length).ok_or("shell input limit")?;
            let mut data = vec![0; slice.length];
            let result = slice.source.read(0, &mut data).map_err(reason);
            #[cfg(feature = "native-observation")]
            observation::read(self.observation().as_ref(), &input.path, 0, &data, &result);
            result?;
            while data.last() == Some(&b'\n') {
                data.pop();
            }
            if data.contains(&0) {
                return Err("binary shell input".into());
            }
            let value = String::from_utf8(data).map_err(|_| "shell input is not UTF-8")?;
            pending.push((input, value));
        }
        for (input, value) in pending {
            self.remove(&input.path)?;
            shell.env.insert(input.name, value);
        }
        Ok(())
    }
}

impl wagent_native_core::Timer for View<'_> {
    fn workspace_bytes(&self) -> Option<usize> {
        self.output_limit()
    }
    fn execution_deadline_ns(&self) -> Option<u64> {
        Some(self.deadline)
    }
    fn yield_now(&self) {
        #[cfg(target_os = "none")]
        agent_base::carriers::yield_to_ready();
    }
    fn file_output(&self) -> Option<alloc::rc::Rc<dyn wagent_native_core::FileOutput>> {
        self.output_sink()
    }
    fn child_activities(&self) -> Option<&dyn wagent_native_core::ChildActivities> {
        self.signal.is_none().then_some(self)
    }
    fn now_ns(&self) -> u64 {
        self.cli.s.clock.now_ns()
    }
    fn unix_seconds(&self) -> Option<i64> {
        // Match date and file timestamps. Scheduler deadlines use now_ns.
        self.unix_time().and_then(|t| i64::try_from(t).ok())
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
    #[cfg(feature = "native-observation")]
    fn observation(&self) -> Option<wagent_native_core::Observation> {
        self.audit.borrow().as_deref()?.observation()
    }
    fn commit_files(
        &mut self,
        delta: wagent_native_core::NativeResponse,
        fresh: bool,
    ) -> CmdResult<()> {
        use wagent_native_core::PendingFiles;
        self.check()?;
        if fresh && let Some(batch) = self.begin_output() {
            return Box::new(batch).publish(delta.writes);
        }
        // The ordinary file service may modify an existing inode, unlink or
        // create a directory. It has no group commit for these operations.
        // Do not extend that path to larger multi-file transactions.
        if delta.writes.values().map(|f| f.data.len()).sum::<usize>() > 2 * MAX_BYTES {
            return Err("large output requires fresh workspace files".into());
        }
        wagent_native_core::apply_files(self, delta)
    }
    fn take_pending_files(
        &mut self,
    ) -> CmdResult<Option<Box<dyn wagent_native_core::PendingFiles>>> {
        self.detach_output()
    }
    fn dispatch_log(&mut self) -> Option<&mut wagent_native_core::DispatchLog> {
        self.audit.get_mut().as_deref_mut()
    }
    fn terminal(&self) -> Option<&dyn wagent_native_core::Terminal> {
        (self.signal.is_none() && self.group.terminal()).then_some(self)
    }
    fn timer(&self) -> Option<&dyn wagent_native_core::Timer> {
        Some(self)
    }
    fn process_id(&self) -> Option<core::num::NonZeroU32> {
        Some(self.pid)
    }
    fn interrupted(&self) -> bool {
        self.signal.is_some_and(|s| s.load(Ordering::Acquire) != 0)
    }
    fn spawn(&self, name: &str, script: wagent_native_core::Script) -> CmdResult<u32> {
        self.spawn_child(name, script)
    }
    fn signal(&self, pid: u32, sig: u8) -> CmdResult<()> {
        self.group.signal(pid, sig, self.cli.s.activities.as_ref())
    }
    fn reap(&self, pid: Option<u32>) -> CmdResult<wagent_native_core::Output> {
        self.wait_child(pid)
    }
    fn defer_reap(&self, pid: Option<u32>) -> Option<u64> {
        (self.signal.is_none() && self.group.pending(pid))
            .then(|| self.deadline.saturating_sub(self.cli.s.clock.now_ns()))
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
    fn modified(&self, p: &str) -> CmdResult<u64> {
        let r: CmdResult<u64> = (|| {
            self.check()?;
            let times = self
                .cli
                .s
                .env
                .file_times(self.env(), iface_environment::FileTimeTarget::Path(p))
                .map_err(reason)?;
            u64::try_from(times.modified.seconds).map_err(|_| "negative file time".into())
        })();
        #[cfg(feature = "native-observation")]
        if let Some(log) = self.observation() {
            log.record("mtime",json!({"path":p,"status":u8::from(r.is_err()),"error":r.as_ref().err(),"seconds":r.as_ref().ok()}));
        }
        r
    }
    fn stat(&self, p: &str) -> CmdResult<Option<Stat>> {
        self.stat_at(p, "stat")
    }
    fn traverse(&self, p: &str) -> CmdResult<Option<Stat>> {
        self.stat_at(p, "traverse")
    }
    fn snapshot(&self, p: &str) -> CmdResult<Option<alloc::rc::Rc<dyn wagent_native_core::Pages>>> {
        match self.file(p, FileOperation::Read)? {
            FileResult::Read(slice) if slice.length as u64 <= slice.region.length => {
                Ok(Some(alloc::rc::Rc::new(Revision {
                    #[cfg(feature = "native-observation")]
                    reader: self.observation().map(|log| (log, p.into())),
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
                let result = slice
                    .source
                    .read(slice.region.offset as usize, &mut bytes)
                    .map_err(reason);
                #[cfg(feature = "native-observation")]
                observation::read(self.observation().as_ref(), p, 0, &bytes, &result);
                result?;
                Ok(bytes)
            }
            FileResult::Completed { text, .. } => Err(text),
            _ => Err(format!("{p}: missing or too large")),
        }
    }
    fn list(&self, p: &str) -> CmdResult<Vec<String>> {
        let r: CmdResult<Vec<String>> = (|| {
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
        })();
        #[cfg(feature = "native-observation")]
        if let Some(log) = self.observation() {
            if r.as_ref()
                .is_ok_and(|names| names.iter().map(String::len).sum::<usize>() > 16 * 1024)
            {
                log.record("gap", json!({"path":p,"reason":"enumeration size"}));
            } else {
                log.record("enumerate",json!({"path":p,"status":u8::from(r.is_err()),"error":r.as_ref().err(),"names":r.as_ref().ok()}));
            }
        }
        r
    }
    fn write(&mut self, p: &str, data: &[u8], mode: u16) -> CmdResult<()> {
        self.write_owned(p, data.to_vec(), mode)
    }
    fn redirect_limit(&self, p: &str) -> CmdResult<usize> {
        self.check()?;
        // Publication goes through the normal serialized file operation,
        // which also charges live usage against the inherited policy.
        let policy = self
            .cli
            .s
            .env
            .local_directory(self.env(), p)
            .map_err(reason)?;
        Ok(policy.map_or(MAX_BYTES, |d| {
            d.quota_bytes.unwrap_or(u64::MAX).min(8 * MAX_BYTES as u64) as usize
        }))
    }
    fn write_owned(&mut self, p: &str, bytes: Vec<u8>, mode: u16) -> CmdResult<()> {
        let previous = self.stat(p)?;
        let op = FileOperation::WriteWithMode {
            bytes,
            create_mode: mode,
        };
        match self.file(p, op)? {
            FileResult::Completed { code: 0, .. } if previous.is_some_and(|s| s.mode != mode) => {
                self.chmod(p, mode)
            }
            FileResult::Completed { code: 0, .. } => Ok(()),
            FileResult::Completed { text, .. } if !text.is_empty() => Err(text),
            _ => Err(format!("{p}: write failed")),
        }
    }
    fn append(&mut self, p: &str, data: &[u8], mode: u16) -> CmdResult<()> {
        self.append_owned(p, data.to_vec(), mode)
    }
    fn append_owned(&mut self, p: &str, bytes: Vec<u8>, mode: u16) -> CmdResult<()> {
        let op = FileOperation::Append {
            bytes,
            create_mode: mode,
            max_len: MAX_BYTES as u64,
        };
        match self.file(p, op)? {
            FileResult::Completed { code: 0, .. } => Ok(()),
            FileResult::Completed { text, .. } if !text.is_empty() => Err(text),
            _ => Err(format!("{p}: append failed")),
        }
    }
    fn mkdir(&mut self, p: &str, mode: u16) -> CmdResult<()> {
        let r: CmdResult<()> = (|| {
            self.check()?;
            self.cli.s.env.mkdir(self.env(), p, mode).map_err(reason)
        })();
        #[cfg(feature = "native-observation")]
        if let Some(log) = self.observation() {
            log.record("mkdir",json!({"path":p,"status":u8::from(r.is_err()),"error":r.as_ref().err(),"mode":mode}));
        }
        r
    }
    fn chmod(&mut self, p: &str, mode: u16) -> CmdResult<()> {
        let r: CmdResult<()> = (|| {
            self.check()?;
            self.cli.s.env.chmod(self.env(), p, mode).map_err(reason)
        })();
        #[cfg(feature = "native-observation")]
        if let Some(log) = self.observation() {
            log.record("chmod",json!({"path":p,"status":u8::from(r.is_err()),"error":r.as_ref().err(),"mode":mode}));
        }
        r
    }
    fn rename(&mut self, from: &str, to: &str) -> CmdResult<()> {
        let r: CmdResult<()> = (|| {
            self.check()?;
            self.cli
                .s
                .env
                .rename_path(self.env(), from, to)
                .map_err(reason)
        })();
        #[cfg(feature = "native-observation")]
        if let Some(log) = self.observation() {
            log.record(
                "rename",
                json!({"path":from,"status":u8::from(r.is_err()),"error":r.as_ref().err(),"to":to}),
            );
        }
        r
    }
    fn touch(&mut self, path: &str) -> CmdResult<()> {
        let r: CmdResult<()> = (|| {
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
        })();
        #[cfg(feature = "native-observation")]
        if let Some(log) = self.observation() {
            log.record(
                "touch",
                json!({"path":path,"status":u8::from(r.is_err()),"error":r.as_ref().err()}),
            );
        }
        r
    }
    fn remove(&mut self, p: &str) -> CmdResult<()> {
        let r: CmdResult<()> = (|| {
            self.check()?;
            if self.stat(p)?.is_some_and(|s| s.dir) {
                self.cli.s.env.rmdir(self.env(), p)
            } else {
                self.cli.s.env.unlink_file(self.env(), p)
            }
            .map_err(reason)
        })();
        #[cfg(feature = "native-observation")]
        if let Some(log) = self.observation() {
            log.record(
                "remove",
                json!({"path":p,"status":u8::from(r.is_err()),"error":r.as_ref().err()}),
            );
        }
        r
    }
}

impl CommandLine {
    // Import and parsing must finish before we enter a package. Never keep
    // the temporary session and unboxed compilation result on a carrier
    // stack while an interpreter is executing a nested database query.
    #[inline(never)]
    fn prepare_native(
        &self,
        view: &mut View<'_>,
        mode: &str,
        cwd: &str,
        src: &mut String,
    ) -> Result<
        core::ops::ControlFlow<wagent_native_core::Output, Box<wagent_native_core::Script>>,
        CallError,
    > {
        use core::ops::ControlFlow;
        use wagent_native_core::{Output, Script};
        let c = view.caller;
        #[cfg(feature = "native-observation")]
        if let Some(log) = view.observation() {
            log.record("workspace",json!({"mode":mode,"cwd":cwd,"pid":view.pid.get(),
                "view":wagent_native_core::Observation::digest(view.env().to_string().as_bytes()),
                "principal":wagent_native_core::Observation::digest(c.agent.to_string().as_bytes())}));
        }
        let mut shell = match mode {
            "once" | "start" | "plain" => {
                let mut session = Session::new(cwd).map_err(error)?;
                if !view
                    .traverse(cwd)
                    .map_err(error)?
                    .is_some_and(|s| s.dir && s.mode & 0o100 != 0)
                {
                    return Ok(ControlFlow::Break(Output::error(1, "invalid working dir")));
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
        let compiled = view
            .import(&mut shell)
            .and_then(|()| {
                #[cfg(feature = "native-observation")]
                if mode == "plain" {
                    shell.set_bash_name();
                    return Script::new(shell, src);
                }
                Script::bash_group(shell, src)
            })
            .map(Script::with_combined_output);
        *src = String::new();
        match compiled {
            Ok(program) => Ok(ControlFlow::Continue(Box::new(program))),
            Err(e) => {
                #[cfg(feature = "native-observation")]
                if let Some(log) = view.observation() {
                    log.record("prepare-error", json!({"error":e}));
                }
                if !matches!(mode, "once" | "plain") {
                    self.native_sessions.with(|all| all.remove(&c.activity));
                }
                return Ok(ControlFlow::Break(Output::error(2, e)));
            }
        }
    }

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
        use wagent_native_core::Step;
        let mode = command.mode.as_str();
        let cwd = command.cwd.as_str();
        let mut view = View {
            output: RefCell::new(None),
            audit: RefCell::new(command.audit.as_deref_mut()),
            cli: self,
            caller: c,
            start,
            deadline,
            interrupted,
            group,
            // The foreground interpreter runs in place on the group leader.
            pid: core::num::NonZeroU32::MIN,
            signal: None,
        };
        let script = match command.saved.take() {
            Some(Turn::Sleep(script, _)) => script,
            Some(done @ Turn::Ready(_)) => return Ok(done),
            None => match self.prepare_native(&mut view, mode, cwd, &mut command.src)? {
                core::ops::ControlFlow::Continue(program) => program,
                core::ops::ControlFlow::Break(out) => return Ok(Turn::Ready(out)),
            },
        };
        let (shell, result) = match script.advance_boxed(&mut view) {
            Step::Done(shell, o) => (shell, o),
            Step::Sleep {
                script,
                nanoseconds,
            } => return Ok(Turn::Sleep(script, nanoseconds)),
        };
        let cancelled = view.cancelled();
        if !matches!(mode, "once" | "plain") {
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
