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
use wagent_native_protocol::{
    self as protocol, Context, File, NativeFile, NativeRequest, NativeResponse, Response, VERSION,
};
mod fortran;
mod make;
mod proof;
mod vim;
type R<T> = Result<T, String>;
const LIMIT: usize = 1 << 20;
// The legacy build entry requires all seven fields, ignores extensions and
// accepts a u16 version for a separate "invalid request" diagnostic.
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
fn metadata(p: &str, m: u16) -> R<()> {
    if !protocol::valid_path(p) {
        path("/", p)?; // preserve the more specific traversal/length errors
        return Err("invalid metadata".into());
    }
    check(protocol::valid_mode(m), "invalid metadata")
}
fn shape(version: u16, files: usize, dirs: usize, env: usize) -> R<()> {
    check(
        version == VERSION as u16 && files + dirs <= 4096 && env <= 1024,
        "invalid request",
    )
}
fn distinct(dirs: &Map<String, u16>, p: &str) -> R<()> {
    check(!dirs.contains_key(p) && p != "/", "file shadows directory")
}
fn bytes(s: &str, remaining: usize, msg: &str) -> R<Vec<u8>> {
    protocol::decode(s, remaining).map_err(|e| {
        if e == protocol::Error::Limit {
            "input limit"
        } else {
            msg
        }
        .into()
    })
}
impl Input {
    fn decode(self) -> R<(NativeRequest, usize)> {
        shape(self.v, self.files.len(), self.dirs.len(), self.env.len())?;
        for (p, m) in &self.dirs {
            metadata(p, *m)?
        }
        for (p, f) in &self.files {
            metadata(p, f.mode)?
        }
        let stdin = bytes(&self.stdin_b64, LIMIT, "bad stdin")?;
        let mut used = stdin.len();
        let mut files = Map::new();
        for (p, f) in self.files {
            distinct(&self.dirs, &p)?;
            let data = bytes(&f.data_b64, LIMIT - used, "bad file")?;
            used += data.len();
            files.insert(p, NativeFile { mode: f.mode, data });
        }
        let i = NativeRequest {
            v: VERSION,
            argv: self.argv,
            cwd: self.cwd,
            env: self.env,
            stdin,
            files,
            dirs: self.dirs,
        };
        i.dir(&i.cwd, 0o100)?;
        Ok((i, used))
    }
}

fn validate(i: &NativeRequest) -> R<usize> {
    shape(i.v.into(), i.files.len(), i.dirs.len(), i.env.len())?;
    check(i.argv.len() <= 1024, "invalid request")?;
    for (p, m) in &i.dirs {
        metadata(p, *m)?
    }
    let mut used = i.stdin.len();
    check(used <= LIMIT, "input limit")?;
    for (p, f) in &i.files {
        metadata(p, f.mode)?;
        distinct(&i.dirs, p)?;
        check(f.data.len() <= LIMIT - used, "input limit")?;
        used += f.data.len();
    }
    i.dir(&i.cwd, 0o100)?;
    Ok(used)
}

