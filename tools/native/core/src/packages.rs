//! Bridge for optional no_std command packages. Forward only named files and
//! their parent metadata. The original Workspace remains the authority for
//! every change. A package error never selects another implementation.
use super::*;
use alloc::collections::BTreeSet;
use alloc::rc::Rc;
mod operands;
mod pages;
type Package = fn(&[u8], &dyn Fn() -> bool) -> Option<Vec<u8>>;

struct Database {
    path: String,
    mode: u16,
    pages: Rc<dyn Pages>,
}
fn execute_data(req: Request, db: Option<Database>) -> Result<Response> {
    use wagent_native_data as data;
    // Move the sparse side files into the typed request. In particular
    // there is no wire encoding or second buffer for the database.
    let req = data::Request {
        v: req.v,
        argv: req.argv,
        cwd: req.cwd,
        env: req.env,
        stdin_b64: req.stdin_b64,
        dirs: req.dirs,
        files: req
            .files
            .into_iter()
            .map(|(name, f)| {
                (
                    name,
                    data::File {
                        mode: f.mode,
                        data_b64: f.data_b64,
                    },
                )
            })
            .collect(),
    };
    // The native SQL port accounts for recursion within each parser and
    // generator. Independent workers do not contend on a global engine lock.
    let reply = match db {
        Some(d) => data::sql::execute_snapshot(&req, &d.path, d.mode, d.pages),
        None => data::execute(&req).ok_or("data command unavailable")?,
    };
    Ok(Response {
        v: reply.v,
        status: reply.status,
        stdout_b64: reply.stdout_b64,
        stderr_b64: reply.stderr_b64,
        mkdirs: reply.mkdirs,
        removes: reply.removes,
        writes: reply
            .writes
            .into_iter()
            .map(|(name, f)| {
                (
                    name,
                    File {
                        mode: f.mode,
                        data_b64: f.data_b64,
                    },
                )
            })
            .collect(),
    })
}

fn sql_scripts(text: &str, paths: &mut BTreeSet<String>, cwd: &str) -> Result<()> {
    for line in text.lines() {
        let Some(rest) = line
            .trim()
            .strip_prefix(".read")
            .filter(|s| s.starts_with(char::is_whitespace))
        else {
            continue;
        };
        let p = rest.trim().trim_matches(['\'', '"']);
        paths.insert(resolve(cwd, p)?);
        if paths.len() > MAX_ARGS {
            return Err("SQL input limit".into());
        }
    }
    Ok(())
}

// The shell, explicit paths and command -v see exactly the linked packages.
pub(super) fn package(name: &str) -> Option<Package> {
    match name {
        "python" | "python3" | "pip" | "pip3" => Some(wagent_native_language::invoke_with_cancel),
        name if wagent_native_build::owns(name) => Some(wagent_native_build::invoke_with_cancel),
        name if wagent_native_data::owns(name) => {
            Some(|request, _| wagent_native_data::invoke(request))
        }
        _ => None,
    }
}

