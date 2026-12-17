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
}

impl Imports {
    fn module(&mut self, ctx: &Context<'_>, name: &str) -> Result<bool> {
        if name.len() > 255 || name.split('.').count() > 32 || !name.split('.').all(shell::ident) {
            return Ok(false);
        }
        let mut part = String::new();
        let mut package = false;
        for field in name.split('.') {
            if !part.is_empty() {
                part.push('.');
            }
            part.push_str(field);
            let stem = part.replace('.', "/");
            package = false;
            'search: for root in &self.roots {
                for (suffix, is_package) in [("/__init__.py", true), (".py", false)] {
                    self.lookups += 1;
                    if self.lookups > 4096 {
                        return Err("Python import lookup limit".into());
                    }
                    if let Ok(p) = ctx.path(&format!("{root}/{stem}{suffix}"))
                        && ctx.fs.stat(&p)?.is_some_and(|s| !s.dir)
                    {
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
    pub(super) fn python_inputs(
        &self,
        argv: &[String],
        stdin: &[u8],
        paths: &mut BTreeSet<String>,
    ) -> Result<BTreeMap<String, Vec<u8>>> {
        let mut args = argv[1..].iter().map(String::as_str).peekable();
        let (mut site, mut use_env, mut interactive) = (true, true, false);
        // Scan the same startup options as the interpreter. A grouped flag
        // must not hide a later script, module or inline command.
        while let Some(opt) = args.peek() {
            match *opt {
                s if s.starts_with('-')
                    && s.len() > 1
                    && s[1..].chars().all(|c| "BuSEiq".contains(c)) =>
                {
                    site &= !s.contains('S');
                    use_env &= !s.contains('E');
                    interactive |= s.contains('i');
                }
                "--" => {
                    args.next();
                    break;
                }
                _ => break,
            }
            args.next();
        }
        let mut imports = Imports::default();
        let main = args.next();
        let mut staged = BTreeMap::new();
        let cwd = &self.session.cwd;
        if let Some(f) = main.filter(|f| !f.starts_with('-')) {
            let p = self.path(f)?;
            imports.roots.push(parent(&p).into());
            imports.pending.insert(p, String::new());
        } else {
            imports.roots.push(cwd.clone());
        }
        if use_env && let Some(p) = self.session.env.get("PYTHONPATH") {
            for dir in p.split(':').take(16) {
                if let Ok(root) = resolve(cwd, if dir.is_empty() { cwd } else { dir }) {
                    imports.roots.push(root);
                }
            }
        }
        if site {
            imports.roots.push(resolve(cwd, ".native/site-packages")?);
        }
        let inline = match main {
            Some("-c") => args.next().unwrap_or("").as_bytes(),
            None | Some("-") => stdin,
            Some("-m") => {
                let name = args.next().unwrap_or("");
                if name == "pip" {
                    self.wheel_inputs(&argv[argv.len() - args.len()..], paths)?;
                } else if imports.module(self, name)? {
                    imports.module(self, &format!("{name}.__main__"))?;
                }
                &[][..]
            }
            _ => &[][..],
        };
        self.python_hints(inline, "", paths, &mut imports)?;
        // With -i, startup and the following console share one interpreter.
        // The stdin-only form has already accounted for the console above.
        if interactive && !matches!(main, None | Some("-")) {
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
            if !self.fs.stat(&p)?.is_some_and(|s| !s.dir) {
                continue;
            }
            let bytes = self.read(&p)?;
            total += bytes.len();
            if total > 2 * MAX_BYTES {
                return Err("package input limit".into());
            }
            self.python_hints(&bytes, &package, paths, &mut imports)?;
            paths.insert(p.clone());
            staged.insert(p, bytes);
        }
        Ok(staged)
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
                bound_paths.line(fields, self, paths, &mut imports.probes)?;
                for (i, quote) in line.match_indices(['\'', '"']) {
                    if imports.probes >= 256 {
                        break;
                    }
                    let literal = &line[i + 1..];
                    let Some((p, _)) = literal.split_once(quote) else {
                        continue;
                    };
                    if line[..i].trim_end().ends_with('/') {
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
                    if p.len() > 4096 || p.contains(['\\', '*', '?']) || p == "/" {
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
                let Some(q @ ('\'' | '"')) = s.chars().next() else {
                    continue;
                };
                let Some((file, tail)) = s[1..].split_once(q) else {
                    continue;
                };
                if file.contains('\\') || !tail.trim_start().starts_with([',', ')']) {
                    continue;
                }
                imports.probes += 1;
                if let Ok(p) = self.path(file) {
                    if self.fs.stat(&p)?.is_some() {
                        paths.insert(p);
                    } else {
                        paths.insert(parent(&p).into());
                    }
                }
            }
        }
        Ok(())
    }

    // Supply only the wheels matching the requested project in the named
    // offline directory. The installer validates versions, archive layout,
    // hashes and compatibility. Nothing here declares a package installed.
    pub(super) fn wheel_inputs(&self, args: &[String], paths: &mut BTreeSet<String>) -> Result<()> {
        let mut links = self
            .session
            .env
            .get("PIP_FIND_LINKS")
            .map_or(".", String::as_str);
        let mut target = self.session.env.get("PIP_TARGET").map(String::as_str);
        let mut spec = None;
        let mut it = args.iter().map(String::as_str);
        if it.next() != Some("install") {
            return Ok(());
        }
        while let Some(s) = it.next() {
            match s {
                "--target" | "-t" => target = it.next(),
                "--find-links" | "-f" => links = it.next().unwrap_or(""),
                _ if s.starts_with("--find-links=") => links = &s[13..],
                _ if s.starts_with("--target=") => target = Some(&s[9..]),
                _ if !s.starts_with('-') => spec = Some(s),
                _ => {}
            }
        }
        if let Some(t) = target
            && let Ok(p) = self.path(t)
        {
            paths.insert(p);
        }
        let Some(spec) = spec.filter(|s| !s.ends_with(".whl")) else {
            return Ok(());
        };
        let name = spec.split("==").next().unwrap_or("");
        if name.is_empty()
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
        {
            return Ok(());
        }
        let normalize = |s: &str| s.to_ascii_lowercase().replace(['.', '-'], "_");
        let want = normalize(name);
        let dir = self.path(links)?;
        if !self
            .fs
            .stat(&dir)?
            .is_some_and(|s| s.dir && s.mode & 0o500 == 0o500)
        {
            return Ok(());
        }
        for item in self.fs.list(&dir)? {
            if item.ends_with(".whl")
                && !item.contains('/')
                && normalize(item.split('-').next().unwrap_or("")) == want
            {
                paths.insert(resolve(&dir, &item)?);
                if paths.len() > 64 {
                    return Err("offline wheel candidate limit".into());
                }
            }
        }
        Ok(())
    }
}
