//! Find explicit Python inputs without enumerating an assignment. This is a
//! read hint for the sparse v1 adapter. The interpreter still resolves names,
//! imports and permissions, and a dynamic missing path is a real error.
use super::*;
use alloc::collections::BTreeSet;
mod path_hints;

/// Sparse lookup follows regular packages. A module path is scanned once,
/// even with cyclic imports. Work and staged source have independent caps.
#[derive(Default)]
struct Imports {
    roots: Vec<String>,
    pending: BTreeMap<String, String>,
    probes: usize,
    lookups: usize,
    databases: BTreeSet<String>,
    trees: BTreeSet<(String, String)>,
}

impl Imports {
    fn module(&mut self, ctx: &Context<'_>, name: &str) -> Result<bool> {
        if name.len() > 255 || name.split('.').count() > 32 || !name.split('.').all(shell::ident) {
            return Ok(false);
        }
        let mut part = String::new();
        let mut package = false;
        let mut roots = 0..self.roots.len();
        for field in name.split('.') {
            if !part.is_empty() {
                part.push('.');
            }
            part.push_str(field);
            let stem = part.replace('.', "/");
            package = false;
            'search: for index in roots.clone() {
                let root = &self.roots[index];
                for (suffix, is_package) in [("/__init__.py", true), (".py", false)] {
                    self.lookups += 1;
                    if self.lookups > 4096 {
                        return Err("Python import lookup limit".into());
                    }
                    if let Ok(p) = ctx.path(&format!("{root}/{stem}{suffix}"))
                        && ctx.fs.stat(&p)?.is_some_and(|s| !s.dir)
                    {
                        // A regular package owns its children. A matching
                        // directory later on sys.path cannot supply them.
                        roots = index..index + 1;
                        package = is_package;
                        let parent = if package {
                            &part
                        } else {
                            part.rsplit_once('.').map_or("", |v| v.0)
                        };
                        self.pending.entry(p).or_insert_with(|| parent.to_string());
                        break 'search;
                    }
                }
            }
            if !package && part != name {
                break;
            }
        }
        Ok(package)
    }

    fn statement(&mut self, ctx: &Context<'_>, line: &str, package: &str) -> Result<()> {
        let (base, names) = if let Some(names) = line.strip_prefix("import ") {
            (String::new(), names)
        } else if let Some((name, names)) = line
            .strip_prefix("from ")
            .and_then(|s| s.split_once(" import "))
        {
            let name = name.trim();
            let tail = name.trim_start_matches('.');
            let level = name.len() - tail.len();
            let mut base = if level == 0 { "" } else { package };
            if level > 32 || (level > 0 && base.is_empty()) {
                return Ok(());
            }
            for _ in 1..level {
                let Some((up, _)) = base.rsplit_once('.') else {
                    return Ok(());
                };
                base = up;
            }
            let absolute = match (base, tail) {
                ("", s) | (s, "") => s.to_string(),
                _ => format!("{base}.{tail}"),
            };
            // Only regular packages can contribute child modules. Attributes
            // on an ordinary .py file are resolved by the interpreter itself.
            if !self.module(ctx, &absolute)? {
                return Ok(());
            }
            (absolute, names)
        } else {
            return Ok(());
        };
        for item in names.split(',').take(32) {
            let Some(name) = item
                .trim_matches([' ', '(', ')'])
                .split_ascii_whitespace()
                .next()
            else {
                continue;
            };
            self.probes += 1;
            if self.probes > 256 {
                return Err("Python file hint limit".into());
            }
            let name = name.split([';', '#']).next().unwrap_or("");
            if !shell::ident(name) && !base.is_empty() {
                continue;
            }
            if base.is_empty() {
                self.module(ctx, name)?;
            } else {
                self.module(ctx, &format!("{base}.{name}"))?;
            }
        }
        Ok(())
    }
}

