//! Bounded native commands. The byte protocol is an adapter; the kernel supplies
//! a per-activity Workspace, so even a pipeline never serializes an entire view.
#![no_std]
#![forbid(unsafe_code)]
#[macro_use]
extern crate alloc;
use alloc::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    string::{String, ToString},
    vec::Vec,
};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use wagent_native_protocol::{self as protocol, File, Request, Response};
mod audit;
pub use audit::DispatchLog;
#[cfg(feature = "observation")]
pub use audit::{Observation, Recorder};
mod clock;
mod commands;
mod files;
mod image;
mod inputs;
mod packages;
mod shell;
mod variables;
pub use commands::owns;
pub use protocol::{
    ChildActivities, ChildError, ChildTask, Context as NativeContext, FileOutput, NativeFile,
    NativeRequest, NativeResponse, Pages, Timer, WORKSPACE_BYTES, valid_path,
};
use shell::input::Input;
pub use shell::{Script, Step};
pub const MAX_BYTES: usize = 1024 * 1024;
pub const MAX_ARGS: usize = 1024;
const SETGID: u16 = 0o2000;
fn workspace_limit(timer: Option<&dyn Timer>) -> usize {
    timer
        .and_then(Timer::workspace_bytes)
        .unwrap_or(WORKSPACE_BYTES)
        .min(WORKSPACE_BYTES)
}
pub type Result<T> = core::result::Result<T, String>;
#[derive(Clone, Copy, Debug)]
pub struct Stat {
    pub mode: u16,
    pub dir: bool,
    pub len: usize,
}
impl Stat {
    // The native file view reports one name and one 4 KiB block per
    // directory. It has no host inode or host allocation metadata.
    pub fn size(self) -> usize {
        if self.dir { 4096 } else { self.len }
    }
    pub fn blocks(self) -> u128 {
        (self.size() as u128).div_ceil(512)
    }
    pub const LINKS: u32 = 1;
    pub const OWNER: &'static str = "agent";
}
/// Optional, assignment-local terminal. A partial line at EOF is followed
/// by None. An implementation must wake input waiters on cancellation.
pub trait Terminal {
    fn read_line(&self) -> Result<Option<Vec<u8>>>;
    fn publish(&self, part: Output) -> Result<()>;
}
/// The workspace retains the only publication right. A package sees only
/// FileOutput. Dropping an uncommitted batch must release all reservations.
pub trait PendingFiles {
    fn publish(self: alloc::boxed::Box<Self>, resident: BTreeMap<String, NativeFile>)
    -> Result<()>;
}
pub trait Workspace {
    #[cfg(feature = "observation")]
    fn observation(&self) -> Option<Observation> {
        None
    }
    /// Optional execution evidence owned by this job. No arguments or file
    /// contents are recorded, and the CLI never returns this to the program.
    fn dispatch_log(&mut self) -> Option<&mut DispatchLog> {
        None
    }
    fn terminal(&self) -> Option<&dyn Terminal> {
        None
    }
    // Scheduling and process identifiers belong to the owner of the view.
    // The stateless v1 adapter provides no clock or process namespace.
    fn timer(&self) -> Option<&dyn Timer> {
        None
    }
    /// Detach the current invocation's private output, closing its producer.
    fn take_pending_files(&mut self) -> Result<Option<alloc::boxed::Box<dyn PendingFiles>>> {
        Ok(None)
    }
    /// Apply a validated, non-staged delta. The owner still has to enforce
    /// live space and name availability at the point of publication.
    fn commit_files(&mut self, delta: NativeResponse, _fresh: bool) -> Result<()> {
        apply_files(self, delta)
    }
    fn process_id(&self) -> Option<core::num::NonZeroU32> {
        None
    }
    fn spawn(&self, _name: &str, _script: Script) -> Result<u32> {
        Err("background jobs unavailable".into())
    }
    fn signal(&self, _pid: u32, _sig: u8) -> Result<()> {
        Err("no such process".into())
    }
    fn reap(&self, _pid: Option<u32>) -> Result<Output> {
        Err("not a child process".into())
    }
    /// If reaping would block the worker, return the remaining lifetime
    /// in ns. Wake the suspended script when the selected children finish.
    /// The default synchronous adapter keeps its existing reap semantics.
    fn defer_reap(&self, _pid: Option<u32>) -> Option<u64> {
        None
    }
    fn processes(&self) -> Result<Vec<(u32, String, bool)>> {
        Err("process table unavailable".into())
    }
    fn interrupted(&self) -> bool {
        false
    }
    fn stat(&self, path: &str) -> Result<Option<Stat>>;
    /// A directory lookup used to pass through a path component.
    fn traverse(&self, path: &str) -> Result<Option<Stat>> {
        self.stat(path)
    }
    fn read(&self, path: &str) -> Result<Vec<u8>>;
    /// A single authorized immutable revision, bounded by logical EOF.
    /// The no_std pager and all of its handles stay on this activity.
    fn snapshot(&self, _path: &str) -> Result<Option<alloc::rc::Rc<dyn Pages>>> {
        Ok(None)
    }
    fn list(&self, path: &str) -> Result<Vec<String>>;
    fn write(&mut self, path: &str, data: &[u8], mode: u16) -> Result<()>;
    /// Bounded output for a producer that publishes directly to a local
    /// file. Adapters returning file deltas over v1 keep the command limit.
    fn redirect_limit(&self, _path: &str) -> Result<usize> {
        Ok(MAX_BYTES)
    }
    /// A producer may hand its allocation to a workspace that owns the file
    /// operation. Borrowing adapters need no extra allocation.
    fn write_owned(&mut self, path: &str, data: Vec<u8>, mode: u16) -> Result<()> {
        self.write(path, &data, mode)
    }
    fn append_owned(&mut self, path: &str, data: Vec<u8>, mode: u16) -> Result<()> {
        self.append(path, &data, mode)
    }
    /// Concurrent workspaces implement this at their own serialized EOF.
    /// The fallback is for single-writer adapters with readable files.
    fn append(&mut self, path: &str, data: &[u8], mode: u16) -> Result<()> {
        let mut bytes = match self.stat(path)? {
            Some(st) if !st.dir && st.mode & 0o600 == 0o600 => self.read(path)?,
            Some(_) => return Err("append unavailable for this file".into()),
            None => Vec::new(),
        };
        if bytes.len() + data.len() > MAX_BYTES {
            return Err("file limit".into());
        }
        bytes.extend_from_slice(data);
        self.write_owned(path, bytes, mode)
    }
    fn mkdir(&mut self, path: &str, mode: u16) -> Result<()>;
    fn chmod(&mut self, path: &str, mode: u16) -> Result<()>;
    fn remove(&mut self, path: &str) -> Result<()>;
    fn rename(&mut self, _source: &str, _dest: &str) -> Result<()> {
        Err("rename unavailable".into())
    }
    fn touch(&mut self, _path: &str) -> Result<()> {
        Err("timestamps unavailable".into())
    }
    fn cancelled(&self) -> bool {
        false
    }
    fn unix_time(&self) -> Option<u64> {
        None
    }
    /// Seconds since the epoch. A v1 wire entry has no time metadata.
    fn modified(&self, _path: &str) -> Result<u64> {
        Ok(0)
    }
}
#[derive(Default, Debug)]
pub struct Output {
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}
impl Output {
    pub fn error(status: i32, msg: impl core::fmt::Display) -> Self {
        Self {
            status,
            stderr: format!("{msg}\n").into_bytes(),
            ..Self::default()
        }
    }
    fn bytes(data: Vec<u8>) -> Self {
        Self {
            stdout: data,
            ..Self::default()
        }
    }
}
#[derive(Clone)]
pub struct Session {
    pub cwd: String,
    /// Values inherited by external commands. A shell assignment defaults
    /// to a local name unless the name already has the export attribute.
    pub env: BTreeMap<String, String>,
    locals: BTreeMap<String, String>,
    declared: BTreeSet<String>,
    auto_export: bool,
    pub status: i32,
    pub umask: u16,
    errexit: bool,
    pipefail: bool,
    nounset: bool,
    last_pid: Option<u32>,
    // An explicit exit crosses sourced files and loops, but a forked
    // pipeline stage or command substitution owns a copy of this state.
    exiting: bool,
    position: shell::Position,
    // Zero is the script name. Positional arguments are never environment keys.
    positional: Vec<String>,
}
impl Session {
    /// Use the worker's argv[0] also for an ungrouped diagnostic command.
    pub fn set_bash_name(&mut self) {
        self.positional[0] = "/bin/bash".into();
    }
    pub fn new(cwd: &str) -> Result<Self> {
        check_path(cwd)?;
        Ok(Self {
            cwd: cwd.into(),
            env: BTreeMap::new(),
            locals: BTreeMap::new(),
            declared: BTreeSet::new(),
            auto_export: false,
            status: 0,
            umask: 0o022,
            errexit: false,
            pipefail: false,
            nounset: false,
            last_pid: None,
            exiting: false,
            position: shell::Position::default(),
            positional: vec!["sh".into()],
        })
    }
    pub fn run(&mut self, fs: &mut dyn Workspace, argv: &[String], stdin: &[u8]) -> Output {
        self.run_input(fs, argv, Cow::Borrowed(stdin))
    }
    fn run_input(
        &mut self,
        fs: &mut dyn Workspace,
        argv: &[String],
        stdin: Cow<'_, [u8]>,
    ) -> Output {
        self.exiting = false;
        let mut ctx = Context {
            fs,
            session: self,
            left: 4096,
            depth: 0,
            combined: false,
            delay: None,
        };
        let out = ctx.run(argv, &mut Input::new(stdin), None);
        ctx.session.status = out.status;
        out
    }
}
// Only the outer command can hand its continuation to the activity owner.
// A pipeline or a nested shell still needs its caller's frame.
#[derive(Clone, Copy)]
enum Delay {
    Armed { allow_wait: bool },
    Sleep(u64),
    Child(Option<u32>, u64),
}
impl Delay {
    fn nanos(self) -> Option<u64> {
        match self {
            Self::Armed { .. } => None,
            Self::Sleep(ns) | Self::Child(_, ns) => Some(ns),
        }
    }
}
struct Context<'a> {
    fs: &'a mut dyn Workspace,
    session: &'a mut Session,
    left: usize,
    depth: u8,
    combined: bool,
    delay: Option<Delay>,
}
fn check_path(path: &str) -> Result<()> {
    if !protocol::valid_path(path) {
        return Err("invalid absolute path".into());
    }
    Ok(())
}
fn parent(p: &str) -> &str {
    p.rsplit_once('/')
        .map(|x| x.0)
        .filter(|s| !s.is_empty())
        .unwrap_or("/")
}
fn resolve(cwd: &str, path: &str) -> Result<String> {
    walk_path(cwd, path, |_, _| Ok(()))
}

