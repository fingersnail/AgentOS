//! Bridge for optional no_std command packages. Forward only named files and
//! their parent metadata. The original Workspace remains the authority for
//! every change. A package error never selects another implementation.
use super::*;
use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use core::cell::Cell;
use core::ops::ControlFlow;
use protocol::Snapshot;
use wagent_native_data::Stream;
use wagent_native_language::{Command as Language, DirectoryView, PathKind};

// Python evaluates the operand (including branches and loops) before asking
// for namespace metadata. Keep payload reads on the existing sparse path.
struct DirectoryAccess<'a> {
    fs: &'a dyn Workspace,
    left: Cell<usize>,
    bytes: Cell<usize>,
}

impl DirectoryAccess<'_> {
    fn charge(&self, path: &str) -> Result<()> {
        if self.fs.cancelled() || self.fs.interrupted() {
            return Err("KeyboardInterrupt".into());
        }
        check_path(path)?;
        self.left.set(
            self.left
                .get()
                .checked_sub(1)
                .ok_or("MemoryError: walk limit")?,
        );
        self.bytes.set(
            self.bytes
                .get()
                .checked_sub(path.len())
                .ok_or("MemoryError: path limit")?,
        );
        Ok(())
    }
}
impl DirectoryView for DirectoryAccess<'_> {
    fn lookup(&self, path: &str) -> Result<Option<PathKind>> {
        self.charge(path)?;
        Ok(self.fs.stat(path)?.map(|s| {
            if s.dir {
                PathKind::Directory(s.mode)
            } else {
                PathKind::File
            }
        }))
    }

    fn children(&self, path: &str) -> Result<Vec<String>> {
        self.charge(path)?;
        let names = self.fs.list(path)?;
        self.left.set(
            self.left
                .get()
                .checked_sub(names.len())
                .ok_or("MemoryError: walk limit")?,
        );
        Ok(names)
    }
}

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
    // The data plan has selected a single compressed input whose output
    // goes to stdout. The shell has already opened the destination.
    fn inflate_to_file(
        &mut self,
        input: &str,
        stdin: &mut Input<'_>,
        path: &str,
    ) -> Result<Option<Output>> {
        let limit = self.fs.redirect_limit(path)?.min(8 * MAX_BYTES);
        if limit <= MAX_BYTES {
            return Ok(None);
        }
        let cancelled = || self.fs.cancelled() || self.fs.interrupted();
        if cancelled() {
            return Ok(Some(Output::error(130, "cancelled")));
        }
        let bytes = if input == "-" {
            stdin.take()
        } else {
            Cow::Owned(self.read(&self.path(input)?)?)
        };
        // Neither ISIZE nor a partial member is trusted. Grow only for
        // emitted chunks and hand off the buffer after the final CRC.
        let mut decoded = Vec::new();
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
        self.from_package(Package::Build, &argv, stdin, Some((path, data)), None)?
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
        redirect: Option<&str>,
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

        enum Dependencies {
            None,
            Filter,
            Sql,
            Build,
        }
        let (program, reads_stdin, dependencies) = match owner {
            Package::Data => {
                let plan = wagent_native_data::prepare(argv).ok_or("unknown data command")?;
                let (reads, deps) = match plan.stream() {
                    Some(Stream::Pages(filter)) => {
                        // Exactly one named operand. Never stage a normalized
                        // alias if lookup failed before reaching the leaf.
                        match self.checked_path(filter.path()) {
                            Ok(p) => {
                                if let Some(st) = self.fs.stat(&p)? {
                                    if !st.dir
                                        && st.mode & 0o400 != 0
                                        && let Some(pages) = self.fs.snapshot(&p)?
                                    {
                                        if pages.size() != st.len as u64 {
                                            return Err("file length changed".into());
                                        }
                                        let stop = || self.fs.cancelled() || self.fs.interrupted();
                                        let response = filter.run(pages.as_ref(), &stop)?;
                                        return self.apply(response).map(ControlFlow::Break);
                                    }
                                    paths.insert(p);
                                }
                            }
                            Err(PathError::Missing(_)) => {}
                            Err(PathError::Denied(dir)) => {
                                paths.insert(dir);
                            }
                            Err(PathError::Workspace(e)) => return Err(e),
                        }
                        (false, Dependencies::Filter)
                    }
                    stream => {
                        if let (Some(Stream::Gunzip { input }), Some(path)) = (stream, redirect)
                            && let Some(out) = self.inflate_to_file(input, stdin, path)?
                        {
                            return Ok(ControlFlow::Break(out));
                        }
                        let inputs = plan.inputs(stdin.remaining())?;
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
                            inputs.reads_stdin,
                            if sql {
                                Dependencies::Sql
                            } else {
                                Dependencies::None
                            },
                        )
                    }
                };
                (Program::Data(Box::new(plan)), reads, deps)
            }
            Package::Language => {
                let command =
                    wagent_native_language::command(argv).ok_or("unknown language command")?;
                let reads = match &command {
                    Language::Python(opts) => {
                        use wagent_native_language::PythonInput::*;
                        if !matches!(opts.input, Version | Unknown(_) | Missing(_))
                            && let Some(files) = self.python_inputs(
                                opts,
                                stdin.remaining(),
                                &mut paths,
                                &mut databases,
                            )?
                        {
                            staged = files;
                            true
                        } else {
                            false
                        }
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
        let mut size = if reads_stdin {
            stdin.remaining().len()
        } else {
            0
        };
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
                    let d = self.ancestor(dir)?;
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
                    } else if matches!(dependencies, Dependencies::Filter)
                        || (matches!(&program, Program::Language(cmd) if matches!(cmd.as_ref(), Language::Python(_)))
                            && (!reads_stdin || st.mode & 0o200 == 0 || st.len == 0))
                    {
                        // An argv or literal hint may never be opened. Preserve
                        // denial without reading bytes. A nonempty write-only
                        // file cannot be staged empty for a possible append.
                        req.files.insert(
                            p,
                            NativeFile {
                                mode: st.mode,
                                data: Vec::new(),
                            },
                        );
                    } else {
                        return Err(format!("{p}: Permission denied"));
                    }
                }
            }
            match dependencies {
                Dependencies::None | Dependencies::Filter => break,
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
                                Err(PathError::Denied(dir)) => {
                                    return Err(format!("{dir}: not searchable"));
                                }
                                Err(PathError::Workspace(e)) => return Err(e),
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
        redirect: Option<&str>,
    ) -> Result<Option<Output>> {
        let mut call = match self.stage_package(owner, argv, stdin, executable, redirect)? {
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
            Program::Language(command) => {
                let dirs = DirectoryAccess {
                    fs: self.fs,
                    left: Cell::new(self.left),
                    bytes: Cell::new(MAX_BYTES),
                };
                #[cfg(feature = "observation")]
                let audit = self.fs.observation();
                #[cfg(feature = "observation")]
                let pid = capabilities.pid.map_or(0, core::num::NonZeroU32::get);
                #[cfg(feature = "observation")]
                let mut emit = |frame: &[u8]| {
                    audit
                        .as_ref()
                        .is_some_and(|log| log.language_frame(pid, frame))
                };
                #[cfg(feature = "observation")]
                let sink = audit
                    .as_ref()
                    .map(|_| &mut emit as &mut dyn FnMut(&[u8]) -> bool);
                #[cfg(not(feature = "observation"))]
                let sink = None;
                let response = command.invoke_in_workspace(call.req, capabilities, &dirs, sink);
                self.left = dirs.left.get();
                Some(response)
            }
            #[cfg(test)]
            Program::Test(invoke) => Some(invoke(call.req)),
        };
        if let Some(recipes) = recipes
            && let Some(log) = self.fs.dispatch_log()
        {
            recipes.append(log);
        }
        match result {
            Some(r) => self.apply(r).map(Some),
            None => {
                if self.fs.take_pending_files()?.is_some() {
                    return Err("unclaimed package output".into());
                }
                Ok(None)
            }
        }
    }

    fn apply(&mut self, mut r: NativeResponse) -> Result<Output> {
        // Claim before validating. All error returns then discard this
        // command's private objects, including errors in the inline delta.
        let pending = self.fs.take_pending_files()?;
        if r.v != 1
            || !(0..=255).contains(&r.status)
            || r.writes.len() + r.mkdirs.len() + r.removes.len() > MAX_ARGS
        {
            return Err("invalid package response".into());
        }
        let output = Output {
            status: r.status,
            stdout: core::mem::take(&mut r.stdout),
            stderr: core::mem::take(&mut r.stderr),
        };
        if output.stdout.len() + output.stderr.len() > MAX_BYTES {
            return Err("package output limit".into());
        }
        // The inline delta alone must fit. The owner charges it together
        // with live and staged files under the publication lock.
        let mut remaining = workspace_limit(self.fs.timer());
        for f in r.writes.values() {
            if f.data.len() > 2 * MAX_BYTES || f.data.len() > remaining {
                return Err("package file delta exceeds workspace limit".into());
            }
            remaining -= f.data.len();
        }
        if let Some(batch) = pending {
            if self.fs.cancelled() || self.fs.interrupted() {
                return Ok(Output::error(130, "cancelled"));
            }
            if output.status == 0 {
                if !r.mkdirs.is_empty() || !r.removes.is_empty() {
                    return Err("cannot mix staged files with directory edits or removals".into());
                }
                batch.publish(r.writes)?;
            }
            return Ok(output);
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
                        let d = self.ancestor(dir)?;
                        if !d.dir {
                            return Err("not a directory".into());
                        }
                        d.mode
                    }
                };
                let direct = dir == parent(p);
                let allowed = mode & 0o100 != 0
                    && (!direct
                        || mode & 0o200 != 0
                        || (r.writes.contains_key(p) && self.fs.stat(p)?.is_some()));
                #[cfg(feature = "observation")]
                if let Some(log) = self.fs.observation() {
                    log.record(
                        "parent",
                        serde_json::json!({"path":dir, "child":p,
                        "direct":direct,"planned":r.mkdirs.contains_key(dir),
                        "mode":mode, "allowed":allowed}),
                    );
                }
                if !allowed {
                    return Err(format!("{p}: Permission denied"));
                }
                if dir == "/" {
                    break;
                }
                dir = parent(dir);
            }
        }
        for (p, m) in &r.mkdirs {
            if *m & !(SETGID | 0o777) != 0 || self.fs.stat(p)?.is_some() {
                return Err("invalid directory creation".into());
            }
        }
        let mut fresh = !r.writes.is_empty() && r.mkdirs.is_empty() && r.removes.is_empty();
        for (p, f) in &r.writes {
            let existing = self.fs.stat(p)?;
            fresh &= existing.is_none();
            if f.mode > 0o777 || existing.is_some_and(|s| s.dir || s.mode & 0o200 == 0) {
                return Err(format!("{p}: Permission denied"));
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
        if !seen.is_empty() {
            self.fs.commit_files(r, fresh)?;
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn workspace_changes_charge_final_bytes_and_never_install_a_prefix() {
        struct Budget(usize);
        impl Timer for Budget {
            fn now_ns(&self) -> u64 {
                0
            }
            fn wait_until_ns(&self, _: u64) {}
            fn workspace_bytes(&self) -> Option<usize> {
                Some(self.0)
            }
        }
        let grant = Budget(usize::MAX);
        let mut fs = Memory::default();
        fs.caps.timer = Some(&grant);
        fs.load(&mut NativeRequest {
            cwd: "/".into(),
            ..Default::default()
        })
        .unwrap();
        let mut session = Session::new("/").unwrap();
        let file = |n| NativeFile {
            mode: 0o600,
            data: vec![7; n],
        };
        let mut apply = |fs: &mut Memory<'_>, writes, removes| {
            Context {
                combined: false,
                fs,
                session: &mut session,
                left: 10,
                depth: 0,
                delay: None,
            }
            .apply(NativeResponse {
                v: 1,
                writes,
                removes,
                stdout: vec![1],
                ..Default::default()
            })
        };
        let files = (0..16)
            .map(|i| (format!("/p{i}"), file(MAX_BYTES - usize::from(i == 0))))
            .collect();
        apply(&mut fs, files, vec![]).unwrap();
        assert_eq!(fs.used, WORKSPACE_BYTES - 1);
        let batch = BTreeMap::from([("/a".into(), file(1)), ("/b".into(), file(1))]);
        assert!(apply(&mut fs, batch, vec![]).is_err());
        assert!(!fs.files.contains_key("/a") && !fs.files.contains_key("/b"));
        fs.append("/p0", &[2], 0o600).unwrap();
        assert_eq!(fs.used, WORKSPACE_BYTES);
        assert!(fs.write("/excess", b"x", 0o600).is_err());
        apply(
            &mut fs,
            BTreeMap::from([
                ("/a".into(), file(MAX_BYTES)),
                ("/p0".into(), file(MAX_BYTES)),
            ]),
            vec!["/p1".into()],
        )
        .unwrap();
        assert_eq!(fs.used, WORKSPACE_BYTES);
        fs.rename("/a", "/p0").unwrap();
        assert_eq!(fs.used, WORKSPACE_BYTES - MAX_BYTES);
        fs.remove("/p0").unwrap();
        assert_eq!(fs.used, WORKSPACE_BYTES - 2 * MAX_BYTES);
        assert!(
            fs.write_owned("/large", vec![0; 2 * MAX_BYTES + 1], 0o600)
                .is_err()
        );
        let mut independent = Memory::default();
        independent
            .load(&mut NativeRequest {
                cwd: "/".into(),
                ..Default::default()
            })
            .unwrap();
        assert!(
            apply(
                &mut independent,
                BTreeMap::from([("/x".into(), file(2 * MAX_BYTES + 1))]),
                vec![]
            )
            .is_err()
        );
        assert!(independent.files.is_empty());
        let parts = (0..64)
            .map(|i| (format!("/file{i}"), file(53910 + usize::from(i < 27))))
            .collect();
        apply(&mut independent, parts, vec![]).unwrap();
        assert_eq!(independent.used, 3_450_267);
        for i in 0..64 {
            let p = format!("/file{i}");
            assert_eq!(independent.stat(&p).unwrap().unwrap().mode, 0o600);
            assert_eq!(
                independent.read(&p).unwrap(),
                vec![7; 53910 + usize::from(i < 27)]
            );
        }
        let mut independent = Memory::default();
        let small = Budget(1);
        independent.caps.timer = Some(&small);
        assert!(independent.write("/x", b"xx", 0o600).is_err());
        independent.write("/x", b"x", 0o600).unwrap();
    }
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
                None,
                None,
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
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(ctx.fs.read("/d/y").unwrap(), b"payload");
        assert_eq!(fs.files["/d/y"].data.as_ptr(), ptr);
    }
}

#[test]
fn partial_filter_input_fault_is_not_eof() {
    struct Fault;
    impl Pages for Fault {
        fn size(&self) -> u64 {
            33000
        }
        fn read_exact_at(&self, pos: u64, data: &mut [u8]) -> Result<()> {
            if pos > 0 {
                return Err("cancelled".into());
            }
            data.fill(b'a');
            Ok(())
        }
    }
    let argv = ["grep", "-q", "a", "file"].map(String::from);
    let plan = wagent_native_data::prepare(&argv).unwrap();
    let Some(Stream::Pages(filter)) = plan.stream() else {
        panic!("missing page plan")
    };
    assert_eq!(filter.run(&Fault, &|| false).unwrap_err(), "cancelled");
}
