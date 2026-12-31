//! A bounded Python subset for native tool sessions. All state belongs to one
//! invocation. Only paths supplied by the workspace may be read.
#![no_std]
#![forbid(unsafe_code)]
#[macro_use]
extern crate alloc;
use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
mod entry;
#[cfg(test)]
mod entry_tests;
mod spill;
pub use entry::*;
pub use wagent_native_protocol::{
    Context, NativeFile, NativeRequest, NativeResponse, Pages, Snapshot, Timer,
};
use wagent_native_protocol::{WORKSPACE_BYTES, valid_path as valid};
mod array;
mod binary;
mod random;
mod rdf;
mod tasks;

mod builtins;
mod bytecode;
mod subprocess;
pub use bytecode::py_compile_inputs;
mod codec;
mod convex;
mod data;
mod database;
mod decimal;
mod grid;
mod hashing;
mod heap;
mod inspect;
mod json;
mod least_squares;
mod npy;
mod numbers;
mod parquet;
mod paths;
pub use paths::{DirectoryView, PathKind};
mod pattern;
mod picture;
mod schema;
mod span;
mod syntax;
#[cfg(test)]
mod tests;
mod vm;
mod wheel;
use vm::*;
pub use wheel::{WheelPlan, wheel_plan};
mod exception;
use exception::{Exception, Exit};
type R<T> = Result<T, Exception>;
// Per-file, decoded input and stream bound. Only staged transfers
// need a resident window of this size. Aggregate usage uses WORKSPACE_BYTES.
const MAX: usize = 2 * 1024 * 1024;
const ITEMS: usize = 65536;
// The workspace exposes rwx and directory setgid. The on-disk directory
// marker is private to the environment and never a command permission.
const SETGID: u16 = 0o2000;
const DIR_BITS: u16 = SETGID | 0o777;