// Visit the directory for each lookup *before* consuming the next component.
// In particular, "dir/../x" still looks up ".." in dir. Only an ordinary
// component of the operand can be created by mkdir -p, never a missing cwd.
fn walk_path<E: From<&'static str>>(
    cwd: &str,
    path: &str,
    mut visit: impl FnMut(&str, bool) -> core::result::Result<(), E>,
) -> core::result::Result<String, E> {
    if path.is_empty() || path.len() > 4096 || path.contains('\0') {
        return Err("invalid path".into());
    }
    let mut p = String::from("/");
    let mut ordinary = false;
    let base = if path.starts_with('/') { "" } else { cwd };
    for (prefix, parts) in [(true, base), (false, path)] {
        for name in parts.split('/').filter(|s| !s.is_empty()) {
            visit(&p, ordinary)?;
            ordinary = false;
            match name {
                "." => {}
                ".." => p.truncate(parent(&p).len()),
                _ => {
                    if name.len() > 255 {
                        return Err("invalid path component".into());
                    }
                    if p != "/" {
                        p.push('/');
                    }
                    p.push_str(name);
                    if p.len() > 4096 {
                        return Err("path too long".into());
                    }
                    ordinary = !prefix;
                }
            }
        }
    }
    Ok(p)
}
// Search misses can advance PATH. A failed workspace operation must not
// quietly select a different program.
enum PathError {
    Missing(String),
    Denied(String),
    Workspace(String),
}
impl From<&'static str> for PathError {
    fn from(error: &'static str) -> Self {
        Self::Missing(error.into())
    }
}
impl Context<'_> {
    fn path(&self, s: &str) -> Result<String> {
        self.checked_path(s).map_err(|e| match e {
            PathError::Missing(m) | PathError::Workspace(m) => m,
            PathError::Denied(dir) => format!("{dir}: not searchable"),
        })
    }
    fn checked_path(&self, s: &str) -> core::result::Result<String, PathError> {
        let result = self.walk_checked(s);
        #[cfg(feature = "observation")]
        if let Some(log) = self.fs.observation() {
            log.record("resolve",serde_json::json!({"operand":s,"cwd":self.session.cwd,
                "path":result.as_ref().ok(), "status":match &result {
                    Ok(_)=>0, Err(PathError::Missing(_))=>2, Err(PathError::Denied(_))=>13, Err(PathError::Workspace(_))=>1
                }}));
        }
        result
    }
    fn walk_checked(&self, s: &str) -> core::result::Result<String, PathError> {
        let info = |dir: &str| {
            self.fs
                .traverse(dir)
                .map_err(PathError::Workspace)?
                .ok_or_else(|| PathError::Missing(format!("{dir}: No such file or directory")))
        };
        let p = walk_path(&self.session.cwd, s, |dir, _| {
            let parent = info(dir)?;
            #[cfg(feature = "observation")]
            if let Some(log) = self.fs.observation() {
                log.record(
                    "search",
                    serde_json::json!({"path":dir,"mode":parent.mode,
                    "allowed":parent.dir && parent.mode & 0o100 != 0}),
                );
            }
            if !parent.dir {
                return Err(PathError::Missing(format!("{dir}: Not a directory")));
            }
            if parent.mode & 0o100 == 0 {
                return Err(PathError::Denied(dir.into()));
            }
            Ok(())
        })?;
        if s.ends_with('/') && !info(&p)?.dir {
            return Err(PathError::Missing(format!("{p}: Not a directory")));
        }
        Ok(p)
    }
    fn ancestor(&self, p: &str) -> Result<Stat> {
        self.fs
            .traverse(p)?
            .ok_or_else(|| format!("{p}: No such file or directory"))
    }
    fn info(&self, p: &str) -> Result<Stat> {
        self.fs
            .stat(p)?
            .ok_or_else(|| format!("{p}: No such file or directory"))
    }
    fn read(&self, p: &str) -> Result<Vec<u8>> {
        self.read_known(p, self.info(p)?)
    }
    fn read_known(&self, p: &str, s: Stat) -> Result<Vec<u8>> {
        let allowed = !s.dir && s.mode & 0o400 != 0;
        #[cfg(feature = "observation")]
        if let Some(log) = self.fs.observation() {
            log.record(
                "access",
                serde_json::json!({"op":"read","path":p,"mode":s.mode,"allowed":allowed}),
            );
        }
        if !allowed {
            return Err(format!("{p}: Permission denied"));
        }
        if s.len > MAX_BYTES {
            return Err("file limit".into());
        }
        self.fs.read(p)
    }
    fn writable(&self, p: &str) -> Result<()> {
        let dir = self.ancestor(parent(p))?;
        let allowed = dir.mode & 0o300 == 0o300;
        #[cfg(feature = "observation")]
        if let Some(log) = self.fs.observation() {
            log.record(
                "parent",
                serde_json::json!({"path":parent(p),"child":p,"mode":dir.mode,
                "umask":self.session.umask,"allowed":allowed}),
            );
        }
        if !allowed {
            return Err(format!("{p}: Permission denied"));
        }
        Ok(())
    }
    fn write(&mut self, p: &str, data: impl Into<Vec<u8>>, append: bool) -> Result<()> {
        let existing = self.fs.stat(p)?;
        #[cfg(feature = "observation")]
        if let Some(s) = existing
            && let Some(log) = self.fs.observation()
        {
            log.record(
                "access",
                serde_json::json!({"op":"write","path":p,"mode":s.mode,
                "allowed":!s.dir && s.mode & 0o200 != 0}),
            );
        }
        let mode = match existing {
            Some(s) if !s.dir && s.mode & 0o200 != 0 => s.mode,
            Some(_) => return Err(format!("{p}: Permission denied")),
            None => {
                self.writable(p)?;
                0o666 & !self.session.umask
            }
        };
        let data = data.into();
        if data.len() > MAX_BYTES {
            return Err("file limit".into());
        }
        if append {
            self.fs.append_owned(p, data, mode)
        } else {
            self.fs.write_owned(p, data, mode)
        }
    }
    fn run(&mut self, argv: &[String], stdin: &mut Input<'_>, redirect: Option<&str>) -> Output {
        if self.fs.cancelled() {
            return Output::error(130, "cancelled");
        }
        if self.left == 0
            || self.depth >= 8
            || argv.is_empty()
            || argv.len() > MAX_ARGS
            || argv.iter().map(String::len).sum::<usize>() > MAX_BYTES
            || stdin.len() > MAX_BYTES
        {
            return Output::error(125, "command limit");
        }
        self.left -= 1;
        self.depth += 1;
        if let Some(log) = self.fs.dispatch_log() {
            log.command(argv);
        }
        #[cfg(feature = "observation")]
        if let Some(log) = self.fs.observation() {
            log.record(
                "invoke",
                serde_json::json!({"position":self.session.position.fields(),
                "cwd":self.session.cwd,"umask":self.session.umask}),
            );
        }
        let result = self
            .command(argv, stdin, redirect)
            .unwrap_or_else(|e| Output::error(1, e));
        self.depth -= 1;
        let result = result.bounded();
        if let Some(log) = self.fs.dispatch_log() {
            if self.depth == 1 && self.delay.and_then(Delay::nanos).is_some() {
                log.suspend();
            } else {
                log.finish(result.status);
            }
        }
        result
    }
    fn reap_child(&self, pid: Option<u32>) -> Output {
        self.fs.reap(pid).unwrap_or_else(|e| Output::error(127, e))
    }
}
impl Output {
    fn bounded(self) -> Self {
        if self.stdout.len() + self.stderr.len() > MAX_BYTES {
            Output::error(125, "output limit")
        } else {
            self
        }
    }
}
pub fn apply_files(fs: &mut (impl Workspace + ?Sized), delta: NativeResponse) -> Result<()> {
    for (p, m) in &delta.mkdirs {
        fs.mkdir(p, *m)?;
    }
    for (p, file) in delta.writes {
        fs.write_owned(&p, file.data, file.mode)?;
    }
    for p in &delta.removes {
        fs.remove(p)?;
    }
    Ok(())
}

