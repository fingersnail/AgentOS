//! Bounded native commands. The byte protocol is an adapter; the kernel supplies
//! a per-activity Workspace, so even a pipeline never serializes an entire view.
#![no_std]
#![forbid(unsafe_code)]
#[macro_use]
extern crate alloc;
use alloc::{
    collections::BTreeMap,
    string::{String, ToString},
    vec::Vec,
};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use serde::{Deserialize, Serialize};
mod clock;
mod commands;
mod files;
mod image;
mod inputs;
mod packages;
mod shell;
pub use shell::{Script, Step};
pub use wagent_native_data::sql::Pages;
pub use wagent_native_language::Timer;
pub const MAX_BYTES: usize = 1024 * 1024;
pub const MAX_ARGS: usize = 1024;
pub type Result<T> = core::result::Result<T, String>;
#[derive(Clone, Copy, Debug)]
pub struct Stat {
    pub mode: u16,
    pub dir: bool,
    pub len: usize,
}
/// Optional, assignment-local terminal. A partial line at EOF is followed
/// by None. An implementation must wake input waiters on cancellation.
pub trait Terminal {
    fn read_line(&self) -> Result<Option<Vec<u8>>>;
    fn publish(&self, part: Output) -> Result<()>;
}
pub trait Workspace {
    fn terminal(&self) -> Option<&dyn Terminal> {
        None
    }
    // Scheduling and process identifiers belong to the owner of the view.
    // The stateless v1 adapter provides no clock or process namespace.
    fn timer(&self) -> Option<&dyn Timer> {
        None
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
    fn processes(&self) -> Result<Vec<(u32, String, bool)>> {
        Err("process table unavailable".into())
    }
    fn interrupted(&self) -> bool {
        false
    }
    fn stat(&self, path: &str) -> Result<Option<Stat>>;
    fn read(&self, path: &str) -> Result<Vec<u8>>;
    /// A single authorized immutable revision, bounded by logical EOF.
    /// The no_std pager and all of its handles stay on this activity.
    fn snapshot(&self, _path: &str) -> Result<Option<alloc::rc::Rc<dyn Pages>>> {
        Ok(None)
    }
    fn list(&self, path: &str) -> Result<Vec<String>>;
    fn write(&mut self, path: &str, data: &[u8], mode: u16) -> Result<()>;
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
    pub env: BTreeMap<String, String>,
    pub status: i32,
    pub umask: u16,
    errexit: bool,
    pipefail: bool,
    nounset: bool,
    last_pid: Option<u32>,
    // An explicit exit crosses sourced files and loops, but a forked
    // pipeline stage or command substitution owns a copy of this state.
    exiting: bool,
    line: u32,
    // Zero is the script name. Positional arguments are never environment keys.
    positional: Vec<String>,
}
impl Session {
    pub fn new(cwd: &str) -> Result<Self> {
        check_path(cwd)?;
        Ok(Self {
            cwd: cwd.into(),
            env: BTreeMap::new(),
            status: 0,
            umask: 0o022,
            errexit: false,
            pipefail: false,
            nounset: false,
            last_pid: None,
            exiting: false,
            line: 0,
            positional: vec!["sh".into()],
        })
    }
    pub fn run(&mut self, fs: &mut dyn Workspace, argv: &[String], stdin: &[u8]) -> Output {
        self.exiting = false;
        let mut ctx = Context {
            fs,
            session: self,
            left: 4096,
            depth: 0,
            combined: false,
            delay: None,
        };
        let out = ctx.run(argv, stdin);
        ctx.session.status = out.status;
        out
    }
}
struct Context<'a> {
    fs: &'a mut dyn Workspace,
    session: &'a mut Session,
    left: usize,
    depth: u8,
    combined: bool,
    delay: Option<u64>,
}
fn check_path(path: &str) -> Result<()> {
    if path == "/" {
        return Ok(());
    }
    if path.len() > 4096
        || !path.starts_with('/')
        || path.contains('\0')
        || path[1..]
            .split('/')
            .any(|s| matches!(s, "" | "." | "..") || s.len() > 255)
    {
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
    if path.is_empty() || path.len() > 4096 || path.contains('\0') {
        return Err("invalid path".into());
    }
    let mut p = if path.starts_with('/') {
        String::new()
    } else {
        cwd.trim_end_matches('/').into()
    };
    for name in path.split('/') {
        match name {
            "" | "." => {}
            ".." => p.truncate(p.rfind('/').unwrap_or(0)),
            _ => {
                p.push('/');
                p.push_str(name)
            }
        }
    }
    if p.is_empty() {
        p.push('/')
    }
    check_path(&p)?;
    Ok(p)
}
impl Context<'_> {
    fn path(&self, s: &str) -> Result<String> {
        let p = resolve(&self.session.cwd, s)?;
        let mut dir = parent(&p);
        loop {
            let info = self.info(dir)?;
            if !info.dir || info.mode & 0o100 == 0 {
                return Err(format!("{dir}: not searchable"));
            }
            if dir == "/" {
                break;
            }
            dir = parent(dir);
        }
        Ok(p)
    }
    fn info(&self, p: &str) -> Result<Stat> {
        self.fs
            .stat(p)?
            .ok_or_else(|| format!("{p}: No such file or directory"))
    }
    fn read(&self, p: &str) -> Result<Vec<u8>> {
        let s = self.info(p)?;
        if s.dir || s.mode & 0o400 == 0 {
            return Err(format!("{p}: Permission denied"));
        }
        if s.len > MAX_BYTES {
            return Err("file limit".into());
        }
        self.fs.read(p)
    }
    fn writable(&self, p: &str) -> Result<()> {
        if self.info(parent(p))?.mode & 0o300 != 0o300 {
            return Err(format!("{p}: Permission denied"));
        }
        Ok(())
    }
    fn write(&mut self, p: &str, data: impl Into<Vec<u8>>, append: bool) -> Result<()> {
        let mode = match self.fs.stat(p)? {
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
    fn run(&mut self, argv: &[String], stdin: &[u8]) -> Output {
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
        let result = self
            .command(argv, stdin)
            .unwrap_or_else(|e| Output::error(1, e));
        self.depth -= 1;
        if result.stdout.len() + result.stderr.len() > MAX_BYTES {
            Output::error(125, "output limit")
        } else {
            result
        }
    }
}
#[derive(Serialize, Deserialize, Clone)]
struct File {
    mode: u16,
    data_b64: String,
}
#[derive(Serialize, Deserialize, Default)]
struct Request {
    v: u8,
    argv: Vec<String>,
    cwd: String,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    stdin_b64: String,
    #[serde(default)]
    files: BTreeMap<String, File>,
    #[serde(default)]
    dirs: BTreeMap<String, u16>,
}
#[derive(Default, Serialize, Deserialize)]
struct Response {
    v: u8,
    status: i32,
    stdout_b64: String,
    stderr_b64: String,
    writes: BTreeMap<String, File>,
    mkdirs: BTreeMap<String, u16>,
    removes: Vec<String>,
}
#[derive(Default)]
struct Memory {
    files: BTreeMap<String, (u16, Vec<u8>)>,
    dirs: BTreeMap<String, u16>,
    dirty: alloc::collections::BTreeSet<String>,
}
impl Workspace for Memory {
    fn stat(&self, p: &str) -> Result<Option<Stat>> {
        Ok(self
            .dirs
            .get(p)
            .map(|&mode| Stat {
                mode,
                dir: true,
                len: 0,
            })
            .or_else(|| {
                self.files.get(p).map(|(m, b)| Stat {
                    mode: *m,
                    dir: false,
                    len: b.len(),
                })
            }))
    }
    fn read(&self, p: &str) -> Result<Vec<u8>> {
        self.files
            .get(p)
            .map(|(_, d)| d.clone())
            .ok_or_else(|| "missing file".into())
    }
    fn list(&self, p: &str) -> Result<Vec<String>> {
        Ok(self
            .files
            .keys()
            .chain(self.dirs.keys())
            .filter(|s| s.as_str() != "/" && parent(s) == p)
            .map(|s| s.rsplit('/').next().unwrap().into())
            .collect())
    }
    fn write(&mut self, p: &str, d: &[u8], mode: u16) -> Result<()> {
        self.write_owned(p, d.to_vec(), mode)
    }
    fn write_owned(&mut self, p: &str, d: Vec<u8>, mode: u16) -> Result<()> {
        let used: usize = self
            .files
            .iter()
            .filter(|(k, _)| k.as_str() != p)
            .map(|(_, v)| v.1.len())
            .sum();
        if used + d.len() > 2 * MAX_BYTES || self.dirty.len() >= 4096 {
            return Err("workspace limit".into());
        }
        self.files.insert(p.into(), (mode, d));
        self.dirty.insert(p.into());
        Ok(())
    }
    fn append(&mut self, p: &str, data: &[u8], mode: u16) -> Result<()> {
        let Some((_, bytes)) = self.files.get(p) else {
            return self.write(p, data, mode);
        };
        if data.is_empty() {
            return Ok(());
        }
        let used: usize = self.files.values().map(|(_, b)| b.len()).sum();
        if bytes.len() + data.len() > MAX_BYTES
            || used + data.len() > 2 * MAX_BYTES
            || self.dirty.len() >= 4096
        {
            return Err("workspace limit".into());
        }
        self.files.get_mut(p).unwrap().1.extend_from_slice(data);
        self.dirty.insert(p.into());
        Ok(())
    }
    fn mkdir(&mut self, p: &str, m: u16) -> Result<()> {
        if self.dirty.len() >= 4096 {
            return Err("directory limit".into());
        }
        self.dirs.insert(p.into(), m);
        self.dirty.insert(p.into());
        Ok(())
    }
    fn chmod(&mut self, p: &str, m: u16) -> Result<()> {
        if let Some((mode, _)) = self.files.get_mut(p) {
            *mode = m
        } else if let Some(mode) = self.dirs.get_mut(p) {
            *mode = m
        } else {
            return Err("missing path".into());
        }
        self.dirty.insert(p.into());
        Ok(())
    }
    fn rename(&mut self, src: &str, dest: &str) -> Result<()> {
        if self.dirs.contains_key(dest) {
            return Err("destination is directory".into());
        }
        let file = self.files.remove(src).ok_or("expected regular file")?;
        self.files.insert(dest.into(), file);
        self.dirty.insert(src.into());
        self.dirty.insert(dest.into());
        Ok(())
    }
    fn remove(&mut self, p: &str) -> Result<()> {
        self.dirs.remove(p);
        self.files.remove(p);
        self.dirty.insert(p.into());
        Ok(())
    }
}
fn decode(s: &str) -> Result<Vec<u8>> {
    B64.decode(s).map_err(|_| "invalid base64".into())
}
impl Memory {
    fn load(&mut self, r: &mut Request) -> Result<()> {
        self.dirs = core::mem::take(&mut r.dirs);
        self.dirs.entry("/".into()).or_insert(0o755);
        self.dirs.entry(r.cwd.clone()).or_insert(0o755);
        if self.dirs.len() + r.files.len() > 4096 {
            return Err("workspace limit".into());
        }
        for (p, &mode) in &self.dirs {
            check_path(p)?;
            if mode > 0o7777 {
                return Err("invalid mode".into());
            }
        }
        for (p, f) in core::mem::take(&mut r.files) {
            check_path(&p)?;
            if f.mode > 0o7777 || self.dirs.contains_key(&p) {
                return Err("invalid file".into());
            }
            self.files.insert(p, (f.mode, decode(&f.data_b64)?));
        }
        for key in self
            .files
            .keys()
            .chain(self.dirs.keys())
            .cloned()
            .collect::<Vec<_>>()
        {
            let mut p = parent(&key);
            while !self.dirs.contains_key(p) {
                if self.files.contains_key(p) || self.dirs.len() >= 4096 {
                    return Err("invalid parent".into());
                }
                self.dirs.insert(p.into(), 0o755);
                p = parent(p);
            }
        }
        Ok(())
    }
    fn finish(mut self, out: Output) -> Vec<u8> {
        let mut r = Response {
            v: 1,
            status: out.status,
            stdout_b64: B64.encode(out.stdout),
            stderr_b64: B64.encode(out.stderr),
            ..Response::default()
        };
        for p in self.dirty {
            if let Some((mode, d)) = self.files.remove(&p) {
                r.writes.insert(
                    p,
                    File {
                        mode,
                        data_b64: B64.encode(d),
                    },
                );
            } else if let Some(m) = self.dirs.remove(&p) {
                r.mkdirs.insert(p, m);
            } else {
                r.removes.push(p)
            }
        }
        serde_json::to_vec(&r).unwrap()
    }
}
/// Unknown top-level commands are left for the other packages.
pub fn invoke(request: &[u8]) -> Option<Vec<u8>> {
    wire(request, false)
}
/// Final endpoint. Unknown commands have shell status 127.
pub fn dispatch(request: &[u8]) -> Vec<u8> {
    wire(request, true).unwrap()
}
fn wire(request: &[u8], all: bool) -> Option<Vec<u8>> {
    let mut fs = Memory::default();
    let parsed = (request.len() <= 2 * MAX_BYTES)
        .then(|| serde_json::from_slice::<Request>(request).ok())
        .flatten();
    let Some(mut r) = parsed.filter(|r| r.v == 1 && !r.argv.is_empty()) else {
        return Some(fs.finish(Output::error(2, "invalid v1 request")));
    };
    if !all && !commands::owns(&r.argv[0]) {
        return None;
    }
    let result = (|| {
        let mut s = Session::new(&r.cwd)?;
        fs.load(&mut r)?;
        s.env = r.env;
        Ok::<_, String>(s.run(&mut fs, &r.argv, &decode(&r.stdin_b64)?))
    })()
    .unwrap_or_else(|e| Output::error(2, e));
    Some(fs.finish(result))
}
#[cfg(all(test, target_os = "linux"))]
mod differential;
#[cfg(test)]
mod tests;