#[derive(Default)]
struct Fs {
    snapshot: Option<Snapshot>,
    cwd: String,
    env: BTreeMap<String, String>,
    files: BTreeMap<String, (u16, Arc<Vec<u8>>)>,
    dirs: BTreeMap<String, u16>,
    dirty: BTreeSet<String>,
    output: Option<Rc<dyn wagent_native_protocol::FileOutput>>,
    staged: BTreeMap<String, (u16, Rc<dyn Pages>)>,
    closed: BTreeSet<String>,
    workspace: Option<usize>,
    failed: bool,
    created: BTreeSet<String>,
    new_dirs: BTreeMap<String, u16>,
    removed: BTreeSet<String>,
    deleted_dirs: BTreeMap<String, u16>,
    input: Vec<u8>,
    out: Vec<u8>,
    err: Vec<u8>,
}
fn parent(p: &str) -> &str {
    p.rsplit_once('/')
        .map(|v| v.0)
        .filter(|p| !p.is_empty())
        .unwrap_or("/")
}
fn limited(n: usize, limit: usize) -> R<()> {
    if n > limit {
        Err("MemoryError: native allocation limit".into())
    } else {
        Ok(())
    }
}
fn push(b: &mut Vec<u8>, data: &[u8]) -> R<()> {
    limited(b.len() + data.len(), MAX)?;
    b.extend_from_slice(data);
    Ok(())
}
#[cfg(test)]
fn decode(s: &str) -> R<Vec<u8>> {
    B64.decode(s).map_err(|_| "invalid base64".into())
}
impl Fs {
    fn init(&mut self, r: NativeRequest) -> R<()> {
        if r.v != 1
            || !valid(&r.cwd)
            || r.files.len() + r.dirs.len() + usize::from(self.snapshot.is_some()) > 4096
        {
            return Err("invalid v1 workspace".into());
        }
        self.cwd = r.cwd;
        self.env = r.env;
        self.dirs = r.dirs;
        self.input = r.stdin;
        let mut total = self.input.len();
        limited(total, MAX)?;
        for (p, f) in r.files {
            if !valid(&p) || p == "/" || self.dirs.contains_key(&p) || f.mode > 0o777 {
                return Err("invalid file".into());
            }
            let b = f.data;
            total += b.len();
            limited(total, MAX)?;
            self.files.insert(p, (f.mode, Arc::new(b)));
        }
        if self
            .dirs
            .iter()
            .any(|(p, m)| !valid(p) || m & !DIR_BITS != 0)
        {
            return Err("invalid directory".into());
        }
        self.dirs.entry(self.cwd.clone()).or_insert(0o755);
        self.dirs.entry("/".into()).or_insert(0o755);
        if let Some(s) = &self.snapshot
            && (!valid(&s.path)
                || s.mode > 0o777
                || self.dirs.contains_key(&s.path)
                || self.files.contains_key(&s.path))
        {
            return Err("invalid snapshot".into());
        }
        for p in self
            .files
            .keys()
            .chain(self.snapshot.iter().map(|s| &s.path))
            .chain(self.dirs.keys().cloned().collect::<Vec<_>>().iter())
        {
            let mut d = parent(p);
            while d != "/" {
                if self.is_file(d) {
                    return Err("NotADirectoryError".into());
                }
                if self.dirs.contains_key(d) {
                    break;
                }
                limited(self.dirs.len() + 1, 4096)?;
                self.dirs.insert(d.into(), 0o755);
                d = parent(d)
            }
        }
        if self.files.contains_key(&self.cwd) {
            return Err("NotADirectoryError".into());
        }
        Ok(())
    }
    fn path(&self, p: &str) -> R<String> {
        Self::walk(self.path_base(p), p, |dir| Ok(self.local_kind(dir)))
    }
    fn path_base(&self, p: &str) -> String {
        if p.starts_with('/') {
            String::new()
        } else {
            self.cwd.trim_end_matches('/').into()
        }
    }
    fn walk(
        mut a: String,
        p: &str,
        mut lookup: impl FnMut(&str) -> R<Option<PathKind>>,
    ) -> R<String> {
        if p.is_empty() || p.len() > 4096 || p.contains('\0') {
            return Err("ValueError: invalid path".into());
        }
        for c in p.split('/') {
            if c.is_empty() {
                continue;
            }
            let dir = if a.is_empty() { "/" } else { &a };
            match lookup(dir)? {
                Some(PathKind::Directory(mode)) if mode & 0o100 == 0 => {
                    return Err(
                        format!("PermissionError: [Errno 13] Permission denied: '{p}'").into(),
                    );
                }
                Some(PathKind::File) => return Err("NotADirectoryError".into()),
                _ => {}
            }
            match c {
                "." => {}
                ".." => a.truncate(a.rfind('/').unwrap_or(0)),
                _ => {
                    a.push('/');
                    a.push_str(c)
                }
            }
        }
        if a.is_empty() {
            a.push('/')
        }
        if !valid(&a) {
            return Err("ValueError: invalid path".into());
        }
        Ok(a)
    }
    fn pinned(&self, p: &str) -> bool {
        self.snapshot.as_ref().is_some_and(|s| s.path == p)
    }
    fn is_file(&self, p: &str) -> bool {
        self.pinned(p) || self.files.contains_key(p) || self.staged.contains_key(p)
    }
    fn access(&self, p: &str, read: bool, write: bool, create: bool) -> R<u16> {
        if self.pinned(p) {
            return Err(if write || create {
                "PermissionError: immutable snapshot"
            } else {
                "NotImplementedError: snapshot requires a paged reader"
            }
            .into());
        }
        if self.dirs.contains_key(p) {
            return Err(format!("IsADirectoryError: '{p}'").into());
        }
        let mode = match self
            .files
            .get(p)
            .map(|f| f.0)
            .or_else(|| self.staged.get(p).map(|f| f.0))
        {
            Some(m) if (!read || m & 0o400 != 0) && (!write || m & 0o200 != 0) => {
                return Ok(m);
            }
            Some(_) => None,
            None if create && self.dirs.contains_key(parent(p)) => self
                .dirs
                .get(parent(p))
                .filter(|m| *m & 0o300 == 0o300)
                .map(|_| 0o644),
            None => {
                return Err(format!(
                    "FileNotFoundError: [Errno 2] No such file or directory: '{p}'"
                )
                .into());
            }
        };
        mode.ok_or_else(|| format!("PermissionError: [Errno 13] Permission denied: '{p}'").into())
    }
    // Open descriptors pin their files. Standalone wheel resolution
    // runs before there can be any staged output.
    fn resident(&self, p: &str) -> R<&[u8]> {
        self.access(p, true, false, false)?;
        self.files
            .get(p)
            .map(|f| f.1.as_slice())
            .ok_or_else(|| "OSError: file not resident".into())
    }
    fn read(&mut self, p: &str) -> R<&[u8]> {
        Ok(self.readable(p)?)
    }
    fn readable(&mut self, p: &str) -> R<&Arc<Vec<u8>>> {
        self.access(p, true, false, false)?;
        self.restore(p)?;
        Ok(&self.files[p].1)
    }
    fn resident_space(&self, p: &str) -> usize {
        let other: usize = self
            .files
            .iter()
            .filter(|(k, _)| k.as_str() != p)
            .map(|(_, x)| x.1.len())
            .sum();
        MAX.saturating_sub(other)
    }
    fn write(&mut self, p: &str, b: &[u8], at: usize, truncate: bool) -> R<()> {
        if self.deleted_dirs.contains_key(p) {
            return Err("NotImplementedError: replace directory with file".into());
        }
        let m = self.access(p, false, true, true)?;
        let n = at.checked_add(b.len()).ok_or("OverflowError")?;
        self.reserve_file(p, n)?;
        let exists = self.is_file(p);
        if truncate {
            self.withdraw(p)?;
        } else {
            self.restore(p)?;
        }
        if !exists {
            limited(self.files.len() + self.staged.len() + 1, 4096)?;
            if !self.removed.contains(p) {
                self.created.insert(p.into());
            }
        }
        let dest = &mut self
            .files
            .entry(p.into())
            .or_insert_with(|| (m, Arc::default()))
            .1;
        if truncate && Arc::strong_count(dest) > 1 {
            *dest = Arc::default();
        }
        let dst = Arc::make_mut(dest);
        if truncate {
            dst.clear()
        }
        if n > dst.len() {
            dst.resize(n, 0)
        }
        dst[at..n].copy_from_slice(b);
        self.dirty.insert(p.into());
        self.removed.remove(p);
        Ok(())
    }
    fn exit_status(&mut self, result: R<i32>) -> i32 {
        match result {
            Ok(n) => n,
            Err(e) => {
                if push(&mut self.err, format!("{e}\n").as_bytes()).is_err() {
                    self.err = b"MemoryError: stderr limit\n".to_vec()
                }
                1
            }
        }
    }
    fn finish(&mut self, result: R<i32>, retain: bool) -> NativeResponse {
        self.deleted_dirs.clear();
        self.created.clear();
        let status = self.exit_status(result);
        let writes = core::mem::take(&mut self.dirty)
            .into_iter()
            .filter_map(|p| {
                // Only retained sessions still need the written bytes after delivery.
                let (mode, data) = if retain {
                    self.files.get(&p).cloned()
                } else {
                    self.files.remove(&p)
                }?;
                Some((
                    p,
                    NativeFile {
                        mode,
                        data: Arc::unwrap_or_clone(data),
                    },
                ))
            })
            .collect();
        NativeResponse {
            v: 1,
            status,
            stdout: core::mem::take(&mut self.out),
            stderr: core::mem::take(&mut self.err),
            writes,
            mkdirs: core::mem::take(&mut self.new_dirs),
            removes: core::mem::take(&mut self.removed)
                .into_iter()
                .rev()
                .collect(),
        }
    }
}
#[cfg(test)]
mod runtime_tests;

#[cfg(test)]
mod long_tests;
#[cfg(test)]
mod pool_tests;
