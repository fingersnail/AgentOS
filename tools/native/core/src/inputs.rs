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
}