#[derive(Default)]
struct Memory<'a> {
    #[cfg(test)]
    log: Option<DispatchLog>,
    #[cfg(test)]
    child: Option<(u32, bool)>,
    caps: protocol::Context<'a>,
    files: BTreeMap<String, NativeFile>,
    // Updated when a file is replaced, extended, removed or displaced.
    // Charging one redirect must not walk all other inputs in the view.
    used: usize,
    dirs: BTreeMap<String, u16>,
    dirty: alloc::collections::BTreeSet<String>,
    removed_dirs: alloc::collections::BTreeSet<String>,
}
impl Workspace for Memory<'_> {
    #[cfg(all(test, feature = "observation"))]
    fn observation(&self) -> Option<Observation> {
        self.log.as_ref()?.observation()
    }
    fn commit_files(&mut self, delta: NativeResponse, _fresh: bool) -> Result<()> {
        // Nothing can race this sparse view. Count the final map, not
        // transient growth in lexical order during a rename or replacement.
        let mut used = self.used;
        let mut names = self.dirty.len();
        for p in delta
            .writes
            .keys()
            .chain(delta.mkdirs.keys())
            .chain(&delta.removes)
        {
            self.mutable(p)?;
            names += usize::from(!self.dirty.contains(p));
            if let Some(old) = self.files.get(p) {
                used -= old.data.len();
            }
        }
        let limit = workspace_limit(self.caps.timer);
        for file in delta.writes.values() {
            used = used
                .checked_add(file.data.len())
                .ok_or("file size overflow")?;
        }
        if used > limit || names > 4096 {
            return Err("workspace limit".into());
        }
        for p in &delta.removes {
            if self.dirs.contains_key(p) {
                let prefix = format!("{p}/");
                if self
                    .dirs
                    .keys()
                    .chain(self.files.keys())
                    .chain(self.caps.snapshot.iter().map(|s| &s.path))
                    .any(|s| s.starts_with(&prefix) && !delta.removes.contains(s))
                    || delta
                        .writes
                        .keys()
                        .chain(delta.mkdirs.keys())
                        .any(|s| s.starts_with(&prefix))
                {
                    return Err("directory not empty".into());
                }
            }
        }
        if self.cancelled() {
            return Err("cancelled".into());
        }
        for p in delta.removes {
            if self.dirs.remove(&p).is_some() {
                self.removed_dirs.insert(p.clone());
            }
            self.files.remove(&p);
            self.dirty.insert(p);
        }
        for (p, mode) in delta.mkdirs {
            self.insert_directory(p, mode);
        }
        for (p, file) in delta.writes {
            self.dirty.insert(p.clone());
            self.files.insert(p, file);
        }
        self.used = used;
        Ok(())
    }
    #[cfg(test)]
    fn defer_reap(&self, pid: Option<u32>) -> Option<u64> {
        let (child, ready) = self.child?;
        (!ready && pid.is_none_or(|p| p == child)).then_some(500)
    }
    #[cfg(test)]
    fn reap(&self, pid: Option<u32>) -> Result<Output> {
        if matches!(self.child, Some((child, true)) if pid.is_none_or(|p| p == child)) {
            Ok(Output::bytes(b"child".to_vec()))
        } else {
            Err("not a child process".into())
        }
    }
    #[cfg(test)]
    fn dispatch_log(&mut self) -> Option<&mut DispatchLog> {
        self.log.as_mut()
    }
    fn timer(&self) -> Option<&dyn Timer> {
        self.caps.timer
    }
    fn process_id(&self) -> Option<core::num::NonZeroU32> {
        self.caps.pid
    }
    fn cancelled(&self) -> bool {
        (self.caps.cancelled)()
    }
    fn unix_time(&self) -> Option<u64> {
        self.caps.timer?.unix_seconds()?.try_into().ok()
    }
    fn snapshot(&self, p: &str) -> Result<Option<alloc::rc::Rc<dyn Pages>>> {
        Ok(self.pinned(p).map(|f| f.pages.clone()))
    }
    fn stat(&self, p: &str) -> Result<Option<Stat>> {
        if let Some(f) = self.pinned(p) {
            return Ok(Some(Stat {
                mode: f.mode,
                dir: false,
                len: usize::try_from(f.pages.size()).map_err(|_| "file limit")?,
            }));
        }
        Ok(self
            .dirs
            .get(p)
            .map(|&mode| Stat {
                mode,
                dir: true,
                len: 0,
            })
            .or_else(|| {
                self.files.get(p).map(|f| Stat {
                    mode: f.mode,
                    dir: false,
                    len: f.data.len(),
                })
            }))
    }
    fn read(&self, p: &str) -> Result<Vec<u8>> {
        if let Some(f) = self.pinned(p) {
            if f.mode & 0o400 == 0 {
                return Err(format!("{p}: Permission denied"));
            }
            if f.pages.size() > MAX_BYTES as u64 {
                return Err("file limit".into());
            }
            let mut bytes = vec![0; f.pages.size() as usize];
            f.pages.read_exact_at(0, &mut bytes)?;
            return Ok(bytes);
        }
        self.files
            .get(p)
            .map(|f| f.data.clone())
            .ok_or_else(|| "missing file".into())
    }
    fn list(&self, p: &str) -> Result<Vec<String>> {
        Ok(self
            .files
            .keys()
            .chain(self.dirs.keys())
            .chain(self.caps.snapshot.iter().map(|s| &s.path))
            .filter(|s| s.as_str() != "/" && parent(s) == p)
            .map(|s| s.rsplit('/').next().unwrap().into())
            .collect())
    }
    fn write(&mut self, p: &str, d: &[u8], mode: u16) -> Result<()> {
        self.write_owned(p, d.to_vec(), mode)
    }
    fn write_owned(&mut self, p: &str, d: Vec<u8>, mode: u16) -> Result<()> {
        self.mutable(p)?;
        let used = self.used - self.files.get(p).map_or(0, |f| f.data.len());
        if d.len() > 2 * MAX_BYTES
            || used + d.len() > workspace_limit(self.caps.timer)
            || self.dirty.len() >= 4096
        {
            return Err("workspace limit".into());
        }
        self.used = used + d.len();
        self.files.insert(p.into(), NativeFile { mode, data: d });
        self.dirty.insert(p.into());
        Ok(())
    }
    fn append(&mut self, p: &str, data: &[u8], mode: u16) -> Result<()> {
        let limit = workspace_limit(self.caps.timer);
        let Some(file) = self.files.get_mut(p) else {
            return self.write(p, data, mode);
        };
        if data.is_empty() {
            return Ok(());
        }
        if file.data.len() + data.len() > MAX_BYTES
            || self.used + data.len() > limit
            || self.dirty.len() >= 4096
        {
            return Err("workspace limit".into());
        }
        file.data.extend_from_slice(data);
        self.used += data.len();
        self.dirty.insert(p.into());
        Ok(())
    }
    fn mkdir(&mut self, p: &str, m: u16) -> Result<()> {
        self.mutable(p)?;
        if self.dirty.len() >= 4096 {
            return Err("directory limit".into());
        }
        self.insert_directory(p.into(), m);
        Ok(())
    }
    fn chmod(&mut self, p: &str, m: u16) -> Result<()> {
        self.mutable(p)?;
        if let Some(file) = self.files.get_mut(p) {
            file.mode = m
        } else if let Some(mode) = self.dirs.get_mut(p) {
            *mode = m
        } else {
            return Err("missing path".into());
        }
        self.dirty.insert(p.into());
        Ok(())
    }
    fn rename(&mut self, src: &str, dest: &str) -> Result<()> {
        self.mutable(src)?;
        self.mutable(dest)?;
        if self.dirs.contains_key(dest) {
            return Err("destination is directory".into());
        }
        let file = self.files.remove(src).ok_or("expected regular file")?;
        if let Some(old) = self.files.insert(dest.into(), file) {
            self.used -= old.data.len();
        }
        self.dirty.insert(src.into());
        self.dirty.insert(dest.into());
        Ok(())
    }
    fn remove(&mut self, p: &str) -> Result<()> {
        self.mutable(p)?;
        if self.dirs.contains_key(p) {
            // A sparse interpreter may not know every child. Never detach
            // a directory while the authoritative view still has children.
            let prefix = format!("{p}/");
            if p == "/"
                || self
                    .files
                    .range(prefix.clone()..)
                    .next()
                    .is_some_and(|(k, _)| k.starts_with(&prefix))
                || self
                    .dirs
                    .range(prefix.clone()..)
                    .next()
                    .is_some_and(|(k, _)| k.starts_with(&prefix))
                || self
                    .caps
                    .snapshot
                    .as_ref()
                    .is_some_and(|s| s.path.starts_with(&prefix))
            {
                return Err("directory not empty".into());
            }
            self.dirs.remove(p);
            self.removed_dirs.insert(p.into());
        }
        if let Some(old) = self.files.remove(p) {
            self.used -= old.data.len();
        }
        self.dirty.insert(p.into());
        Ok(())
    }
}
fn decode(s: &str) -> Result<Vec<u8>> {
    protocol::decode(s, 2 * MAX_BYTES).map_err(|_| "invalid base64".into())
}
impl Memory<'_> {
    fn pinned(&self, path: &str) -> Option<&protocol::Snapshot> {
        self.caps.snapshot.as_ref().filter(|s| s.path == path)
    }
    // Package deltas and shell mkdir share the same creation rule.
    // BTreeMap visits each new parent before its children.
    fn insert_directory(&mut self, path: String, mode: u16) {
        let inherited = self.dirs.get(parent(&path)).copied().unwrap_or(0) & SETGID;
        self.dirty.insert(path.clone());
        self.dirs.insert(path, mode | inherited);
    }
    fn mutable(&self, path: &str) -> Result<()> {
        if self.pinned(path).is_some() {
            Err("immutable snapshot".into())
        } else {
            Ok(())
        }
    }
    fn load(&mut self, r: &mut NativeRequest) -> Result<()> {
        self.dirs = core::mem::take(&mut r.dirs);
        self.dirs.entry("/".into()).or_insert(0o755);
        self.dirs.entry(r.cwd.clone()).or_insert(0o755);
        if self.dirs.len() + r.files.len() + usize::from(self.caps.snapshot.is_some()) > 4096 {
            return Err("workspace limit".into());
        }
        for (p, &mode) in &self.dirs {
            check_path(p)?;
            if !protocol::valid_mode(mode) {
                return Err("invalid mode".into());
            }
        }
        if let Some(pin) = &self.caps.snapshot {
            check_path(&pin.path)?;
            if self.dirs.contains_key(&pin.path)
                || r.files.contains_key(&pin.path)
                || !protocol::valid_mode(pin.mode)
                || pin.mode & 0o400 == 0
            {
                return Err("invalid snapshot".into());
            }
        }
        let mut used = 0usize;
        let limit = workspace_limit(self.caps.timer);
        for (p, f) in &r.files {
            check_path(p)?;
            if !protocol::valid_mode(f.mode) || self.dirs.contains_key(p) {
                return Err("invalid file".into());
            }
            used = used
                .checked_add(f.data.len())
                .filter(|n| *n <= limit && f.data.len() <= 2 * MAX_BYTES)
                .ok_or("workspace limit")?;
        }
        self.files = core::mem::take(&mut r.files);
        self.used = used;
        for key in self
            .files
            .keys()
            .chain(self.dirs.keys())
            .chain(self.caps.snapshot.iter().map(|s| &s.path))
            .cloned()
            .collect::<Vec<_>>()
        {
            let mut p = parent(&key);
            while !self.dirs.contains_key(p) {
                if self.files.contains_key(p) || self.pinned(p).is_some() || self.dirs.len() >= 4096
                {
                    return Err("invalid parent".into());
                }
                self.dirs.insert(p.into(), 0o755);
                p = parent(p);
            }
        }
        Ok(())
    }
    fn finish(mut self, out: Output) -> NativeResponse {
        let mut r = NativeResponse {
            v: protocol::VERSION,
            status: out.status,
            stdout: out.stdout,
            stderr: out.stderr,
            ..Default::default()
        };
        let mut removed_dirs = Vec::new();
        for p in self.dirty {
            if let Some(file) = self.files.remove(&p) {
                r.writes.insert(p, file);
            } else if let Some(m) = self.dirs.remove(&p) {
                r.mkdirs.insert(p, m);
            } else if self.removed_dirs.contains(&p) {
                removed_dirs.push(p)
            } else {
                r.removes.push(p)
            }
        }
        // Paths in the dirty set sort parents first. Deliver directory
        // removals last and in reverse order so each one is empty.
        r.removes.extend(removed_dirs.into_iter().rev());
        r
    }
}

