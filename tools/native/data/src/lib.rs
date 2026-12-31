//! Native, workspace-scoped data commands. No process, host filesystem or shell.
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
pub use protocol::{File, NativeFile, NativeRequest, NativeResponse, Request, Response as Reply};
use wagent_native_protocol::{self as protocol, valid_path as canonical};

mod awk;
pub mod codec;
mod diff;
mod jq;
pub mod rdf;
mod search;
pub use search::{grep_stream, grep_stream_with_cancel};
pub mod sql;
mod stream;
pub use stream::{PageFilter, Stream};
mod text;
pub use text::Counts;
pub const LIMIT: usize = 1024 * 1024;
pub type Result<T> = core::result::Result<T, String>;

type Cancel<'a> = &'a dyn Fn() -> bool;

// One-shot signals must survive cleanup and error translation.
fn latched(cancel: Cancel<'_>) -> impl Fn() -> bool + '_ {
    let stopped = core::cell::Cell::new(false);
    move || {
        if !stopped.get() && cancel() {
            stopped.set(true);
        }
        stopped.get()
    }
}

fn check_cancel(cancel: Cancel) -> Result<()> {
    if cancel() {
        Err("cancelled".into())
    } else {
        Ok(())
    }
}

/// Count logical operations, e.g. records or comparisons, never input bytes.
struct Budget<'a> {
    cancel: Cancel<'a>,
    used: u8,
}
impl<'a> Budget<'a> {
    fn new(cancel: Cancel<'a>) -> Self {
        Self {
            cancel,
            used: u8::MAX,
        }
    }
    /// Entry or the input pull just polled. The next check is due after
    /// a batch, not on the first row following the same poll.
    fn after_poll(cancel: Cancel<'a>) -> Self {
        Self { cancel, used: 0 }
    }
    #[inline]
    fn tick(&mut self) -> Result<()> {
        self.used = self.used.wrapping_add(1);
        if self.used == 0 {
            check_cancel(self.cancel)?;
        }
        Ok(())
    }
}

fn valid_file_mode(mode: u16) -> bool {
    mode <= 0o777
}

fn parent(p: &str) -> &str {
    match p.rsplit_once('/') {
        Some((dir, _)) if !dir.is_empty() => dir,
        _ => "/",
    }
}
fn decode(s: &str) -> Result<Vec<u8>> {
    protocol::decode(s, LIMIT).map_err(|e| {
        if e == protocol::Error::Limit {
            "input limit".into()
        } else {
            "invalid base64".into()
        }
    })
}
fn extend(out: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
    if out.len().saturating_add(bytes.len()) > LIMIT {
        return Err("output limit".into());
    }
    out.extend_from_slice(bytes);
    Ok(())
}
// Stdin has no writable path. Preserve the resolved target only for
// operations that need mode or replacement semantics.
type Operand<'a> = (Cow<'a, [u8]>, Option<(String, u16)>);

