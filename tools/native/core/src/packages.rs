//! Bridge for optional no_std command packages. Forward only named files and
//! their parent metadata. The original Workspace remains the authority for
//! every change. A package error never selects another implementation.
use super::*;
use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use core::ops::ControlFlow;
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

enum Program<'a> {
    Build {
        make: bool,
    },
    Data(Box<wagent_native_data::Prepared<'a>>),
    Language(Box<Language<'a>>),
    #[cfg(test)]
    Test(fn(NativeRequest) -> NativeResponse),
}

struct Invocation<'a> {
    req: NativeRequest,
    program: Program<'a>,
    db: Option<Snapshot>,
    reads_stdin: bool,
}

// Keep the data parser's enum out of other packages' call frames. In
// particular, Python can enter the SQL engine far below the shell frame.
#[inline(never)]
fn invoke_data(
    plan: Box<wagent_native_data::Prepared<'_>>,
    req: NativeRequest,
    capabilities: protocol::Context<'_>,
) -> NativeResponse {
    plan.invoke(req, capabilities)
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

    pub(super) fn native_executable(
        &mut self,
        path: String,
        data: Vec<u8>,
        args: &[String],
        stdin: &mut Input<'_>,
    ) -> Result<Output> {
        let mut argv = vec![path.clone()];
        argv.extend_from_slice(args);
        self.from_package(Package::Build, &argv, stdin, Some((path, data)))?
            .ok_or_else(|| "invalid native executable".into())
    }
    // File discovery can hold a large plan, dependency sets and staged
    // buffers. Unwind this frame before entering a VM on a worker stack.
    #[inline(never)]
    fn stage_package<'a>(
        &mut self,
        owner: Package,
        argv: &'a [String],
        stdin: &mut Input<'_>,
        executable: Option<(String, Vec<u8>)>,
    ) -> Result<ControlFlow<Output, Box<Invocation<'a>>>> {
        let name = argv[0].rsplit('/').next().unwrap();
        let mut paths = BTreeSet::from([self.session.cwd.clone()]);
        let mut req = NativeRequest {
            v: 1,
            env: self.session.env.clone(),
            cwd: self.session.cwd.clone(),
            ..Default::default()
        };
        let mut db = None;
        let mut database = None;
        let mut databases = BTreeSet::new();
        let mut staged = BTreeMap::new();

        let input = stdin.remaining();
        enum Dependencies {
            None,
            Sql,
            Build,
        }
        let (program, reads_stdin, dependencies) = match owner {
            Package::Data => {
                let plan = wagent_native_data::prepare(argv).ok_or("unknown data command")?;
                let inputs = plan.inputs(input)?;
                let reads = inputs.reads_stdin;
                if !inputs.reads_stdin
                    && let Some(output) = self.filter_revision(name, &argv[1..], &inputs.files)?
                {
                    return Ok(ControlFlow::Break(output));
                }
                let sql = name == "sqlite3";
                if let Some((filename, readonly)) = inputs.database {
                    let p = self.path(filename)?;
                    paths.insert(p.clone());
                    database = Some((p, readonly));
                }
                for arg in inputs.files {
                    if arg != "-" || sql {
                        paths.insert(self.path(arg)?);
                    }
                }
                (
                    Program::Data(Box::new(plan)),
                    reads,
                    if sql {
                        Dependencies::Sql
                    } else {
                        Dependencies::None
                    },
                )
            }
            Package::Language => {
                let command =
                    wagent_native_language::command(argv).ok_or("unknown language command")?;
                let reads = match &command {
                    Language::Python(opts) => {
                        use wagent_native_language::PythonInput::*;
                        let reads = !matches!(opts.input, Version | Unknown(_) | Missing(_));
                        if reads {
                            staged = self.python_inputs(opts, input, &mut paths, &mut databases)?;
                        }
                        reads
                    }
                    Language::Pip(args) => {
                        self.wheel_inputs(args, &mut paths)?;
                        false
                    }
                };
                (
                    Program::Language(Box::new(command)),
                    reads,
                    Dependencies::None,
                )
            }
            Package::Build => {
                req.argv = argv.to_vec();
                let make = executable.is_none() && name == "make";
                if let Some((p, bytes)) = executable {
                    paths.insert(p.clone());
                    staged.insert(p, bytes);
                    (Program::Build { make }, true, Dependencies::None)
                } else {
                    // Only directory capabilities come from the environment.
                    // The build package owns all file operands, including
                    // editor commands, scripts, logs and proof outputs.
                    if matches!(name, "vim" | "nvim") {
                        for key in ["HOME", "TMPDIR"] {
                            if let Some(dir) = req.env.get(key)
                                && let Ok(p) = self.path(dir)
                                && self.fs.stat(&p)?.is_some_and(|s| s.dir)
                            {
                                paths.insert(p);
                            }
                        }
                    }
                    // Make recipes can invoke an executable that reads fd 0.
                    (Program::Build { make }, make, Dependencies::Build)
                }
            }
            #[cfg(test)]
            Package::Test(invoke) => {
                req.argv = argv.to_vec();
                paths.insert(self.path(&argv[1])?);
                (Program::Test(invoke), true, Dependencies::None)
            }
        };
        let limit = if matches!(program, Program::Language(_)) {
            2 * MAX_BYTES
        } else {
            MAX_BYTES
        };
        let mut size = if reads_stdin { input.len() } else { 0 };
        // Ask the build parser for its actual prerequisites. A negative
        // lookup is also final for this invocation. Avoid copying already
        // staged source files or walking unrelated parts of the workspace.
        let mut visited = BTreeSet::new();
        let mut passes = 0;
        loop {
            for p in core::mem::take(&mut paths) {
                if !visited.insert(p.clone()) {
                    continue;
                }
                if visited.len() > MAX_ARGS {
                    return Err("package file limit".into());
                }
                if self.fs.cancelled() || self.fs.interrupted() {
                    return Ok(ControlFlow::Break(Output::error(130, "cancelled")));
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
                    let image = database.as_ref().filter(|(path, _)| path == &p);
                    if image.is_some() && st.dir {
                        return Err(format!("{p}: Permission denied"));
                    }
                    if st.dir {
                        req.dirs.insert(p, st.mode);
                    } else if st.mode & 0o400 != 0 {
                        // Only a literal connection target is eligible. Never
                        // turn an arbitrary oversized file into a capability.
                        if (image.is_some() || databases.contains(&p))
                            && st.len > 0
                            && (image.is_some_and(|(_, readonly)| *readonly)
                                || st.len > MAX_BYTES
                                || st.mode & 0o200 == 0)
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
                            .filter(|n| *n <= limit)
                            .ok_or("package input limit")?;
                        let bytes = match staged.remove(&p) {
                            Some(bytes) => bytes,
                            None => self.read_known(&p, st)?,
                        };
                        if bytes.len() != st.len {
                            return Err(format!("{p}: input changed during lookup"));
                        }
                        if matches!(dependencies, Dependencies::Sql)
                            && image.is_none()
                            && let Ok(script) = core::str::from_utf8(&bytes)
                        {
                            for file in wagent_native_data::sql::scripts(script)? {
                                paths.insert(self.path(file)?);
                                if paths.len() > MAX_ARGS {
                                    return Err("SQL input limit".into());
                                }
                            }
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
            match dependencies {
                Dependencies::None => break,
                Dependencies::Sql => paths.retain(|p| !visited.contains(p)),
                Dependencies::Build => {
                    if self.fs.cancelled() || self.fs.interrupted() {
                        return Ok(ControlFlow::Break(Output::error(130, "cancelled")));
                    }
                    for hint in wagent_native_build::inputs_native(&req) {
                        if visited.contains(&hint) {
                            continue;
                        }
                        // Only make recipes can request pattern expansion.
                        // A literal Vim or Coq filename may contain '?' or '*'.
                        let matches;
                        let candidates = if matches!(program, Program::Build { make: true })
                            && hint.contains(['*', '?'])
                        {
                            matches = self.glob(&hint)?;
                            visited.insert(hint);
                            matches.as_slice()
                        } else {
                            core::slice::from_ref(&hint)
                        };
                        for path in candidates {
                            match self.checked_path(path) {
                                Ok(p) if !visited.contains(&p) => {
                                    paths.insert(p);
                                    if paths.len() > MAX_ARGS {
                                        return Err("package file limit".into());
                                    }
                                }
                                Ok(_) | Err(PathError::Missing(_)) => {}
                                Err(PathError::Denied(e) | PathError::Workspace(e)) => {
                                    return Err(e);
                                }
                            }
                        }
                    }
                }
            }
            if paths.is_empty() {
                break;
            }
            passes += 1;
            if passes > 16 {
                return Err(if matches!(dependencies, Dependencies::Sql) {
                    "SQL script nesting limit"
                } else {
                    "build dependency limit"
                }
                .into());
            }
        }
        Ok(ControlFlow::Continue(Box::new(Invocation {
            req,
            program,
            db,
            reads_stdin,
        })))
    }

    pub(super) fn from_package(
        &mut self,
        owner: Package,
        argv: &[String],
        stdin: &mut Input<'_>,
        executable: Option<(String, Vec<u8>)>,
    ) -> Result<Option<Output>> {
        let mut call = match self.stage_package(owner, argv, stdin, executable)? {
            ControlFlow::Break(result) => return Ok(Some(result)),
            ControlFlow::Continue(call) => call,
        };
        let mut recipes = (matches!(call.program, Program::Build { make: true })
            && self.fs.dispatch_log().is_some())
        .then(audit::Recipes::default);
        let cancel = || self.fs.cancelled() || self.fs.interrupted();
        if cancel() {
            return Ok(Some(Output::error(130, "cancelled")));
        }
        // Borrow during discovery. Commit fd 0 only when dispatching, after
        // every workspace, quota and cancellation check has succeeded.
        if call.reads_stdin {
            call.req.stdin = stdin.take().into_owned();
        }
        let capabilities = protocol::Context {
            cancelled: &cancel,
            pid: self.fs.process_id(),
            snapshot: call.db.take(),
            timer: self.fs.timer(),
        };
        let result = match call.program {
            Program::Build { .. } => match &mut recipes {
                Some(log) => wagent_native_build::invoke_native_with_audit(
                    call.req,
                    capabilities,
                    &mut |e| log.record(e),
                ),
                None => wagent_native_build::invoke_native(call.req, capabilities),
            },
            Program::Data(plan) => Some(invoke_data(plan, call.req, capabilities)),
            Program::Language(command) => Some(command.invoke(call.req, capabilities)),
            #[cfg(test)]
            Program::Test(invoke) => Some(invoke(call.req)),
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
