//! Resolve literal pathlib joins for the sparse interpreter adapter. These
//! names are read candidates only. Execution, control flow and permissions
//! remain the responsibility of the interpreter and workspace respectively.
use super::*;

#[derive(Default)]
pub(super) struct Paths<'a> {
    names: BTreeMap<&'a str, String>,
    strings: BTreeMap<&'a str, &'a str>,
}

fn word(s: &str) -> (&str, &str) {
    let n = s
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count();
    s.split_at(n)
}
pub(super) fn literal(s: &str) -> Option<(&str, &str)> {
    let quote = s.chars().next()?;
    if !matches!(quote, '\'' | '"') {
        return None;
    }
    let (part, tail) = s[1..].split_once(quote)?;
    (!part.contains('\\') && part.len() <= 4096).then_some((part, tail))
}
impl<'a> Paths<'a> {
    // Match only Path("literal") or a previously bound path followed by
    // zero or more / "literal" segments. Do not execute Python while probing.
    fn expression<'b>(&self, text: &'b str, cwd: &str) -> Option<(String, &'b str)> {
        let (head, rest) = word(text);
        let (mut path, mut tail) = if head == "Path" {
            let after = rest.trim_start().strip_prefix('(')?.trim_start();
            let (value, t) = literal(after)?;
            (
                resolve(cwd, if value.is_empty() { "." } else { value }).ok()?,
                t.trim_start().strip_prefix(')')?,
            )
        } else {
            (self.names.get(head)?.clone(), rest)
        };
        for _ in 0..32 {
            let Some(t) = tail.trim_start().strip_prefix('/') else {
                return Some((path, tail));
            };
            let (part, end) = literal(t.trim_start())?;
            if !part.is_empty() {
                path = resolve(&path, part).ok()?
            }
            tail = end;
        }
        None
    }

    fn subtree(&self, tail: &str, cwd: &str) -> Option<String> {
        let arg = tail.trim_start().strip_prefix('(')?.trim_start();
        let (name, end) = word(arg);
        let (p, rest) = if let Some((s, end)) = literal(arg) {
            (resolve(cwd, s).ok()?, end)
        } else if let Some(s) = self.strings.get(name) {
            (resolve(cwd, s).ok()?, end)
        } else {
            self.expression(arg, cwd)?
        };
        // The interpreter rejects removal of its working directory and
        // ancestors. No directory contents are needed to reject that call.
        if !rest.trim_start().starts_with([',', ')'])
            || p == "/"
            || p == cwd
            || cwd.strip_prefix(&p).is_some_and(|s| s.starts_with('/'))
        {
            return None;
        }
        Some(p)
    }
    pub(super) fn line(
        &mut self,
        line: &'a str,
        ctx: &Context<'_>,
        paths: &mut BTreeSet<String>,
        imports: &mut Imports,
    ) -> Result<()> {
        let probes = &mut imports.probes;
        let (key, tail) = word(line);
        let cwd = &ctx.session.cwd;
        if shell::ident(key)
            && let Some(rhs) = tail.trim_start().strip_prefix('=')
            && !rhs.starts_with('=')
        {
            let expr = self.expression(rhs.trim_start(), cwd);
            self.names.remove(key);
            self.strings.remove(key);
            if let Some((s, end)) = literal(rhs.trim_start())
                && (end.trim().is_empty() || end.trim_start().starts_with('#'))
                && self.strings.len() < 128
            {
                self.strings.insert(key, s);
            }
            if let Some((p, t)) = expr
                && (t.trim().is_empty() || t.trim_start().starts_with('#'))
            {
                if self.names.len() >= 128 {
                    return Err("Python path variable limit".into());
                }
                self.names.insert(key, p);
            }
        }
        if self.names.is_empty() && !line.contains("Path") && !line.contains("rmtree") {
            return Ok(());
        }
        let mut rest = line;
        while !rest.is_empty() && *probes < 256 {
            let first = rest.chars().next().unwrap();
            if first == '#' {
                break;
            }
            if matches!(first, '\'' | '"') {
                let Some((_, end)) = literal(rest) else { break };
                rest = end;
                continue;
            }
            let (head, after) = word(rest);
            if head.is_empty() {
                rest = &rest[first.len_utf8()..];
                continue;
            }
            if head == "rmtree"
                && let Some(p) = self.subtree(after, cwd)
            {
                *probes += 1;
                imports.trees.insert((p, String::new()));
            }
            if (head == "Path" || self.names.contains_key(head))
                && let Some((p, end)) = self.expression(rest, cwd)
            {
                rest = end;
                if !end.trim_start().is_empty()
                    && !end.trim_start().starts_with([')', ',', '.', ']', '#', ';'])
                {
                    continue;
                }
                *probes += 1;
                if let Some(arg) = end
                    .trim_start()
                    .strip_prefix(".rglob")
                    .and_then(|s| s.trim_start().strip_prefix('('))
                    && let Some((pat, tail)) = literal(arg.trim_start())
                    && tail.trim_start().starts_with(')')
                    && let Some(suffix) = pat.strip_prefix('*')
                    && (suffix.is_empty() || suffix.starts_with('.'))
                    && !suffix.contains(['*', '?', '[', '/'])
                {
                    imports.trees.insert((p.clone(), suffix.into()));
                }
                if let Ok(p) = ctx.path(&p)
                    && let Some(st) = ctx.fs.stat(&p)?
                {
                    if paths.len() >= 256 {
                        return Err("Python file hint limit".into());
                    }
                    if st.dir || (st.mode & 0o400 != 0 && st.len <= MAX_BYTES) {
                        paths.insert(p);
                    }
                }
            } else {
                rest = after
            }
        }
        Ok(())
    }
}
