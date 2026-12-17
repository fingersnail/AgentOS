//! Bridge for optional no_std command packages. Forward only named files and
//! their parent metadata. The original Workspace remains the authority for
//! every change. A package error never selects another implementation.
use super::*;
use alloc::collections::BTreeSet;
mod operands;
mod pages;
use protocol::Snapshot;
use wagent_native_language::Command as Language;

pub(super) enum Package {
    Build,
    Data,
    Language,
    #[cfg(test)]
    Test(fn(NativeRequest) -> NativeResponse),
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
        name if wagent_native_language::owns(name) => Some(Package::Language),
        name if wagent_native_build::owns(name) => Some(Package::Build),
        name if wagent_native_data::owns(name) => Some(Package::Data),
        _ => None,
    }
}

impl Context<'_> {
    // PATH lookup and descriptor opening have already run. Only handle a
    // single compressed input whose decoded bytes would all go to stdout.
    // In particular, a named input without -c may replace the .gz file.
    pub(super) fn inflate_to_file(
        &mut self,
        name: &str,
        args: &[String],
        stdin: &mut Input<'_>,
        path: &str,
    ) -> Result<Option<Output>> {
        if !matches!(name, "gzip" | "gunzip" | "zcat") {
            return Ok(None);
        }
        let mut decompress = name != "gzip";
        let mut stdout = name == "zcat";
        let mut input = None;
        for arg in args {
            match arg.as_str() {
                "--decompress" => decompress = true,
                "--stdout" => stdout = true,
                s if s != "-" && s.starts_with('-') => {
                    for flag in s[1..].bytes() {
                        match flag {
                            b'd' => decompress = true,
                            b'c' => stdout = true,
                            _ => return Ok(None),
                        }
                    }
                }
                s => {
                    if input.replace(s).is_some() {
                        return Ok(None);
                    }
                }
            }
        }
        let input = input.unwrap_or("-");
        if !decompress || (input != "-" && !stdout) {
            return Ok(None);
        }
        let limit = self.fs.redirect_limit(path)?.min(8 * MAX_BYTES);
        if limit <= MAX_BYTES {
            return Ok(None);
        }
        let bytes = if input == "-" {
            stdin.take()
        } else {
            Cow::Owned(self.read(&self.path(input)?)?)
        };
        // Neither ISIZE nor a partial member is trusted. Grow only for
        // emitted chunks and hand off the buffer after the final CRC.
        let mut decoded = Vec::new();
        let cancelled = || self.fs.cancelled() || self.fs.interrupted();
        let result = wagent_native_data::codec::gunzip_into(&bytes, limit, &cancelled, |chunk| {
            decoded
                .try_reserve(chunk.len())
                .map_err(|_| "file allocation failed")?;
            decoded.extend_from_slice(chunk);
            Ok(())
        });
        if cancelled() {
            return Ok(Some(Output::error(130, "cancelled")));
        }
        result?;
        let st = self.info(path)?;
        if st.dir || st.mode & 0o200 == 0 {
            return Err(format!("{path}: Permission denied"));
        }
        self.fs.write_owned(path, decoded, st.mode)?;
        Ok(Some(Output::default()))
    }

    // Distinguish the database operand from SQL text. Script files and
    // database parents are sparse inputs. A snapshot is never serialized.
    fn sql_inputs(
        &self,
        args: &[String],
        stdin: &[u8],
        paths: &mut BTreeSet<String>,
    ) -> Result<Option<Snapshot>> {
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
                            db = Some(Snapshot {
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
    pub(super) fn external(
        &mut self,
        argv: &[String],
        stdin: &mut Input<'_>,
    ) -> Result<Option<Output>> {
        let Some(owner) = package(argv[0].rsplit('/').next().unwrap()) else {
            return Ok(None);
        };
        self.from_package(owner, argv, stdin, None)
    }
    pub(super) fn native_executable(
        &mut self,
        path: String,
        data: Vec<u8>,
        args: &[String],
        stdin: Cow<'_, [u8]>,
    ) -> Result<Output> {
        let mut argv = vec![path.clone()];
        argv.extend_from_slice(args);
        self.from_package(
            Package::Build,
            &argv,
            &mut Input::new(stdin),
            Some((path, data)),
        )?
        .ok_or_else(|| "invalid native executable".into())
    }
    fn from_package(
        &mut self,
        owner: Package,
        argv: &[String],
        stdin: &mut Input<'_>,
        executable: Option<(String, Vec<u8>)>,
    ) -> Result<Option<Output>> {
        let name = argv[0].rsplit('/').next().unwrap();
        let data = matches!(owner, Package::Data);
        let mut stream = true;
        let mut operands = if data {
            let (files, reads_stdin) = operands::plan(name, &argv[1..]);
            stream = reads_stdin;
            if let Some(output) = self.filter_revision(name, &argv[1..], &files)? {
                return Ok(Some(output));
            }
            files
        } else {
            argv.iter().map(String::as_str).skip(1).collect()
        };
        let mut req = NativeRequest {
            v: 1,
            argv: argv.to_vec(),
            env: self.session.env.clone(),
            cwd: self.session.cwd.clone(),
            stdin: if stream {
                stdin.take().into_owned()
            } else {
                Vec::new()
            },
            ..Default::default()
        };
        let stdin = req.stdin.as_slice();
        let mut size = stdin.len();
        let mut paths = BTreeSet::new();
        paths.insert(req.cwd.clone());
        let build = executable.is_none() && matches!(owner, Package::Build);
        let language = matches!(owner, Package::Language);
        let mut databases = BTreeSet::new();
        let sql = data && name == "sqlite3";
        let mut db = if sql {
            self.sql_inputs(&argv[1..], stdin, &mut paths)?
        } else {
            None
        };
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
        let mut skip_arg = None;
        let mut staged = if language {
            match wagent_native_language::command(argv).ok_or("unknown language command")? {
                Language::Python(opts) => {
                    // The interpreter accepts source names from stdin and can
                    // replace an existing cache. Include those exact files and
                    // directory modes, even when they are not argv operands.
                    for file in wagent_native_language::py_compile_inputs(argv, stdin)? {
                        let path = resolve(&self.session.cwd, &file)?;
                        if self.fs.stat(&path)?.is_some() {
                            paths.insert(path);
                        }
                    }
                    if !opts.literal
                        && argv
                            .get(opts.index)
                            .is_some_and(|s| matches!(s.as_str(), "-m" | "-c"))
                    {
                        skip_arg = Some(opts.index);
                    }
                    self.python_inputs(argv, &opts, stdin, &mut paths, &mut databases)?
                }
                Language::Pip(args) => {
                    self.wheel_inputs(args, &mut paths)?;
                    // The installer selected the target and candidate wheels.
                    // Package names and options are not filename operands.
                    operands.clear();
                    BTreeMap::new()
                }
            }
        } else {
            if let Some((p, _)) = &executable {
                paths.insert(p.clone());
            }
            executable.into_iter().collect()
        };
        for (i, s) in operands.into_iter().enumerate() {
            if skip_arg == Some(i) {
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
        loop {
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
                if self.fs.cancelled() || self.fs.interrupted() {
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
                        // Only a literal connection target is eligible. Never
                        // turn an arbitrary oversized file into a capability.
                        if databases.contains(&p)
                            && st.len > 0
                            && (st.len > MAX_BYTES || st.mode & 0o200 == 0)
                            && (db.is_none() || st.len > MAX_BYTES)
                            && let Some(pages) = self.fs.snapshot(&p)?
                        {
                            if db.is_some() {
                                return Err("multiple database snapshots unavailable".into());
                            }
                            if pages.size() != st.len as u64 {
                                return Err("database length changed".into());
                            }
                            db = Some(Snapshot {
                                path: p,
                                mode: st.mode,
                                pages,
                            });
                            continue;
                        }
                        size = size
                            .checked_add(st.len)
                            .filter(|n| *n <= if language { 2 * MAX_BYTES } else { MAX_BYTES })
                            .ok_or("package input limit")?;
                        let bytes = match staged.remove(&p) {
                            Some(bytes) => bytes,
                            None => self.read(&p)?,
                        };
                        if bytes.len() != st.len {
                            return Err(format!("{p}: input changed during lookup"));
                        }
                        if sql && let Ok(script) = core::str::from_utf8(&bytes) {
                            sql_scripts(script, &mut paths, &self.session.cwd)?;
                        }
                        req.files.insert(
                            p,
                            NativeFile {
                                mode: st.mode,
                                data: bytes,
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
            if !build || !matches!(name, "make" | "gfortran" | "vim" | "nvim") {
                break;
            }
            if self.fs.cancelled() || self.fs.interrupted() {
                return Ok(Some(Output::error(130, "cancelled")));
            }
            for hint in wagent_native_build::inputs_native(&req) {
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
                break;
            }
            passes += 1;
            if passes > 16 {
                return Err("build dependency limit".into());
            }
        }
        let mut recipes = (build && name == "make" && self.fs.dispatch_log().is_some())
            .then(audit::Recipes::default);
        let cancel = || self.fs.cancelled() || self.fs.interrupted();
        if cancel() {
            return Ok(Some(Output::error(130, "cancelled")));
        }
        let capabilities = protocol::Context {
            cancelled: &cancel,
            pid: self.fs.process_id(),
            snapshot: db,
            timer: self.fs.timer(),
        };
        let result = match owner {
            Package::Build => match &mut recipes {
                Some(log) => {
                    wagent_native_build::invoke_native_with_audit(req, capabilities, &mut |e| {
                        log.record(e)
                    })
                }
                None => wagent_native_build::invoke_native(req, capabilities),
            },
            Package::Data => wagent_native_data::invoke_native(req, capabilities),
            Package::Language => wagent_native_language::invoke_native(req, capabilities),
            #[cfg(test)]
            Package::Test(invoke) => Some(invoke(req)),
        };
        if let Some(recipes) = recipes
            && let Some(log) = self.fs.dispatch_log()
        {
            recipes.append(log);
        }
        result.map(|r| self.apply(r)).transpose()
    }

    fn apply(&mut self, r: NativeResponse) -> Result<Output> {
        if r.v != 1
            || !(0..=255).contains(&r.status)
            || r.writes.len() + r.mkdirs.len() + r.removes.len() > MAX_ARGS
        {
            return Err("invalid package response".into());
        }
        let output = Output {
            status: r.status,
            stdout: r.stdout,
            stderr: r.stderr,
        };
        let mut size = output.stdout.len() + output.stderr.len();
        if size > MAX_BYTES {
            return Err("package output limit".into());
        }
        let mut seen = BTreeSet::new();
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
            size = size.checked_add(f.data.len()).ok_or("file size overflow")?;
            if f.data.len() > 2 * MAX_BYTES || size > 2 * MAX_BYTES {
                return Err("package file delta exceeds 2 MiB".into());
            }
        }
        for p in &r.removes {
            self.info(p)?;
        }
        if self.fs.cancelled() || self.fs.interrupted() {
            // A package can supply a more precise cancellation diagnostic.
            // Drop all pending effects, including those staged before SIGINT.
            if output.status == 130 {
                return Ok(output);
            }
            return Ok(Output::error(130, "cancelled"));
        }
        for (p, m) in &r.mkdirs {
            self.fs.mkdir(p, *m)?;
        }
        for (p, file) in r.writes {
            self.fs.write_owned(&p, file.data, file.mode)?;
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
    fn fake(r: NativeRequest) -> NativeResponse {
        assert_eq!(r.files.len(), 1);
        assert_eq!(r.files["/d/x"].data, b"seed");
        let mut response = NativeResponse {
            v: 1,
            ..Default::default()
        };
        response.writes.insert(
            "/d/y".into(),
            NativeFile {
                mode: 0o644,
                data: r.stdin,
            },
        );
        if r.argv[0] == "bad" {
            response.removes.push("/d/../x".into());
        }
        response
    }
    #[test]
    fn only_named_files_and_validate_first() {
        let mut fs = Memory::default();
        fs.load(&mut NativeRequest {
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
            ctx.from_package(
                Package::Test(fake),
                &["bad".into(), "x".into()],
                &mut Input::new(Cow::Borrowed(b"wrong")),
                None
            )
            .is_err()
        );
        assert!(ctx.fs.stat("/d/y").unwrap().is_none());
        let payload = Vec::from(&b"payload"[..]);
        let ptr = payload.as_ptr();
        ctx.from_package(
            Package::Test(fake),
            &["ok".into(), "x".into()],
            &mut Input::new(Cow::Owned(payload)),
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(ctx.fs.read("/d/y").unwrap(), b"payload");
        assert_eq!(fs.files["/d/y"].data.as_ptr(), ptr);
    }
}