impl Context<'_> {
    // Distinguish the database operand from SQL text. Script files and
    // database parents are sparse inputs. A snapshot is never serialized.
    fn sql_inputs(
        &self,
        args: &[String],
        stdin: &[u8],
        paths: &mut BTreeSet<String>,
    ) -> Result<Option<Database>> {
        let mut it = args.iter();
        let mut readonly = false;
        let mut db = None;
        let mut found = false;
        while let Some(arg) = it.next() {
            if found {
                sql_scripts(arg, paths, &self.session.cwd)?;
                continue;
            }
            match arg.as_str() {
                "-readonly" => readonly = true,
                "-cmd" => {
                    if let Some(sql) = it.next() {
                        sql_scripts(sql, paths, &self.session.cwd)?
                    }
                }
                "-separator" | "-nullvalue" => {
                    it.next();
                }
                flag if flag.starts_with('-') => (),
                filename => {
                    found = true;
                    if matches!(filename, ":memory:" | "") {
                        continue;
                    }
                    let p = self.path(filename)?;
                    paths.insert(parent(&p).into());
                    if let Some(st) = self.fs.stat(&p)? {
                        if st.dir || st.mode & 0o400 == 0 {
                            return Err(format!("{p}: Permission denied"));
                        }
                        if (readonly || st.len > MAX_BYTES || st.mode & 0o200 == 0)
                            && st.len > 0
                            && let Some(pages) = self.fs.snapshot(&p)?
                        {
                            if pages.size() != st.len as u64 {
                                return Err("database length changed".into());
                            }
                            db = Some(Database {
                                path: p,
                                mode: st.mode,
                                pages,
                            });
                        } else {
                            paths.insert(p);
                        }
                    }
                }
            }
        }
        if let Ok(sql) = core::str::from_utf8(stdin) {
            sql_scripts(sql, paths, &self.session.cwd)?;
        }
        if let Some(d) = &db {
            paths.remove(&d.path);
        }
        Ok(db)
    }
    pub(super) fn external(&mut self, argv: &[String], stdin: &[u8]) -> Result<Option<Output>> {
        let Some(invoke) = package(argv[0].rsplit('/').next().unwrap()) else {
            return Ok(None);
        };
        self.from_packages(&[invoke], argv, stdin, None)
    }
    pub(super) fn native_executable(
        &mut self,
        path: String,
        data: Vec<u8>,
        args: &[String],
        stdin: &[u8],
    ) -> Result<Output> {
        let mut argv = vec![path.clone()];
        argv.extend_from_slice(args);
        self.from_packages(
            &[wagent_native_build::invoke_with_cancel],
            &argv,
            stdin,
            Some((path, data)),
        )?
        .ok_or_else(|| "invalid native executable".into())
    }
    pub(super) fn from_packages(
        &mut self,
        packages: &[Package],
        argv: &[String],
        stdin: &[u8],
        executable: Option<(String, Vec<u8>)>,
    ) -> Result<Option<Output>> {
        if packages.is_empty() {
            return Ok(None);
        }
        let name = argv[0].rsplit('/').next().unwrap();
        let data = executable.is_none() && wagent_native_data::owns(name);
        let operands = if data {
            let files = operands::inputs(name, &argv[1..]);
            if let Some(output) = self.filter_revision(name, &argv[1..], &files)? {
                return Ok(Some(output));
            }
            files
        } else {
            argv.iter().map(String::as_str).skip(1).collect()
        };
        let mut req = Request {
            v: 1,
            argv: argv.to_vec(),
            env: self.session.env.clone(),
            cwd: self.session.cwd.clone(),
            stdin_b64: B64.encode(stdin),
            ..Default::default()
        };
        let mut size = stdin.len();
        let mut paths = BTreeSet::new();
        paths.insert(req.cwd.clone());
        let build = executable.is_none() && wagent_native_build::owns(name);
        let python = executable.is_none() && matches!(name, "python" | "python3");
        let sql = executable.is_none() && name == "sqlite3";
        let db = if sql {
            self.sql_inputs(&argv[1..], stdin, &mut paths)?
        } else {
            None
        };
        if matches!(name, "pip" | "pip3") {
            self.wheel_inputs(&argv[1..], &mut paths)?;
        } else if python && matches!(&argv[1..],[m,p,..] if m=="-m" && p=="pip") {
            self.wheel_inputs(&argv[3..], &mut paths)?;
        }
        if matches!(name, "vim" | "nvim") {
            for d in [self.session.env.get("HOME"), self.session.env.get("TMPDIR")]
                .into_iter()
                .flatten()
            {
                if let Ok(p) = self.path(d)
                    && self.fs.stat(&p)?.is_some_and(|s| s.dir)
                {
                    paths.insert(p);
                }
            }
        }
        let mut staged = if python {
            self.python_inputs(argv, stdin, &mut paths)?
        } else {
            if let Some((p, _)) = &executable {
                paths.insert(p.clone());
            }
            executable.into_iter().collect()
        };
        for (i, s) in operands.into_iter().enumerate() {
            if python && matches!(argv[i].as_str(), "-c" | "-m") {
                continue;
            }
            if s == "-" || !data && s.starts_with('-') || s.len() > 4096 || s.contains('\n') {
                continue;
            }
            if let Ok(p) = self.path(s) {
                if self.fs.stat(&p)?.is_some() {
                    paths.insert(p);
                } else if s.contains('/') {
                    paths.insert(parent(&p).into());
                }
            }
        }
        // Ask the build parser for its actual prerequisites. A negative
        // lookup is also final for this invocation. Avoid copying already
        // staged source files or walking unrelated parts of the workspace.
        let mut visited = BTreeSet::new();
        let mut passes = 0;
        let bytes = loop {
            for p in core::mem::take(&mut paths) {
                if db.as_ref().is_some_and(|d| d.path == p) {
                    continue;
                }
                if !visited.insert(p.clone()) {
                    continue;
                }
                if visited.len() > MAX_ARGS {
                    return Err("package file limit".into());
                }
                if self.fs.cancelled() {
                    return Ok(Some(Output::error(130, "cancelled")));
                }
                let mut dir = parent(&p);
                while !req.dirs.contains_key(dir) {
                    if req.dirs.len() >= 4096 {
                        return Err("directory limit".into());
                    }
                    let d = self.info(dir)?;
                    if !d.dir || d.mode & 0o100 == 0 {
                        return Err(format!("{dir}: not searchable"));
                    }
                    req.dirs.insert(dir.into(), d.mode);
                    if dir == "/" {
                        break;
                    }
                    dir = parent(dir);
                }
                if let Some(st) = self.fs.stat(&p)? {
                    if st.dir {
                        req.dirs.insert(p, st.mode);
                    } else if st.mode & 0o400 != 0 {
                        size = size
                            .checked_add(st.len)
                            .filter(|n| *n <= if python { 2 * MAX_BYTES } else { MAX_BYTES })
                            .ok_or("package input limit")?;
                        let data_b64 = if let Some(bytes) = staged.remove(&p) {
                            B64.encode(bytes)
                        } else {
                            let data = self.read(&p)?;
                            if sql && let Ok(script) = core::str::from_utf8(&data) {
                                sql_scripts(script, &mut paths, &self.session.cwd)?;
                            }
                            B64.encode(data)
                        };
                        req.files.insert(
                            p,
                            File {
                                mode: st.mode,
                                data_b64,
                            },
                        );
                    } else {
                        return Err(format!("{p}: Permission denied"));
                    }
                }
            }
            if sql && !paths.is_empty() {
                paths.retain(|p| !visited.contains(p));
                if !paths.is_empty() {
                    passes += 1;
                    if passes > 16 {
                        return Err("SQL script nesting limit".into());
                    }
                    continue;
                }
            }
            if data {
                let response = execute_data(req, db)?;
                return self.apply(response).map(Some);
            }
            let bytes = serde_json::to_vec(&req).map_err(|_| "invalid package input")?;
            if bytes.len() > 3 * MAX_BYTES {
                return Err("package input limit".into());
            }
            if !build || !matches!(name, "make" | "gfortran" | "vim" | "nvim") {
                break bytes;
            }
            if self.fs.cancelled() {
                return Ok(Some(Output::error(130, "cancelled")));
            }
            for hint in wagent_native_build::inputs(&bytes) {
                if visited.contains(&hint) {
                    continue;
                }
                for path in self.glob(&hint)? {
                    if let Ok(p) = self.path(&path)
                        && !visited.contains(&p)
                    {
                        paths.insert(p);
                        if paths.len() > MAX_ARGS {
                            return Err("package file limit".into());
                        }
                    }
                }
                if hint.contains(['*', '?']) {
                    visited.insert(hint);
                }
            }
            if paths.is_empty() {
                break bytes;
            }
            passes += 1;
            if passes > 16 {
                return Err("build dependency limit".into());
            }
        };
        drop(req);
        for invoke in packages {
            let cancel = || self.fs.cancelled() || self.fs.interrupted();
            let reply = if python {
                wagent_native_language::invoke_in_process(
                    &bytes,
                    &cancel,
                    self.fs.timer(),
                    self.fs.process_id(),
                )
            } else {
                invoke(&bytes, &cancel)
            };
            if let Some(reply) = reply {
                if reply.len() > 3 * MAX_BYTES {
                    return Err("package reply limit".into());
                }
                let r: Response =
                    serde_json::from_slice(&reply).map_err(|_| "invalid package response")?;
                return self.apply(r).map(Some);
            }
        }
        Ok(None)
    }

    fn apply(&mut self, r: Response) -> Result<Output> {
        if r.v != 1
            || !(0..=255).contains(&r.status)
            || r.writes.len() + r.mkdirs.len() + r.removes.len() > MAX_ARGS
        {
            return Err("invalid package response".into());
        }
        let output = Output {
            status: r.status,
            stdout: decode(&r.stdout_b64)?,
            stderr: decode(&r.stderr_b64)?,
        };
        let mut size = output.stdout.len() + output.stderr.len();
        if size > MAX_BYTES {
            return Err("package output limit".into());
        }
        let mut seen = BTreeSet::new();
        let mut writes = Vec::new();
        // Validate the entire delta before the first side effect, including
        // search and creation permissions under newly planned directories.
        for p in r.mkdirs.keys().chain(r.writes.keys()).chain(&r.removes) {
            check_path(p)?;
            if p == "/" || !seen.insert(p) {
                return Err("invalid delta path".into());
            }
            let mut dir = parent(p);
            loop {
                let mode = match r.mkdirs.get(dir) {
                    Some(m) => *m,
                    None => {
                        let d = self.info(dir)?;
                        if !d.dir {
                            return Err("not a directory".into());
                        }
                        d.mode
                    }
                };
                if mode & 0o100 == 0
                    || (dir == parent(p)
                        && mode & 0o200 == 0
                        && (!r.writes.contains_key(p) || self.fs.stat(p)?.is_none()))
                {
                    return Err(format!("{p}: Permission denied"));
                }
                if dir == "/" {
                    break;
                }
                dir = parent(dir);
            }
        }
        for (p, m) in &r.mkdirs {
            if *m > 0o777 || self.fs.stat(p)?.is_some() {
                return Err("invalid directory creation".into());
            }
        }
        for (p, f) in &r.writes {
            if f.mode > 0o777
                || self
                    .fs
                    .stat(p)?
                    .is_some_and(|s| s.dir || s.mode & 0o200 == 0)
            {
                return Err(format!("{p}: Permission denied"));
            }
            let data = decode(&f.data_b64)?;
            size += data.len();
            if data.len() > 2 * MAX_BYTES || size > 2 * MAX_BYTES {
                return Err("package file delta exceeds 2 MiB".into());
            }
            writes.push((p, data, f.mode));
        }
        for p in &r.removes {
            self.info(p)?;
        }
        if self.fs.cancelled() {
            return Ok(Output::error(130, "cancelled"));
        }
        for (p, m) in &r.mkdirs {
            self.fs.mkdir(p, *m)?;
        }
        for (p, data, mode) in writes {
            self.fs.write_owned(p, data, mode)?;
        }
        for p in &r.removes {
            self.fs.remove(p)?;
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fake(request: &[u8], _: &dyn Fn() -> bool) -> Option<Vec<u8>> {
        let r: Request = serde_json::from_slice(request).unwrap();
        assert_eq!(r.files.len(), 1);
        assert_eq!(r.files["/d/x"].data_b64, B64.encode("seed"));
        let mut response = Response {
            v: 1,
            ..Default::default()
        };
        response.writes.insert(
            "/d/y".into(),
            File {
                mode: 0o644,
                data_b64: r.stdin_b64,
            },
        );
        if r.argv[0] == "bad" {
            response.removes.push("/d/../x".into());
        }
        Some(serde_json::to_vec(&response).unwrap())
    }
    #[test]
    fn only_named_files_and_validate_first() {
        let mut fs = Memory::default();
        fs.load(&mut Request {
            cwd: "/d".into(),
            ..Default::default()
        })
        .unwrap();
        fs.write("/d/x", b"seed", 0o644).unwrap();
        fs.write("/d/other", b"hidden", 0o644).unwrap();
        let mut s = Session::new("/d").unwrap();
        let mut ctx = Context {
            combined: false,
            fs: &mut fs,
            session: &mut s,
            left: 10,
            depth: 0,
            delay: None,
        };
        assert!(
            ctx.from_packages(&[fake], &["bad".into(), "x".into()], b"wrong", None)
                .is_err()
        );
        assert!(ctx.fs.stat("/d/y").unwrap().is_none());
        ctx.from_packages(&[fake], &["ok".into(), "x".into()], b"payload", None)
            .unwrap()
            .unwrap();
        assert_eq!(ctx.fs.read("/d/y").unwrap(), b"payload");
    }
}