struct Context<'a> {
    req: &'a NativeRequest,
    cancel: Cancel<'a>,
    stdin: Vec<u8>,
    out: Vec<u8>,
    errors: Vec<u8>,
    status: i32,
    writes: BTreeMap<String, NativeFile>,
    removes: BTreeSet<String>,
    written: usize,
}
impl<'a> Context<'a> {
    fn new(req: &'a NativeRequest, stdin: Vec<u8>, cancel: Cancel<'a>) -> Self {
        Self {
            req,
            stdin,
            cancel,
            out: vec![],
            errors: vec![],
            status: 0,
            writes: BTreeMap::new(),
            removes: BTreeSet::new(),
            written: 0,
        }
    }
    fn validate(&mut self) -> Result<()> {
        let r = self.req;
        if r.v != 1
            || !canonical(&r.cwd)
            || r.files.len() + r.dirs.len() > 4096
            || r.env.len() > 1024
            || r.env
                .iter()
                .any(|(k, v)| k.contains(['=', '\0']) || v.contains('\0'))
        {
            return Err("invalid request".into());
        }
        // Preserve the aggregate v1 padded-size budget even on the raw path.
        if self.stdin.len() > LIMIT {
            return Err("input limit".into());
        }
        let mut size = self.stdin.len().div_ceil(3) * 4;
        let mut budget = Budget::after_poll(self.cancel);
        for (p, f) in &r.files {
            budget.tick()?;
            if !canonical(p)
                || p == "/"
                || !valid_file_mode(f.mode)
                || r.dirs.contains_key(p)
                || p == &r.cwd
            {
                return Err("invalid file".into());
            }
            size = size.saturating_add(f.data.len().div_ceil(3) * 4);
            if size > LIMIT * 2 || f.data.len() > LIMIT {
                return Err("input limit".into());
            }
        }
        // Workspace directories may inherit setgid. The snapshot directory
        // tag (0o1000) is never part of the mode exposed to commands.
        if r.dirs.iter().any(|(p, m)| !canonical(p) || m & !0o2777 != 0) {
            return Err("invalid directory".into());
        }

        self.check(&r.cwd, 0o100)
    }
    fn check(&self, p: &str, mask: u16) -> Result<()> {
        if self.req.files.contains_key(p) || self.writes.contains_key(p) {
            return Err(format!("{p}: Not a directory"));
        }
        if self.req.dirs.get(p).copied().unwrap_or(0o755) & mask != mask {
            return Err(format!("{p}: Permission denied"));
        }
        Ok(())
    }
    fn path(&self, s: &str) -> Result<String> {
        if s.is_empty() || s.len() > 4096 || s.contains('\0') {
            return Err("invalid path".into());
        }
        let mut p = String::from("/");
        for part in (if s.starts_with('/') {
            ""
        } else {
            self.req.cwd.as_str()
        })
        .split('/')
        .chain(s.split('/'))
        {
            if part.is_empty() {
                continue;
            }
            self.check(&p, 0o100)?;
            match part {
                "." => (),
                ".." => p.truncate(parent(&p).len()),
                _ => {
                    if part.len() > 255 {
                        return Err("file name too long".into());
                    }
                    if p != "/" {
                        p.push('/')
                    }
                    p.push_str(part);
                }
            }
        }
        if !canonical(&p) {
            return Err("invalid path".into());
        }
        if p == "/" || self.req.dirs.contains_key(&p) || p == self.req.cwd {
            return Err(format!("{s}: Is a directory"));
        }
        if s.ends_with('/') {
            return Err(format!("{s}: Not a directory"));
        }
        Ok(p)
    }
    fn file(&self, p: &str) -> Option<&NativeFile> {
        if self.removes.contains(p) {
            None
        } else {
            self.writes.get(p).or_else(|| self.req.files.get(p))
        }
    }
    // Resolve the name once. A filter that replaces a file needs the same
    // path and mode after it finishes reading. Only a staged re-read needs
    // private bytes, since subsequent writes may replace the staged entry.
    fn open(&self, s: &str) -> Result<(Cow<'a, [u8]>, String, u16)> {
        check_cancel(self.cancel)?;
        let p = self.path(s)?;
        let missing = || format!("{s}: No such file or directory");
        if self.removes.contains(&p) {
            return Err(missing());
        }
        let checked = |mode: u16| {
            if mode & 0o400 == 0 {
                Err(format!("{s}: Permission denied"))
            } else {
                Ok(())
            }
        };
        if let Some(f) = self.writes.get(&p) {
            checked(f.mode)?;
            return Ok((Cow::Owned(f.data.clone()), p, f.mode));
        }
        let f = self.req.files.get(&p).ok_or_else(missing)?;
        checked(f.mode)?;
        Ok((Cow::Borrowed(&f.data), p, f.mode))
    }
    fn bytes(&self, s: &str) -> Result<Cow<'a, [u8]>> {
        self.open(s).map(|(data, _, _)| data)
    }
    fn operand(&mut self, s: &str) -> Result<Operand<'a>> {
        if s == "-" {
            check_cancel(self.cancel)?;
            Ok((Cow::Owned(core::mem::take(&mut self.stdin)), None))
        } else {
            self.open(s).map(|(data, p, mode)| (data, Some((p, mode))))
        }
    }
    fn input(&mut self, s: &str) -> Result<Cow<'a, [u8]>> {
        self.operand(s).map(|(data, _)| data)
    }
    fn write(&mut self, s: &str, bytes: Vec<u8>, mode: u16, replace: bool) -> Result<()> {
        self.write_at(s, self.path(s)?, bytes, mode, replace)
    }
    fn write_at(
        &mut self,
        s: &str,
        p: String,
        bytes: Vec<u8>,
        mode: u16,
        replace: bool,
    ) -> Result<()> {
        self.write_files([(s, p, NativeFile { mode, data: bytes })], replace)
    }
    // A replacement and its optional backup are one edit. Check both paths
    // and their combined charge before exposing either to later operands.
    fn write_files<const N: usize>(
        &mut self,
        mut files: [(&str, String, NativeFile); N],
        replace: bool,
    ) -> Result<()> {
        check_cancel(self.cancel)?;
        let mut written = self.written;
        for (name, path, file) in &mut files {
            let old = self.file(path);
            if replace || old.is_none() {
                self.check(parent(path), 0o300)?;
            }
            if let Some(old) = old {
                if old.mode & 0o200 == 0 {
                    return Err(format!("{name}: Permission denied"));
                }
                file.mode = old.mode;
            }
            written += file.data.len();
            if written > LIMIT {
                return Err("write limit".into());
            }
        }
        self.written = written;
        for (_, path, file) in files {
            self.removes.remove(&path);
            self.writes.insert(path, file);
        }
        Ok(())
    }
    fn emit(&mut self, b: &[u8]) -> Result<()> {
        extend(&mut self.out, b)
    }
    fn append(&mut self, data: Vec<u8>) -> Result<()> {
        if data.len() > LIMIT {
            return Err("output limit".into());
        }
        if self.out.is_empty() {
            self.out = data;
            Ok(())
        } else {
            self.emit(&data)
        }
    }
    fn error(&mut self, n: i32, s: &str) {
        self.status = n;
        let _ = extend(&mut self.errors, format!("{s}\n").as_bytes());
    }
    fn reply(self) -> NativeResponse {
        NativeResponse {
            v: 1,
            status: self.status,
            stdout: self.out,
            stderr: self.errors,
            writes: self.writes,
            mkdirs: BTreeMap::new(),
            removes: self.removes.into_iter().collect(),
        }
    }
}
fn operands(mut paths: Vec<&str>) -> Vec<&str> {
    if paths.is_empty() {
        paths.push("-")
    }
    paths
}

mod plan;
use plan::Source;
pub use plan::{Inputs, Prepared, owns, prepare};

fn valid_args<'a>(args: impl ExactSizeIterator<Item = &'a str>) -> bool {
    let mut used = 0;
    args.len() <= 1024
        && args.into_iter().all(|s| {
            used += s.len();
            used <= LIMIT && s.len() <= 65536 && !s.contains('\0')
        })
}
fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or("")
}
fn failure(status: i32, msg: &str) -> NativeResponse {
    NativeResponse {
        v: 1,
        status,
        stderr: format!("{msg}\n").into_bytes(),
        ..Default::default()
    }
}
/// All command effects stay private until the last successful checkpoint.
/// Latch transient interruption locally, including callbacks during VM unwind.
pub fn invoke_native(mut r: NativeRequest, ctx: protocol::Context<'_>) -> Option<NativeResponse> {
    let argv = core::mem::take(&mut r.argv);
    Some(prepare(&argv)?.invoke(r, ctx))
}

mod wire;
pub use wire::{execute, invoke, invoke_with_cancel};
use wire::{legacy, wire};
#[cfg(test)]
mod tests;
