//! Native, workspace-scoped data commands. No process, host filesystem or shell.
#![no_std]
#![forbid(unsafe_code)]
#[macro_use]
extern crate alloc;
use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::{String, ToString},
    vec::Vec,
};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use serde::{Deserialize, Serialize};

mod awk;
pub mod codec;
mod diff;
mod jq;
pub mod rdf;
mod search;
pub use search::grep_stream;
pub mod sql;
mod text;
pub use text::Counts;
pub const LIMIT: usize = 1024 * 1024;
pub type Result<T> = core::result::Result<T, String>;

#[derive(Deserialize, Serialize, Default, Clone)]
#[serde(deny_unknown_fields)]
pub struct File {
    pub mode: u16,
    pub data_b64: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub v: u8,
    pub argv: Vec<String>,
    pub cwd: String,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub stdin_b64: String,
    #[serde(default)]
    pub files: BTreeMap<String, File>,
    #[serde(default)]
    pub dirs: BTreeMap<String, u16>,
}
#[derive(Serialize, Deserialize)]
pub struct Reply {
    pub v: u8,
    pub status: i32,
    pub stdout_b64: String,
    pub stderr_b64: String,
    pub writes: BTreeMap<String, File>,
    pub mkdirs: BTreeMap<String, u16>,
    pub removes: Vec<String>,
}

fn parent(p: &str) -> &str {
    match p.rsplit_once('/') {
        Some((dir, _)) if !dir.is_empty() => dir,
        _ => "/",
    }
}
fn canonical(p: &str) -> bool {
    p.len() <= 4096
        && !p.contains('\0')
        && (p == "/"
            || (p.starts_with('/')
                && p[1..]
                    .split('/')
                    .all(|s| !matches!(s, "" | "." | "..") && s.len() <= 255)))
}
fn decode(s: &str) -> Result<Vec<u8>> {
    if s.len() > 2 * LIMIT {
        return Err("input limit".into());
    }
    let b = B64.decode(s).map_err(|_| "invalid base64")?;
    if b.len() > LIMIT {
        return Err("input limit".into());
    }
    Ok(b)
}
fn extend(out: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
    if out.len().saturating_add(bytes.len()) > LIMIT {
        return Err("output limit".into());
    }
    out.extend_from_slice(bytes);
    Ok(())
}
struct Context<'a> {
    req: &'a Request,
    stdin: Vec<u8>,
    out: Vec<u8>,
    errors: Vec<u8>,
    status: i32,
    writes: BTreeMap<String, File>,
    removes: BTreeSet<String>,
    written: usize,
}
impl<'a> Context<'a> {
    fn new(req: &'a Request) -> Self {
        Self {
            req,
            stdin: vec![],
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
        let mut size = r.stdin_b64.len();
        for (p, f) in &r.files {
            if !canonical(p) || p == "/" || f.mode > 0o7777 || r.dirs.contains_key(p) || p == &r.cwd
            {
                return Err("invalid file".into());
            }
            size = size.saturating_add(f.data_b64.len());
            if size > LIMIT * 2 {
                return Err("input limit".into());
            }
        }
        if r.dirs.iter().any(|(p, m)| !canonical(p) || *m > 0o7777) {
            return Err("invalid directory".into());
        }
        self.stdin = decode(&r.stdin_b64)?;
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
    fn file(&self, p: &str) -> Option<&File> {
        if self.removes.contains(p) {
            None
        } else {
            self.writes.get(p).or_else(|| self.req.files.get(p))
        }
    }
    fn read(&self, s: &str) -> Result<Vec<u8>> {
        let p = self.path(s)?;
        let f = self
            .file(&p)
            .ok_or_else(|| format!("{s}: No such file or directory"))?;
        if f.mode & 0o400 == 0 {
            return Err(format!("{s}: Permission denied"));
        }
        decode(&f.data_b64)
    }
    fn input(&mut self, s: &str) -> Result<Vec<u8>> {
        if s == "-" {
            Ok(core::mem::take(&mut self.stdin))
        } else {
            self.read(s)
        }
    }
    fn write(&mut self, s: &str, bytes: &[u8], mode: u16, replace: bool) -> Result<()> {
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
        self.writes.insert(
            p,
            File {
                mode,
                data_b64: B64.encode(bytes),
            },
        );
        Ok(())
    }
    fn emit(&mut self, b: &[u8]) -> Result<()> {
        extend(&mut self.out, b)
    }
    fn error(&mut self, n: i32, s: &str) {
        self.status = n;
        let _ = extend(&mut self.errors, format!("{s}\n").as_bytes());
    }
    fn reply(self) -> Reply {
        Reply {
            v: 1,
            status: self.status,
            stdout_b64: B64.encode(self.out),
            stderr_b64: B64.encode(self.errors),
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
pub fn owns(cmd: &str) -> bool {
    matches!(
        cmd,
        "base64"
            | "gzip"
            | "gunzip"
            | "zcat"
            | "csvcut"
            | "csvjson"
            | "awk"
            | "diff"
            | "sparql"
            | "sqlite3"
            | "jq"
            | "grep"
            | "fgrep"
            | "egrep"
            | "rg"
            | "sed"
            | "head"
            | "tail"
            | "wc"
            | "sort"
            | "uniq"
            | "cut"
            | "tr"
    )
}
/// Run one command in the caller's sparse file view. The caller applies returned deltas.
pub fn execute(r: &Request) -> Option<Reply> {
    let mut c = Context::new(r);
    let cmd = r
        .argv
        .first()
        .map(|n| n.rsplit('/').next().unwrap_or(""))
        .unwrap_or("");
    if !cmd.is_empty() && !owns(cmd) {
        return None;
    }
    let result = c.validate().and_then(|_| {
        let args: Vec<_> = r.argv[1..].iter().map(String::as_str).collect();
        match cmd {
            "base64" | "gzip" | "gunzip" | "zcat" | "csvcut" | "csvjson" => {
                codec::run(&mut c, cmd, &args)
            }
            "awk" => awk::run(&mut c, &args),
            "diff" => diff::run(&mut c, &args),
            "sparql" => rdf::run(&mut c, &args),
            "sqlite3" => sql::run(&mut c, &args),
            "jq" => jq::run(&mut c, &args),
            "grep" | "fgrep" | "egrep" | "rg" => search::grep(&mut c, cmd, &args),
            "sed" => search::sed(&mut c, &args),
            "" => Err("empty command".into()),
            _ => text::run(&mut c, cmd, &args),
        }
    });
    if let Err(e) = result {
        c.error(
            if matches!(
                cmd,
                "grep" | "egrep" | "fgrep" | "rg" | "sed" | "awk" | "diff"
            ) {
                2
            } else {
                1
            },
            &format!("{cmd}: {e}"),
        )
    }
    Some(c.reply())
}
/// v1 byte entry. Only unknown command names return None.
pub fn invoke(request: &[u8]) -> Option<Vec<u8>> {
    let reply = match (request.len() <= 3 * LIMIT)
        .then(|| serde_json::from_slice::<Request>(request).ok())
        .flatten()
    {
        Some(r) => execute(&r)?,
        None => Reply {
            v: 1,
            status: 2,
            stdout_b64: String::new(),
            stderr_b64: B64.encode(b"invalid request\n"),
            writes: BTreeMap::new(),
            mkdirs: BTreeMap::new(),
            removes: vec![],
        },
    };
    serde_json::to_vec(&reply).ok()
}

#[cfg(test)]
mod tests;