struct Fs<'a> {
    cancelled: &'a dyn Fn() -> bool,
    request: NativeRequest,
    out: Vec<u8>,
    // Remember existence just before the first change, even across rm/write/rm.
    changed: Map<String, bool>,
    fuel: usize,
    used: usize,
}
impl core::ops::Deref for Fs<'_> {
    type Target = NativeRequest;
    fn deref(&self) -> &Self::Target {
        &self.request
    }
}
impl core::ops::DerefMut for Fs<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.request
    }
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
trait Source {
    fn dir(&self, p: &str, bits: u16) -> R<()>;
    fn path(&self, p: &str) -> R<String>;
    fn read(&self, p: &str) -> R<&[u8]>;
    fn text(&self, p: &str) -> R<&str>;
}
impl Source for NativeRequest {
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
        let f = self
            .files
            .get(&p)
            .ok_or_else(|| format!("{p}: No such file"))?;
        check(f.mode & 0o400 != 0, "Permission denied")?;
        Ok(&f.data)
    }
    fn text(&self, p: &str) -> R<&str> {
        core::str::from_utf8(self.read(p)?).map_err(|_| "invalid UTF-8 source".into())
    }
}
impl<'a> Fs<'a> {
    fn new(request: NativeRequest, used: usize, cancelled: &'a dyn Fn() -> bool) -> Self {
        Self {
            request,
            used,
            cancelled,
            out: Vec::new(),
            changed: Map::new(),
            fuel: 200_000,
        }
    }
    #[cfg(test)]
    fn init(i: Input, cancelled: &'a dyn Fn() -> bool) -> R<Self> {
        let (request, used) = i.decode()?;
        Ok(Self::new(request, used, cancelled))
    }
    fn write(&mut self, name: &str, bytes: Vec<u8>, mode: u16) -> R<()> {
        let p = self.path(name)?;
        check(p != "/" && !self.dirs.contains_key(&p), "is a directory")?;
        let (mode, old) = if let Some(f) = self.files.get(&p) {
            self.dir(parent(&p), 0o100)?;
            check(f.mode & 0o200 != 0, "Permission denied")?;
            ((f.mode & 0o777) | (mode & 0o111), Some(f.data.len()))
        } else {
            self.dir(parent(&p), 0o300)?;
            (mode, None)
        };
        let used = self.used - old.unwrap_or(0) + bytes.len();
        check(used <= LIMIT && self.changed.len() < 1024, "write limit")?;
        self.used = used;
        self.changed.entry(p.clone()).or_insert(old.is_some());
        self.files.insert(p, NativeFile { mode, data: bytes });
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
fn error(status: i32, s: &str) -> NativeResponse {
    NativeResponse {
        v: VERSION,
        status,
        stderr: format!("{s}\n").into_bytes(),
        ..Default::default()
    }
}
fn candidate(args: &[String]) -> bool {
    args.first()
        .is_none_or(|cmd| owns(cmd) || cmd.contains('/'))
}
/// Recipe dispatches are observed during execution, after dependency selection
/// and variable expansion. Never expose command arguments or workspace names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecipeEvent {
    Enter(&'static str),
    Return(i32),
}

pub fn invoke_native(i: NativeRequest, ctx: Context<'_>) -> Option<NativeResponse> {
    invoke_native_with_audit(i, ctx, &mut |_| {})
}

/// Observe make's synchronous child calls in execution order. The parent
/// status and the workspace response retain the ordinary invoke_native ABI.
pub fn invoke_native_with_audit(
    i: NativeRequest,
    ctx: Context<'_>,
    audit: &mut dyn FnMut(RecipeEvent),
) -> Option<NativeResponse> {
    if !candidate(&i.argv) {
        return None;
    }
    if i.argv.is_empty() {
        return Some(error(2, "empty argv"));
    }
    match validate(&i) {
        Ok(used) => run(i, used, ctx.cancelled, audit),
        Err(e) => Some(error(2, &e)),
    }
}
fn run(
    mut i: NativeRequest,
    used: usize,
    cancelled: &dyn Fn() -> bool,
    audit: &mut dyn FnMut(RecipeEvent),
) -> Option<NativeResponse> {
    let args = core::mem::take(&mut i.argv);
    let cmd = &args[0];
    let name = base(cmd);
    let mut fs = Fs::new(i, used, cancelled);
    if cancelled() {
        return Some(error(130, "cancelled"));
    }
    let result = match name {
        "coqc" | "coqchk" => proof::run(&mut fs, name, &args[1..]),
        "vim" | "nvim" => vim::run(&mut fs, name, &args[1..]),
        "make" => make::run(&mut fs, &args[1..], audit),
        "gfortran" => fortran::compile(&mut fs, &args[1..]),
        _ => {
            let key = fs.path(cmd).ok()?;
            if !is_executable(&fs.files.get(&key)?.data) {
                return None;
            }
            fortran::execute(&mut fs, cmd)
        }
    };
    if cancelled() {
        return Some(error(130, "cancelled"));
    }
    let mut resp = match result {
        Ok(()) => NativeResponse {
            v: VERSION,
            ..Default::default()
        },
        Err(e) => error(if name == "make" { 2 } else { 1 }, &format!("{name}: {e}")),
    };
    resp.stdout = fs.out;
    for (p, existed) in fs.changed {
        if let Some(f) = fs.request.files.remove(&p) {
            resp.writes.insert(p, f);
        } else if existed {
            resp.removes.push(p)
        }
    }
    Some(resp)
}
fn wire(r: NativeResponse) -> Vec<u8> {
    // stdout and the aggregate writes are bounded by emit/write. Error strings
    // can also contain an operand from the larger wire envelope.
    let response = Response {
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
    serde_json::to_vec(&response).expect("wire types")
}
pub fn invoke(request: &[u8]) -> Option<Vec<u8>> {
    invoke_with_cancel(request, &|| false)
}
pub fn invoke_with_cancel(request: &[u8], cancelled: &dyn Fn() -> bool) -> Option<Vec<u8>> {
    let r = if request.len() > 3 * LIMIT {
        error(2, "request too large")
    } else {
        match serde_json::from_slice::<Input>(request) {
            Err(_) => error(2, "invalid build request"),
            Ok(i) if !candidate(&i.argv) => return None,
            Ok(i) if i.argv.is_empty() => error(2, "empty argv"),
            Ok(i) => match i.decode() {
                Ok((request, used)) => run(request, used, cancelled, &mut |_| {})?,
                Err(e) => error(2, &e),
            },
        }
    };
    Some(wire(r))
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

/// Native command ownership. A workspace executable is selected separately by
/// its type header, never by the filename of an application.
pub fn owns(name: &str) -> bool {
    matches!(
        name,
        "coqc" | "coqchk" | "gfortran" | "make" | "vim" | "nvim"
    )
}
pub fn is_executable(data: &[u8]) -> bool {
    data.starts_with(fortran::EXE)
}
/// Additional paths for a sparse workspace. Repeat with newly available files
/// until stable. Only *.mod in a clean recipe requires a directory filter.
pub fn inputs(request: &[u8]) -> Vec<String> {
    if request.len() > 3 * LIMIT {
        return Vec::new();
    }
    let Ok(i) = serde_json::from_slice::<Input>(request) else {
        return Vec::new();
    };
    let Ok((i, _)) = i.decode() else {
        return Vec::new();
    };
    discover(&i)
}
/// Borrow the sparse request in place. No wire conversion or execution state.
pub fn inputs_native(i: &NativeRequest) -> Vec<String> {
    if validate(i).is_err() {
        return Vec::new();
    }
    discover(i)
}
fn discover(fs: &NativeRequest) -> Vec<String> {
    let Some((cmd, a)) = fs.argv.split_first() else {
        return Vec::new();
    };
    let mut paths = Set::new();
    let mut search = Set::new();
    match base(cmd) {
        "vim" | "nvim" => vim::inputs(fs, a, &mut paths),
        "make" => {
            let _ = make::inputs(fs, a, &mut paths, &mut search);
        }
        "gfortran" => compiler_inputs(fs, a, &mut paths, &mut search),
        _ if cmd.contains('/') => {
            if let Ok(p) = fs.path(cmd) {
                paths.insert(p);
            }
        }
        _ => {}
    }
    if !matches!(base(cmd), "gfortran" | "make") {
        return missing(fs, paths);
    }
    let mut modules = Set::new();
    'sources: for p in &paths {
        if p.as_bytes()
            .last_chunk::<4>()
            .is_some_and(|s| s.eq_ignore_ascii_case(b".f90"))
            && let Ok(src) = fs.text(p)
        {
            for line in src.lines() {
                let mut words = line.split_whitespace();
                if words.next().is_some_and(|s| s.eq_ignore_ascii_case("use"))
                    && let Some(n) = words.next()
                    && n.len() <= 255
                {
                    let name = format!("{}.mod", n.to_ascii_lowercase());
                    if let Ok(p) = fs.path(&name)
                        && !fs.files.contains_key(&p)
                    {
                        modules.insert(p);
                        for d in &search {
                            if let Ok(p) = fs.path(&format!("{d}/{name}")) {
                                modules.insert(p);
                            }
                            if modules.len() >= 1024 {
                                break 'sources;
                            }
                        }
                    }
                    if modules.len() >= 1024 {
                        break 'sources;
                    }
                }
            }
        }
    }
    paths.append(&mut modules);
    missing(fs, paths)
}
fn compiler_inputs(
    fs: &NativeRequest,
    args: &[String],
    paths: &mut Set<String>,
    search: &mut Set<String>,
) {
    let mut iter = args.iter();
    while let Some(s) = iter.next() {
        match s.as_str() {
            "-I" => {
                if let Some(d) = iter.next() {
                    search.insert(d.clone());
                }
            }
            x if x.starts_with("-I") => {
                search.insert(x[2..].into());
            }
            x if !x.starts_with('-') => {
                if let Ok(p) = fs.path(x) {
                    paths.insert(p);
                }
            }
            _ => {}
        }
    }
}
fn missing(fs: &NativeRequest, paths: Set<String>) -> Vec<String> {
    paths
        .into_iter()
        .filter(|p| !fs.files.contains_key(p))
        .take(1024)
        .collect()
}

#[cfg(test)]
mod chain {
    use super::*;
    use serde_json::{Value, json};
    fn req(files: &[(&str, &str)]) -> Input {
        let mut map = Map::new();
        for (k, v) in files {
            map.insert(
                format!("/w/{k}"),
                File {
                    mode: 0o644,
                    data_b64: B64.encode(v),
                },
            );
        }
        Input {
            v: 1,
            cwd: "/w".into(),
            env: Map::new(),
            argv: vec![],
            dirs: Map::from([("/w".into(), 0o755)]),
            files: map,
            stdin_b64: String::new(),
        }
    }
    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }
    const RULES: &str = "FC=gfortran\napp: maths.o driver.o\n\t$(FC) -o $@ $^\nmaths.o: maths.f90\n\t$(FC) -c $<\ndriver.o: driver.f90 maths.o\n\t$(FC) -c $<\nclean:\n\trm -f app *.mod *.o";
    const MODULE: &str = "module arithmetic\ncontains\nsubroutine change(x)\ninteger, intent(inout) :: x\nx=x*3\nend subroutine\nend module";
    const MAIN: &str = "program entry\nuse arithmetic\ninteger z\nread(*,*) z\ncall change(z)\nprint '(I0)',z\nend program";
    #[test]
    fn changed_module() {
        let mut fs = Fs::init(
            req(&[
                ("Makefile", RULES),
                ("maths.f90", MODULE),
                ("driver.f90", MAIN),
            ]),
            &|| false,
        )
        .unwrap();
        for (factor, n, y) in [(3, 11, 33), (7, -8, -56)] {
            fs.write(
                "maths.f90",
                MODULE.replace("*3", &format!("*{factor}")).into_bytes(),
                0o644,
            )
            .unwrap();
            make::run(&mut fs, &[], &mut |_| {}).unwrap();
            fs.stdin = n.to_string().into_bytes();
            fs.out.clear();
            fortran::execute(&mut fs, "./app").unwrap();
            assert_eq!(fs.out, format!("{y}\n").as_bytes());
        }
        fs.files.get_mut("/w/app").unwrap().data[32] ^= 8;
        assert!(fortran::execute(&mut fs, "./app").is_err());
        make::run(&mut fs, &args("clean"), &mut |_| {}).unwrap();
        assert_eq!(fs.files.len(), 3)
    }
    #[test]
    fn invalid_build() {
        for m in [
            "x: missing\n\techo bad",
            "x: y\ny: x",
            "x:\n\tfalse",
            "x:\n\tgfortran -fast f.f90",
            "T=$(T)\nx:\n\techo $(T)",
        ] {
            let mut fs = Fs::init(req(&[("makefile", m)]), &|| false).unwrap();
            assert!(make::run(&mut fs, &[], &mut |_| {}).is_err());
        }
        let mut fs = Fs::init(req(&[("x.f90", MAIN), ("a.f90", MODULE)]), &|| false).unwrap();
        assert!(fortran::compile(&mut fs, &args("-c x.f90")).is_err());
        fortran::compile(&mut fs, &args("-c a.f90")).unwrap();
        fortran::compile(&mut fs, &args("-c x.f90")).unwrap();
        assert!(fortran::compile(&mut fs, &args("-o app x.o")).is_err());
        assert!(fortran::compile(&mut fs, &args("-o app a.o a.o x.o")).is_err());
        assert!(fortran::compile(&mut fs, &args("-o x.f90 x.f90")).is_err());
        assert_eq!(fs.text("x.f90").unwrap(), MAIN);
    }
    #[test]
    fn reduction() {
        let src = "program s\ninteger x,i\nx=17\n!$omp parallel do reduction(+:x) schedule(static)\ndo i=4,19,3\nx=x+i\nend do\n!$omp end parallel do\nprint '(I0)',x\nend";
        let mut fs = Fs::init(req(&[("src.f90", src)]), &|| false).unwrap();
        fs.env.insert("OMP_NUM_THREADS".into(), "4".into());
        fortran::compile(&mut fs, &args("-fopenmp -O2 src.f90")).unwrap();
        fortran::execute(&mut fs, "./a.out").unwrap();
        assert_eq!(fs.out, b"86\n");
        fs.files.get_mut("/w/a.out").unwrap().mode = 0o644;
        assert!(fortran::execute(&mut fs, "./a.out").is_err())
    }
    #[test]
    fn sparse() {
        let r: Value = json!({"v":1,"argv":["make"],"cwd":"/work","dirs":{"/work":493},"files":{"/work/Makefile":{"mode":420,"data_b64":B64.encode(RULES)}},"env":{},"stdin_b64":""});
        let discovered = inputs(&serde_json::to_vec(&r).unwrap());
        assert!(
            discovered.contains(&"/work/maths.f90".into())
                && discovered.contains(&"/work/driver.f90".into())
        );
    }
}