/// Inner byte API. All capabilities belong to the caller's activity. No
/// context can be requested through argv, stdin, env or a path spelling.
pub fn invoke_native(r: NativeRequest, ctx: protocol::Context<'_>) -> Option<NativeResponse> {
    if r.v == protocol::VERSION && r.argv.first().is_some_and(|cmd| !owns(cmd)) {
        return None;
    }
    Some(dispatch_native(r, ctx))
}

/// Final byte dispatcher. OS workers use Session directly on their live
/// Workspace. Only the sparse adapter materializes a temporary file map.
pub fn dispatch_native(mut r: NativeRequest, ctx: protocol::Context<'_>) -> NativeResponse {
    let mut fs = Memory {
        caps: ctx,
        ..Default::default()
    };
    if r.v != protocol::VERSION || r.argv.is_empty() {
        return fs.finish(Output::error(2, "invalid v1 request"));
    }
    let result = (|| {
        let mut s = Session::new(&r.cwd)?;
        fs.load(&mut r)?;
        s.env = r.env;
        Ok::<_, String>(s.run_input(&mut fs, &r.argv, Cow::Owned(r.stdin)))
    })()
    .unwrap_or_else(|e| Output::error(2, e));
    fs.finish(result)
}

/// Unknown top-level commands are left for the other packages.
pub fn invoke(request: &[u8]) -> Option<Vec<u8>> {
    wire(request, false)
}
/// Final endpoint. Unknown commands have shell status 127.
pub fn dispatch(request: &[u8]) -> Vec<u8> {
    wire(request, true).unwrap()
}
fn from_wire(r: Request) -> Result<NativeRequest> {
    let files = r
        .files
        .into_iter()
        .map(|(p, f)| {
            Ok((
                p,
                NativeFile {
                    mode: f.mode,
                    data: decode(&f.data_b64)?,
                },
            ))
        })
        .collect::<Result<_>>()?;
    Ok(NativeRequest {
        v: r.v,
        argv: r.argv,
        cwd: r.cwd,
        env: r.env,
        stdin: decode(&r.stdin_b64)?,
        files,
        dirs: r.dirs,
    })
}
fn to_wire(r: NativeResponse) -> Vec<u8> {
    let out = Response {
        v: r.v,
        status: r.status,
        stdout_b64: B64.encode(r.stdout),
        stderr_b64: B64.encode(r.stderr),
        writes: r
            .writes
            .into_iter()
            .map(|(p, f)| {
                (
                    p,
                    File {
                        mode: f.mode,
                        data_b64: B64.encode(f.data),
                    },
                )
            })
            .collect(),
        mkdirs: r.mkdirs,
        removes: r.removes,
    };
    serde_json::to_vec(&out).unwrap()
}
fn wire(request: &[u8], all: bool) -> Option<Vec<u8>> {
    let parsed = protocol::parse_request(request, 2 * MAX_BYTES).ok();
    let r = match parsed.filter(|r| !r.argv.is_empty()) {
        Some(r) if !all && !owns(&r.argv[0]) => return None,
        Some(r) => from_wire(r),
        None => Err("invalid v1 request".into()),
    };
    Some(to_wire(match r {
        Ok(r) => dispatch_native(r, protocol::Context::default()),
        Err(e) => Memory::default().finish(Output::error(2, e)),
    }))
}
#[cfg(all(test, target_os = "linux"))]
mod differential;
#[cfg(test)]
mod tests;
