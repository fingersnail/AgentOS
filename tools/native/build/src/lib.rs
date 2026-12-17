//! Native package adapter. No ambient filesystem, tool search or subprocesses.
#![no_std]
#![forbid(unsafe_code)]
#[macro_use]
extern crate alloc;
use alloc::{
    boxed::Box,
    collections::{BTreeMap as Map, BTreeSet as Set},
    string::{String, ToString},
    vec::Vec,
};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
mod proof;
type R<T> = Result<T, String>;
const LIMIT: usize = 1 << 20;
#[derive(Deserialize)]
struct Input {
    v: u16,
    argv: Vec<String>,
    cwd: String,
    env: Map<String, String>,
    stdin_b64: String,
    files: Map<String, File>,
    dirs: Map<String, u16>,
}
#[derive(Deserialize, Serialize)]
struct File {
    mode: u16,
    data_b64: String,
}
#[derive(Default, Serialize)]
struct Response {
    v: u8,
    status: i32,
    stdout_b64: String,
    stderr_b64: String,
    writes: Map<String, File>,
    mkdirs: Map<String, u16>,
    removes: Vec<String>,
}
struct Fs<'a> {
    cancelled: &'a dyn Fn() -> bool,
    cwd: String,
    env: Map<String, String>,
    dirs: Map<String, u16>,
    files: Map<String, (u16, Vec<u8>)>,
    stdin: Vec<u8>,
    out: Vec<u8>,
    changed: Set<String>,
    old: Set<String>,
    fuel: usize,
    used: usize,
}
fn parent(s: &str) -> &str {
    s.rsplit_once('/')
        .map(|(a, _)| a)
        .filter(|s| !s.is_empty())
        .unwrap_or("/")
}
fn base(s: &str) -> &str {
    s.rsplit('/').next().unwrap_or("")
}
fn check(ok: bool, msg: &str) -> R<()> {
    if ok { Ok(()) } else { Err(msg.into()) }
}
fn path(cwd: &str, s: &str) -> R<String> {
    check(
        !s.is_empty() && !s.contains('\0') && s.len() <= 4096,
        "bad path",
    )?;
    let mut p = if s.starts_with('/') || cwd == "/" {
        String::new()
    } else {
        cwd.into()
    };
    for c in s.split('/') {
        match c {
            "" | "." => continue,
            ".." => return Err("parent traversal".into()),
            _ => {
                check(c.len() <= 255, "name too long")?;
                p.push('/');
                p.push_str(c)
            }
        }
    }
    check(p.len() <= 4096, "path too long")?;
    if p.is_empty() {
        p.push('/')
    }
    Ok(p)
}
impl<'a> Fs<'a> {
    fn init(i: Input, cancelled: &'a dyn Fn() -> bool) -> R<Self> {
        check(
            i.v == 1
                && i.files.len() + i.dirs.len() <= 4096
                && i.argv.len() <= 1024
                && i.env.len() <= 1024,
            "invalid request",
        )?;
        for (p, m) in i
            .dirs
            .iter()
            .map(|(k, m)| (k, *m))
            .chain(i.files.iter().map(|(p, f)| (p, f.mode)))
        {
            check(path("/", p)? == *p && m <= 0o7777, "invalid metadata")?
        }
        let stdin = B64.decode(i.stdin_b64).map_err(|_| "bad stdin")?;
        let mut used = stdin.len();
        let mut files = Map::new();
        for (p, f) in i.files {
            check(
                !i.dirs.contains_key(&p) && p != "/",
                "file shadows directory",
            )?;
            let bytes = B64.decode(f.data_b64).map_err(|_| "bad file")?;
            used += bytes.len();
            files.insert(p, (f.mode, bytes));
        }
        check(used <= LIMIT, "input limit")?;
        let old = files.keys().cloned().collect();
        let fs = Self {
            cancelled,
            cwd: i.cwd,
            env: i.env,
            dirs: i.dirs,
            files,
            old,
            stdin,
            out: Vec::new(),
            changed: Set::new(),
            fuel: 200_000,
            used,
        };
        fs.dir(&fs.cwd, 0o100)?;
        Ok(fs)
    }
    fn dir(&self, p: &str, bits: u16) -> R<()> {
        let mut d = p;
        loop {
            let mode = if d == "/" {
                self.dirs.get(d).copied().unwrap_or(0o555)
            } else {
                *self
                    .dirs
                    .get(d)
                    .ok_or_else(|| format!("{d}: missing directory"))?
            };
            if mode & 0o100 == 0 || d == p && mode & bits != bits {
                return Err(format!("{d}: Permission denied"));
            }
            if d == "/" {
                return Ok(());
            }
            d = parent(d);
        }
    }
    fn path(&self, p: &str) -> R<String> {
        path(&self.cwd, p)
    }
    fn read(&self, p: &str) -> R<&[u8]> {
        let p = self.path(p)?;
        self.dir(parent(&p), 0o100)?;
        let (m, b) = self
            .files
            .get(&p)
            .ok_or_else(|| format!("{p}: No such file"))?;
        check(m & 0o400 != 0, "Permission denied")?;
        Ok(b)
    }
    fn text(&self, p: &str) -> R<&str> {
        core::str::from_utf8(self.read(p)?).map_err(|_| "invalid UTF-8 source".into())
    }
    fn write(&mut self, name: &str, bytes: Vec<u8>, mode: u16) -> R<()> {
        let p = self.path(name)?;
        check(p != "/" && !self.dirs.contains_key(&p), "is a directory")?;
        let mode = if let Some((m, old)) = self.files.get(&p) {
            self.dir(parent(&p), 0o100)?;
            check(m & 0o200 != 0, "Permission denied")?;
            self.used -= old.len();
            (*m & 0o777) | (mode & 0o111)
        } else {
            self.dir(parent(&p), 0o300)?;
            mode
        };
        self.used += bytes.len();
        check(
            self.used <= LIMIT && self.changed.len() < 1024,
            "write limit",
        )?;
        self.changed.insert(p.clone());
        self.files.insert(p, (mode, bytes));
        Ok(())
    }
    fn emit(&mut self, b: &[u8]) -> R<()> {
        check(self.out.len() + b.len() <= LIMIT, "stdout limit")?;
        self.out.extend(b);
        Ok(())
    }
    fn step(&mut self) -> R<()> {
        check(!(self.cancelled)(), "cancelled")?;
        self.fuel = self.fuel.checked_sub(1).ok_or("instruction limit")?;
        Ok(())
    }
}
fn error(code: i32, s: &str) -> Response {
    Response {
        v: 1,
        status: code,
        stderr_b64: B64.encode(format!("{s}\n")),
        ..Response::default()
    }
}
fn run(mut i: Input, cancelled: &dyn Fn() -> bool) -> Option<Response> {
    let args = core::mem::take(&mut i.argv);
    let Some(cmd) = args.first() else {
        return Some(error(2, "empty argv"));
    };
    let name = base(cmd);
    if !matches!(name, "coqc" | "coqchk") {
        return None;
    }
    let mut fs = match Fs::init(i, cancelled) {
        Ok(x) => x,
        Err(e) => return Some(error(2, &e)),
    };
    if cancelled() {
        return Some(error(130, "cancelled"));
    }
    let result = match name {
        "coqc" | "coqchk" => proof::run(&mut fs, name, &args[1..]),
        _ => return None,
    };
    if cancelled() {
        return Some(error(130, "cancelled"));
    }
    let mut resp = match result {
        Ok(()) => Response {
            v: 1,
            ..Response::default()
        },
        Err(e) => error(if name == "make" { 2 } else { 1 }, &format!("{name}: {e}")),
    };
    resp.stdout_b64 = B64.encode(fs.out);
    for p in fs.changed {
        if let Some((m, data)) = fs.files.get(&p) {
            resp.writes.insert(
                p,
                File {
                    mode: *m,
                    data_b64: B64.encode(data),
                },
            );
        } else if fs.old.contains(&p) {
            resp.removes.push(p)
        }
    }
    Some(resp)
}
pub fn invoke(request: &[u8]) -> Option<Vec<u8>> {
    invoke_with_cancel(request, &|| false)
}
pub fn invoke_with_cancel(request: &[u8], cancelled: &dyn Fn() -> bool) -> Option<Vec<u8>> {
    let r = if request.len() > 3 * LIMIT {
        error(2, "request too large")
    } else {
        match serde_json::from_slice(request) {
            Ok(i) => run(i, cancelled)?,
            Err(_) => error(2, "invalid build request"),
        }
    };
    Some(serde_json::to_vec(&r).expect("wire types"))
}
fn pack<T: Serialize>(magic: &[u8], value: &T) -> R<Vec<u8>> {
    let payload = serde_json::to_vec(value).map_err(|_| "object encoding")?;
    check(payload.len() < LIMIT, "object too large")?;
    let mut bytes = magic.to_vec();
    bytes.extend(Sha256::digest(&payload));
    bytes.extend(payload);
    Ok(bytes)
}
fn unpack<T: serde::de::DeserializeOwned>(magic: &[u8], data: &[u8]) -> R<T> {
    let tail = data.strip_prefix(magic).ok_or("wrong native object kind")?;
    let (hash, payload) = tail.split_at_checked(32).ok_or("truncated object")?;
    check(
        hash == &Sha256::digest(payload)[..],
        "corrupt native object",
    )?;
    serde_json::from_slice(payload).map_err(|_| "malformed object".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    fn request() -> Value {
        json!({"v":1,"argv":["coqc","n.v"],"cwd":"/work","dirs":{"/work":493},"files":{"/work/n.v":{"mode":420,"data_b64":B64.encode("Goal 9 = 9. reflexivity. Qed.")}},"env":{},"stdin_b64":""})
    }
    fn call(i: &Value) -> Value {
        serde_json::from_slice(&invoke(&serde_json::to_vec(i).unwrap()).unwrap()).unwrap()
    }
    #[test]
    fn proof_permissions() {
        let mut i = request();
        assert_eq!(call(&i)["writes"]["/work/n.vo"]["mode"], 420);
        i["dirs"]["/work"] = json!(365);
        assert_eq!(call(&i)["status"], 1);
        i = request();
        i["files"]["/work/n.v"]["mode"] = json!(0);
        assert_eq!(call(&i)["status"], 1);
        i = request();
        i["argv"][1] = json!("../n.v");
        assert_eq!(call(&i)["status"], 1);
        assert!(
            invoke_with_cancel(&serde_json::to_vec(&request()).unwrap(), &|| true)
                .is_some_and(|b| serde_json::from_slice::<Value>(&b).unwrap()["status"] == 130)
        )
    }
}