impl Context<'_> {
    fn python_argument_paths(&self, args: &[String], paths: &mut BTreeSet<String>) {
        for s in args {
            if s.starts_with('-') || s.len() > 4096 || s.contains('\n') {
                continue;
            }
            if let Ok(p) = self.path(s) {
                // The loader looks up each leaf once and includes its
                // parent even if the leaf does not exist yet.
                paths.insert(p);
            }
        }
    }

    pub(super) fn python_inputs(
        &mut self,
        opts: &wagent_native_language::PythonOptions<'_>,
        stdin: &[u8],
        paths: &mut BTreeSet<String>,
        databases: &mut BTreeSet<String>,
    ) -> Result<Option<BTreeMap<String, Vec<u8>>>> {
        // The interpreter owns option parsing, including grouped flags,
        // the end of options marker and the script/console distinction.
        use wagent_native_language::PythonInput::*;
        if matches!(opts.input, Compile) {
            for file in opts.compile_inputs(stdin)? {
                let path = resolve(&self.session.cwd, &file)?;
                if self.fs.stat(&path)?.is_some() {
                    paths.insert(path);
                }
            }
            return Ok(Some(BTreeMap::new()));
        }
        let mut imports = Imports::default();
        let mut staged = BTreeMap::new();
        let cwd = &self.session.cwd;
        // Resolve the entry point before probing *any* argument. A failed
        // open cannot read fd 0, load modules or run the console. Return
        // only the failing leaf's metadata for the VM's own diagnostic.
        let script_dir = if let File(file) = opts.input {
            let p = match self.checked_path(file) {
                Ok(p) => p,
                // Leave the interpreter in charge of a missing script. No
                // argument, import or console hint can supply a normalized
                // alias of a path whose intermediate directory is absent.
                Err(PathError::Missing(_)) => return Ok(None),
                Err(PathError::Denied(dir)) => {
                    paths.insert(dir);
                    return Ok(None);
                }
                Err(PathError::Workspace(e)) => return Err(e),
            };
            let Some(info) = self.fs.stat(&p)? else {
                return Ok(None);
            };
            if info.dir || info.mode & 0o400 == 0 {
                paths.insert(p);
                return Ok(None);
            }
            let dir = parent(&p).to_string();
            imports.pending.insert(p, String::new());
            Some(dir)
        } else {
            None
        };
        // Only script arguments are candidate file operands.
        if matches!(opts.input, File(_) | Code(_) | Module(_) | Stdin(_)) {
            self.python_argument_paths(opts.args, paths);
        }
        for dir in opts.search_roots(cwd, script_dir.as_deref(), &self.session.env) {
            if imports.roots.len() == 18 {
                return Err("Python search path limit".into());
            }
            if let Ok(root) = resolve(cwd, dir) {
                imports.roots.push(root);
            }
        }
        let inline = match opts.input {
            Code(code) => code.as_bytes(),
            Stdin(_) => stdin,
            Module(name) => {
                if imports.module(self, name)? {
                    imports.module(self, &format!("{name}.__main__"))?;
                }
                &[][..]
            }
            File(_) | Compile | Version | Unknown(_) | Missing(_) => &[][..],
        };
        self.python_hints(inline, "", paths, &mut imports)?;
        // With -i, startup and the following console share one interpreter.
        // The stdin-only form has already accounted for the console above.
        if opts.interactive && matches!(opts.input, Code(_) | Module(_) | File(_)) {
            self.python_hints(stdin, "", paths, &mut imports)?;
        }
        let mut total = stdin.len();
        while let Some((p, package)) = imports.pending.pop_first() {
            if staged.contains_key(&p) {
                continue;
            }
            if staged.len() >= 128 {
                return Err("Python module limit".into());
            }
            if self.fs.cancelled() {
                return Err("cancelled".into());
            }
            let Some(info) = self.fs.stat(&p)?.filter(|s| !s.dir) else {
                continue;
            };
            if info.mode & 0o400 == 0 {
                paths.insert(p);
                continue;
            }
            let bytes = self.read_known(&p, info)?;
            total += bytes.len();
            if total > 2 * MAX_BYTES {
                return Err("package input limit".into());
            }
            // Native instruction caches are verified by the VM. Their bytes
            // are not Python source and cannot authorize file discovery.
            if !p.ends_with(".pyc") {
                self.python_hints(&bytes, &package, paths, &mut imports)?;
            }
            paths.insert(p.clone());
            staged.insert(p, bytes);
        }
        // A sparse package must not treat a nonempty directory as empty.
        // Expand only explicitly requested trees. The existing walk charges
        // each visited entry and checks search permission and cancellation.
        for (root, suffix) in imports.trees {
            if let Ok(p) = self.path(&root)
                && self.fs.stat(&p)?.is_some_and(|st| st.dir)
            {
                self.stage_tree(&p, &suffix, paths)?;
            }
        }
        *databases = imports.databases;
        Ok(Some(staged))
    }

    fn python_hints(
        &self,
        source: &[u8],
        package: &str,
        paths: &mut BTreeSet<String>,
        imports: &mut Imports,
    ) -> Result<()> {
        let Ok(text) = core::str::from_utf8(source) else {
            return Ok(());
        };
        let mut bound_paths = path_hints::Paths::default();
        for line in text.lines() {
            if self.fs.cancelled() {
                return Err("cancelled".into());
            }
            if imports.probes >= 256 || line.len() > MAX_BYTES {
                break;
            }
            let fields = line.trim_start();
            // Path constants also occur in configuration dictionaries and
            // f-strings. Resolve a literal filename relative to cwd, or one
            // named directory and a constrained template. Never recurse or
            // evaluate a Python expression here.
            if !fields.starts_with('#') {
                bound_paths.line(fields, self, paths, imports)?;
                for (i, _) in line.match_indices(['\'', '"']) {
                    if imports.probes >= 256 {
                        break;
                    }
                    let Some((p, tail)) = path_hints::literal(&line[i..]) else {
                        continue;
                    };
                    if line[..i].trim_end().ends_with('/') || tail.trim_start().starts_with('+') {
                        continue;
                    }
                    if !p.starts_with('/')
                        && !p.rsplit('/').next().is_some_and(|name| {
                            name.rsplit_once('.').is_some_and(|(stem, ext)| {
                                !stem.is_empty()
                                    && (1..=16).contains(&ext.len())
                                    && ext.bytes().all(|b| b.is_ascii_alphanumeric())
                                    && !p.contains([':', '\'', '"'])
                            })
                        })
                    {
                        continue;
                    }
                    if p.contains(['*', '?']) || p == "/" {
                        continue;
                    }
                    imports.probes += 1;
                    let mut names = vec![];
                    if let Some((prefix, rest)) = p.split_once('{') {
                        let Some((variable, suffix)) = rest.split_once('}') else {
                            continue;
                        };
                        if !line[..i].ends_with(['F', 'f'])
                            || !shell::ident(variable)
                            || suffix.contains(['{', '/', '}'])
                            || !suffix.contains('.')
                            || suffix.len() < 3
                            || prefix == "/"
                        {
                            continue;
                        }
                        if let Ok(entries) = self.glob(&format!("{prefix}*{suffix}"))
                            && entries.len() <= 64
                        {
                            names = entries;
                        }
                    } else {
                        names.push(p.into());
                    }
                    for candidate in names {
                        if paths.len() >= 256 {
                            return Err("Python file hint limit".into());
                        }
                        if let Ok(p) = self.path(&candidate)
                            && self.fs.stat(&p)?.is_some_and(|s| {
                                !s.dir && s.mode & 0o400 != 0 && s.len <= MAX_BYTES
                            })
                        {
                            paths.insert(p);
                        }
                    }
                }
            }
            imports.statement(self, fields, package)?;
            // Only an explicit literal first argument is a candidate. Do not
            // evaluate expressions, expand globs or run Python during lookup.
            for (i, _) in line.match_indices('(') {
                if imports.probes >= 256 {
                    break;
                }
                let call = line[..i]
                    .trim_end()
                    .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .next();
                if !matches!(
                    call,
                    Some(
                        "open"
                            | "Path"
                            | "load"
                            | "read_csv"
                            | "read_parquet"
                            | "connect"
                            | "read_text"
                            | "read_bytes"
                            | "save"
                    )
                ) {
                    continue;
                }
                let s = line[i + 1..].trim_start();
                let formatted = s.strip_prefix(['f', 'F']);
                let Some((literal, tail)) = path_hints::literal(formatted.unwrap_or(s)) else {
                    continue;
                };
                // A computed leaf is unknown. Supply just the directory
                // metadata up to the first substitution. Never open a
                // coincidentally named prefix or evaluate the expression.
                let file = match formatted {
                    Some(_) => literal.split('{').next().unwrap(),
                    None => literal,
                };
                let complete = file == literal && tail.trim_start().starts_with([',', ')']);
                if !complete && !file.contains('/') {
                    continue;
                }
                imports.probes += 1;
                match self.checked_path(file) {
                    Ok(p) if complete && self.fs.stat(&p)?.is_some() => {
                        if call == Some("connect") && file != ":memory:" {
                            imports.databases.insert(p.clone());
                        }
                        paths.insert(p);
                    }
                    Ok(p) if file.ends_with('/') => {
                        paths.insert(p);
                    }
                    Ok(p) => {
                        paths.insert(parent(&p).into());
                    }
                    Err(PathError::Denied(dir)) => {
                        paths.insert(dir);
                    }
                    Err(PathError::Missing(_)) => {}
                    Err(PathError::Workspace(e)) => return Err(e),
                }
            }
        }
        Ok(())
    }

    // Supply only the wheels matching the requested project in the named
    // offline directory. The installer validates versions, archive layout,
    // hashes and compatibility. Nothing here declares a package installed.
    pub(super) fn wheel_inputs(&self, args: &[String], paths: &mut BTreeSet<String>) -> Result<()> {
        let Ok(plan) = wagent_native_language::wheel_plan(args, &self.session.env) else {
            // Execution produces the interpreter's own option diagnostic.
            return Ok(());
        };
        if let Ok(p) = self.path(plan.dest) {
            paths.insert(p);
        }
        if plan.spec.ends_with(".whl") {
            paths.insert(self.path(plan.spec)?);
            return Ok(());
        }
        let dir = self.path(plan.links)?;
        if !self
            .fs
            .stat(&dir)?
            .is_some_and(|s| s.dir && s.mode & 0o500 == 0o500)
        {
            return Ok(());
        }
        for item in self.fs.list(&dir)? {
            if !item.contains('/') && plan.matches(&item) {
                paths.insert(resolve(&dir, &item)?);
                if paths.len() > 64 {
                    return Err("offline wheel candidate limit".into());
                }
            }
        }
        Ok(())
    }
}
