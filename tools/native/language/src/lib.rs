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
    vec::Vec,
};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use serde::{Deserialize, Serialize};
mod array;
mod builtins;
mod codec;
mod data;
mod parquet;
mod syntax;
#[cfg(test)]
mod tests;
mod vm;
use vm::*;
type R<T> = Result<T, String>;
const MAX: usize = 2 * 1024 * 1024;
const ITEMS: usize = 65536;

#[derive(Deserialize)]
struct Request {
    v: u8,
    argv: Vec<String>,
    cwd: String,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    stdin_b64: String,
    #[serde(default)]
    files: BTreeMap<String, WireFile>,
    #[serde(default)]
    dirs: BTreeMap<String, u16>,
}
#[derive(Deserialize, Serialize)]
struct WireFile {
    mode: u16,
    data_b64: String,
}
#[derive(Serialize, Default)]
struct Response {
    v: u8,
    status: i32,
    stdout_b64: String,
    stderr_b64: String,
    writes: BTreeMap<String, WireFile>,
    mkdirs: BTreeMap<String, u16>,
    removes: Vec<String>,
}
#[derive(Default)]
struct Fs {
    cwd: String,
    env: BTreeMap<String, String>,
    files: BTreeMap<String, (u16, Vec<u8>)>,
    dirs: BTreeMap<String, u16>,
    dirty: BTreeSet<String>,
    new_dirs: BTreeMap<String, u16>,
    removed: BTreeSet<String>,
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
fn valid(p: &str) -> bool {
    p == "/"
        || p.starts_with('/')
            && p.len() <= 4096
            && !p.contains('\0')
            && p[1..]
                .split('/')
                .all(|c| !matches!(c, "" | "." | "..") && c.len() <= 255)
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
fn decode(s: &str) -> R<Vec<u8>> {
    B64.decode(s).map_err(|_| "invalid base64".into())
}
impl Fs {
    fn init(&mut self, r: Request) -> R<()> {
        if r.v != 1 || !valid(&r.cwd) || r.files.len() + r.dirs.len() > 4096 {
            return Err("invalid v1 workspace".into());
        }
        self.cwd = r.cwd;
        self.env = r.env;
        self.dirs = r.dirs;
        self.input = decode(&r.stdin_b64)?;
        let mut total = self.input.len();
        limited(total, MAX)?;
        for (p, f) in r.files {
            if !valid(&p) || p == "/" || self.dirs.contains_key(&p) || f.mode > 0o7777 {
                return Err("invalid file".into());
            }
            let b = decode(&f.data_b64)?;
            total += b.len();
            limited(total, MAX)?;
            self.files.insert(p, (f.mode, b));
        }
        if self.dirs.iter().any(|(p, m)| !valid(p) || *m > 0o7777) {
            return Err("invalid directory".into());
        }
        self.dirs.entry(self.cwd.clone()).or_insert(0o755);
        self.dirs.entry("/".into()).or_insert(0o755);
        for p in self
            .files
            .keys()
            .chain(self.dirs.keys().cloned().collect::<Vec<_>>().iter())
        {
            let mut d = parent(p);
            while d != "/" {
                if self.files.contains_key(d) {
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
        if p.is_empty() || p.len() > 4096 || p.contains('\0') {
            return Err("ValueError: invalid path".into());
        }
        let mut a = if p.starts_with('/') {
            String::new()
        } else {
            self.cwd.trim_end_matches('/').into()
        };
        for c in p.split('/') {
            if c.is_empty() {
                continue;
            }
            let dir = if a.is_empty() { "/" } else { &a };
            if self.dirs.get(dir).is_some_and(|m| m & 0o100 == 0) {
                return Err(format!(
                    "PermissionError: [Errno 13] Permission denied: '{p}'"
                ));
            }
            if self.files.contains_key(dir) {
                return Err("NotADirectoryError".into());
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
    fn access(&self, p: &str, read: bool, write: bool, create: bool) -> R<u16> {
        if self.dirs.contains_key(p) {
            return Err(format!("IsADirectoryError: '{p}'"));
        }
        let mode = match self.files.get(p) {
            Some((m, _)) if (!read || m & 0o400 != 0) && (!write || m & 0o200 != 0) => {
                return Ok(*m);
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
                ));
            }
        };
        mode.ok_or_else(|| format!("PermissionError: [Errno 13] Permission denied: '{p}'"))
    }
    fn read(&self, p: &str) -> R<&[u8]> {
        self.access(p, true, false, false)?;
        Ok(&self.files[p].1)
    }
    fn write(&mut self, p: &str, b: &[u8], at: usize, truncate: bool) -> R<()> {
        let m = self.access(p, false, true, true)?;
        let n = at.checked_add(b.len()).ok_or("OverflowError")?;
        let other: usize = self
            .files
            .iter()
            .filter(|(k, _)| k.as_str() != p)
            .map(|(_, x)| x.1.len())
            .sum();
        limited(other.saturating_add(n), MAX)?;
        if !self.files.contains_key(p) {
            limited(self.files.len() + 1, 4096)?
        }
        let dst = &mut self.files.entry(p.into()).or_insert((m, Vec::new())).1;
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
    fn finish(mut self, result: R<i32>) -> Vec<u8> {
        let status = match result {
            Ok(n) => n,
            Err(e) => {
                if push(&mut self.err, format!("{e}\n").as_bytes()).is_err() {
                    self.err = b"MemoryError: stderr limit\n".to_vec()
                }
                1
            }
        };
        let writes = self
            .dirty
            .into_iter()
            .filter_map(|p| {
                self.files.remove(&p).map(|(mode, b)| {
                    (
                        p,
                        WireFile {
                            mode,
                            data_b64: B64.encode(b),
                        },
                    )
                })
            })
            .collect();
        serde_json::to_vec(&Response {
            v: 1,
            status,
            stdout_b64: B64.encode(self.out),
            stderr_b64: B64.encode(self.err),
            writes,
            mkdirs: self.new_dirs,
            removes: self.removed.into_iter().collect(),
        })
        .unwrap_or_default()
    }
}
/// Run one isolated process. No shared mutable interpreter state.
pub fn invoke(request: &[u8]) -> Option<Vec<u8>> {
    invoke_with_cancel(request, &|| false)
}
pub fn invoke_with_cancel(request: &[u8], cancelled: &dyn Fn() -> bool) -> Option<Vec<u8>> {
    let mut fs = Fs::default();
    let parsed = (request.len() <= MAX * 2)
        .then(|| serde_json::from_slice::<Request>(request).ok())
        .flatten();
    let Some(mut r) = parsed.filter(|r| !r.argv.is_empty() && r.argv.len() <= 1024) else {
        return Some(fs.finish(Err("invalid v1 request".into())));
    };
    let argv = core::mem::take(&mut r.argv);
    let cmd = argv[0].rsplit('/').next().unwrap_or_default();
    if !matches!(cmd, "python" | "python3" | "pip" | "pip3") {
        return None;
    }
    let result = fs
        .init(r)
        .and_then(|()| Vm::new(&mut fs, cancelled).main(&argv));
    let result = if result.as_ref().err().map(String::as_str) == Some("KeyboardInterrupt") {
        let _ = push(&mut fs.err, b"KeyboardInterrupt\n");
        Ok(130)
    } else {
        result
    };
    Some(fs.finish(result))
}
