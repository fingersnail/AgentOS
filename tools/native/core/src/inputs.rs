//! Find explicit Python inputs without enumerating an assignment. This is a
//! read hint for the sparse v1 adapter. The interpreter still resolves names,
//! imports and permissions, and a dynamic missing path is a real error.
use super::*;
use alloc::collections::BTreeSet;

impl Context<'_> {
    pub(super) fn python_inputs(
        &self,
        argv: &[String],
        stdin: &[u8],
        paths: &mut BTreeSet<String>,
    ) -> Result<Option<(String, Vec<u8>)>> {
        let mut args = argv[1..]
            .iter()
            .map(String::as_str)
            .skip_while(|v| matches!(*v, "-B" | "-u" | "-S" | "-E" | "--"));
        let mut roots = vec![self.session.cwd.clone()];
        roots.push(resolve(&self.session.cwd, ".native/site-packages")?);
        if let Some(p) = self.session.env.get("PYTHONPATH") {
            for dir in p.split(':').take(16) {
                if let Ok(root) = resolve(&self.session.cwd, dir) {
                    roots.push(root);
                }
            }
        }
        let mut pending = None;
        let module = |name: &str,
                      roots: &[String],
                      paths: &mut BTreeSet<String>|
         -> Result<Option<String>> {
            if name.is_empty() || name.len() > 255 || !name.split('.').all(shell::ident) {
                return Ok(None);
            }
            let stem = name.replace('.', "/");
            for root in roots {
                for ext in [".py", "/__init__.py"] {
                    if let Ok(p) = self.path(&format!("{root}/{stem}{ext}"))
                        && self.fs.stat(&p)?.is_some_and(|s| !s.dir)
                    {
                        paths.insert(p.clone());
                        return Ok(Some(p));
                    }
                }
            }
            Ok(None)
        };
        let inline = match args.next() {
            Some("-c") => args.next().unwrap_or("").as_bytes(),
            None | Some("-") => stdin,
            Some("-m") => {
                pending = module(args.next().unwrap_or(""), &roots, paths)?;
                &[][..]
            }
            Some(f) if !f.starts_with('-') => {
                pending = Some(self.path(f)?);
                &[][..]
            }
            _ => return Ok(None),
        };
        let saved = if let Some(file) = pending {
            if !self.fs.stat(&file)?.is_some_and(|s| !s.dir) {
                return Ok(None);
            }
            roots.insert(0, parent(&file).into());
            paths.insert(file.clone());
            let bytes = self.read(&file)?;
            Some((file, bytes))
        } else {
            None
        };
        let source = saved.as_ref().map_or(inline, |s| s.1.as_slice());
        let Ok(text) = core::str::from_utf8(source) else {
            return Ok(saved);
        };
        let mut probes = 0;
        for line in text.lines() {
            if self.fs.cancelled() {
                return Err("cancelled".into());
            }
            if probes >= 256 || line.len() > MAX_BYTES {
                break;
            }
            let fields = line.trim_start();
            // Path constants also occur in configuration dictionaries and
            // f-strings. Resolve a literal filename relative to cwd, or one
            // named directory and a constrained template. Never recurse or
            // evaluate a Python expression here.
            if !fields.starts_with('#') {
                for (i, quote) in line.match_indices(['\'', '"']) {
                    if probes >= 256 {
                        break;
                    }
                    let literal = &line[i + 1..];
                    let Some((p, _)) = literal.split_once(quote) else {
                        continue;
                    };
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
                    probes += 1;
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
            if let Some(mods) = fields
                .strip_prefix("import ")
                .or_else(|| fields.strip_prefix("from "))
            {
                for m in mods.split(',').take(32) {
                    if let Some(name) = m.split_ascii_whitespace().next() {
                        probes += 1;
                        module(name, &roots, paths)?;
                    }
                }
            }
            // Only an explicit literal first argument is a candidate. Do not
            // evaluate expressions, expand globs or run Python during lookup.
            for (i, _) in line.match_indices('(') {
                if probes >= 256 {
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
                probes += 1;
                if let Ok(p) = self.path(file) {
                    if self.fs.stat(&p)?.is_some() {
                        paths.insert(p);
                    } else {
                        paths.insert(parent(&p).into());
                    }
                }
            }
        }
        Ok(saved)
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
