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
use wagent_native_protocol::{self as protocol, valid_mode, valid_path as canonical};

mod awk;
pub mod codec;
mod diff;
mod jq;
pub mod rdf;
mod search;
pub use search::{grep_stream, grep_stream_with_cancel};
pub mod sql;
mod text;
pub use text::Counts;
pub const LIMIT: usize = 1024 * 1024;
pub type Result<T> = core::result::Result<T, String>;

type Cancel<'a> = &'a dyn Fn() -> bool;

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
    left: u8,
}
impl<'a> Budget<'a> {
    fn new(cancel: Cancel<'a>) -> Self {
        Self { cancel, left: 0 }
    }
    #[inline]
    fn tick(&mut self) -> Result<()> {
        if self.left == 0 {
            check_cancel(self.cancel)?;
        }
        self.left = self.left.wrapping_sub(1);
        Ok(())
    }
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
            || r.argv.is_empty()
            || r.argv.len() > 1024
            || r.argv.iter().any(|s| s.contains('\0') || s.len() > 65536)
            || r.argv.iter().map(String::len).sum::<usize>() > LIMIT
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
        let mut budget = Budget::new(self.cancel);
        for (p, f) in &r.files {
            budget.tick()?;
            if !canonical(p)
                || p == "/"
                || !valid_mode(f.mode)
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
        if r.dirs.iter().any(|(p, m)| !canonical(p) || !valid_mode(*m)) {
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
    fn read(&self, s: &str) -> Result<Vec<u8>> {
        Ok(self.bytes(s)?.into_owned())
    }
    // Borrow the caller's immutable bytes across output operations. Only a
    // re-read of a staged file needs a private copy since writes can replace it.
    fn bytes(&self, s: &str) -> Result<Cow<'a, [u8]>> {
        check_cancel(self.cancel)?;
        let p = self.path(s)?;
        let src = self.req.files.get(&p);
        let f = self
            .writes
            .get(&p)
            .or(src)
            .filter(|_| !self.removes.contains(&p))
            .ok_or_else(|| format!("{s}: No such file or directory"))?;
        if f.mode & 0o400 == 0 {
            return Err(format!("{s}: Permission denied"));
        }
        match src {
            Some(src) if !self.writes.contains_key(&p) => Ok(Cow::Borrowed(&src.data)),
            _ => Ok(Cow::Owned(f.data.clone())),
        }
    }
    fn input(&mut self, s: &str) -> Result<Cow<'a, [u8]>> {
        if s == "-" {
            check_cancel(self.cancel)?;
            Ok(Cow::Owned(core::mem::take(&mut self.stdin)))
        } else {
            self.bytes(s)
        }
    }
    fn write(&mut self, s: &str, bytes: Vec<u8>, mode: u16, replace: bool) -> Result<()> {
        check_cancel(self.cancel)?;
        let p = self.path(s)?;
        let old = self.file(&p);
        if replace || old.is_none() {
            self.check(parent(&p), 0o300)?
        }
        if let Some(f) = old
            && f.mode & 0o200 == 0
        {
            return Err(format!("{s}: Permission denied"));
        }
        let mode = old.map_or(mode, |f| f.mode) & 0o777;
        self.written += bytes.len();
        if self.written > LIMIT {
            return Err("write limit".into());
        }
        self.removes.remove(&p);
        self.writes.insert(p, NativeFile { mode, data: bytes });
        Ok(())
    }
    fn emit(&mut self, b: &[u8]) -> Result<()> {
        extend(&mut self.out, b)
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

#[derive(Clone, Copy)]
enum Tool {
    Codec,
    Awk,
    Diff,
    Sparql,
    Sql,
    Jq,
    Grep,
    Sed,
    Text,
}
fn tool(cmd: &str) -> Option<Tool> {
    Some(match cmd {
        "base64" | "gzip" | "gunzip" | "zcat" | "csvcut" | "csvjson" => Tool::Codec,
        "awk" => Tool::Awk,
        "diff" => Tool::Diff,
        "sparql" => Tool::Sparql,
        "sqlite3" => Tool::Sql,
        "jq" => Tool::Jq,
        "grep" | "fgrep" | "egrep" | "rg" => Tool::Grep,
        "sed" => Tool::Sed,
        "head" | "tail" | "wc" | "sort" | "uniq" | "cut" | "tr" => Tool::Text,
        _ => return None,
    })
}
fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or("")
}
pub fn owns(cmd: &str) -> bool {
    tool(basename(cmd)).is_some()
}

impl Tool {
    fn error_status(self) -> i32 {
        if matches!(self, Tool::Grep | Tool::Sed | Tool::Awk | Tool::Diff) {
            2
        } else {
            1
        }
    }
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
    let cmd = basename(r.argv.first().map_or("", String::as_str));
    if cmd.is_empty() {
        return Some(failure(
            1,
            if r.argv.is_empty() {
                ": invalid request"
            } else {
                ": empty command"
            },
        ));
    }
    let tool = tool(cmd)?;
    let stopped = core::cell::Cell::new(false);
    let cancel = || {
        if !stopped.get() && (ctx.cancelled)() {
            stopped.set(true);
        }
        stopped.get()
    };
    let stdin = core::mem::take(&mut r.stdin);
    let mut c = Context::new(&r, stdin, &cancel);
    let result = check_cancel(&cancel)
        .and_then(|_| c.validate())
        .and_then(|_| {
            if ctx.snapshot.is_some() && !matches!(tool, Tool::Sql) {
                return Err("invalid database snapshot".into());
            }
            let args: Vec<_> = r.argv[1..].iter().map(String::as_str).collect();
            match tool {
                Tool::Codec => codec::run(&mut c, cmd, &args),
                Tool::Awk => awk::run(&mut c, &args),
                Tool::Diff => diff::run(&mut c, &args),
                Tool::Sparql => rdf::run(&mut c, &args),
                Tool::Sql => sql::run(&mut c, &args, ctx.snapshot),
                Tool::Jq => jq::run(&mut c, &args),
                Tool::Grep => search::grep(&mut c, cmd, &args),
                Tool::Sed => search::sed(&mut c, &args),
                Tool::Text => text::run(&mut c, cmd, &args),
            }
        });
    if cancel() {
        return Some(failure(130, "cancelled"));
    }
    if let Err(e) = result {
        c.error(tool.error_status(), &format!("{cmd}: {e}"))
    }
    Some(c.reply())
}

mod wire;
pub use wire::{execute, invoke, invoke_with_cancel};
use wire::{legacy, wire};
#[cfg(test)]
mod tests;
