//! Explicit target graph. The wire format has no mtimes. Always rebuild
//! dependency-bearing targets once, in topological order, to avoid stale code.
use super::*;
#[derive(Default)]
struct Rule {
    deps: Vec<String>,
    lines: Vec<String>,
}
#[derive(Default)]
struct Make {
    vars: Map<String, String>,
    rules: Map<String, Rule>,
    phony: Set<String>,
    goals: Vec<String>,
    silent: bool,
    force: bool,
}
fn expand(s: &str, v: &Map<String, String>, depth: u8, left: &mut usize) -> R<String> {
    check(depth < 24, "recursive variable")?;
    *left = left
        .checked_sub(s.len() + 1)
        .ok_or("variable expansion limit")?;
    let mut out = String::new();
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        let c = it.next().ok_or("trailing $")?;
        if c == '$' {
            out.push('$');
            continue;
        }
        let n = if c == '(' || c == '{' {
            let mut n = String::new();
            let close = if c == '(' { ')' } else { '}' };
            loop {
                let t = it.next().ok_or("unfinished reference")?;
                if t == close {
                    break;
                }
                n.push(t)
            }
            check(
                !n.contains(char::is_whitespace),
                "unsupported make function",
            )?;
            n
        } else {
            c.to_string()
        };
        if let Some(x) = v.get(&n) {
            out.push_str(&expand(x, v, depth + 1, left)?)
        }
    }
    Ok(out)
}
fn words(s: &str) -> R<Vec<String>> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut quote = None;
    let mut it = s.chars();
    while let Some(c) = it.next() {
        match c {
            '\\' if quote != Some('\'') => buf.push(it.next().ok_or("unfinished escape")?),
            _ if quote == Some(c) => quote = None,
            _ if quote.is_some() => buf.push(c),
            '\'' | '"' => quote = Some(c),
            '#' if buf.is_empty() => break,
            ';' | '|' | '&' | '<' | '>' | '$' | '\x60' => {
                return Err("unsupported recipe shell operator".into());
            }
            _ if c.is_ascii_whitespace() => {
                if !buf.is_empty() {
                    out.push(core::mem::take(&mut buf))
                }
            }
            _ => buf.push(c),
        }
    }
    check(quote.is_none(), "unclosed quote")?;
    if !buf.is_empty() {
        out.push(buf)
    }
    Ok(out)
}
impl Make {
    fn parse(fs: &NativeRequest, args: &[String], hints: Option<&mut Set<String>>) -> R<Self> {
        let mut g = Self::default();
        g.vars.insert("FC".into(), "f77".into());
        g.vars.extend(fs.env.clone());
        let mut file = None;
        let mut it = args.iter();
        let mut overrides = Set::new();
        while let Some(a) = it.next() {
            match a.as_str() {
                "-f" | "--file" => file = Some(it.next().ok_or("missing makefile")?.as_str()),
                "-s" | "--silent" => g.silent = true,
                "-B" | "--always-make" => g.force = true,
                _ if a.starts_with('-') => return Err(format!("unsupported option {a}")),
                _ => {
                    if let Some((k, v)) = a.split_once('=') {
                        overrides.insert(k);
                        g.vars.insert(k.into(), v.into());
                    } else {
                        g.goals.push(a.clone())
                    }
                }
            }
        }
        if let Some(name) = file {
            if let Some(hints) = hints {
                hints.insert(fs.path(name)?);
            }
        } else {
            let mut hints = hints;
            for name in ["GNUmakefile", "makefile", "Makefile"] {
                let path = fs.path(name)?;
                if fs.files.contains_key(&path) {
                    file = Some(name);
                    break;
                }
                if let Some(out) = hints.as_deref_mut() {
                    out.insert(path);
                }
            }
        }
        let file = file.ok_or("no makefile found")?;
        let source = fs.text(file)?;
        check(source.len() <= 65536, "makefile size")?;
        let mut left = LIMIT;
        let mut current = Vec::<String>::new();
        let mut first = None;
        for raw in source.lines() {
            if raw.trim().is_empty() || raw.trim_start().starts_with('#') {
                continue;
            }
            if let Some(line) = raw.strip_prefix('\t') {
                check(!current.is_empty(), "recipe before first target")?;
                for k in &current {
                    g.rules
                        .get_mut(k)
                        .ok_or("no target")?
                        .lines
                        .push(line.into())
                }
                continue;
            }
            current.clear();
            let line = raw.split('#').next().unwrap_or("").trim();
            if let Some((key, v)) = line.split_once('=')
                && (!key.contains(':') || key.ends_with(':'))
            {
                let key = key.trim_end();
                let op = key.chars().last().unwrap_or(' ');
                let k = key.trim_end_matches([':', '+', '?']).trim_end();
                check(
                    !k.is_empty() && !k.contains(char::is_whitespace),
                    "bad assignment",
                )?;
                if overrides.contains(k) || op == '?' && g.vars.contains_key(k) {
                    continue;
                }
                let v = v.trim_start();
                let val = match op {
                    ':' => expand(v, &g.vars, 0, &mut left)?.replace('$', "$$"),
                    '+' => format!("{} {v}", g.vars.get(k).map_or("", String::as_str)),
                    _ => v.into(),
                };
                g.vars.insert(k.into(), val);
                continue;
            }
            let line = expand(line, &g.vars, 0, &mut left)?;
            let (target, rest) = line.split_once(':').ok_or("missing separator")?;
            let (deps, recipe) = rest
                .split_once(';')
                .map_or((rest, None), |(a, b)| (a, Some(b)));
            let deps = words(deps)?;
            if target.trim() == ".PHONY" {
                g.phony.extend(deps);
                continue;
            }
            current = words(target)?;
            check(
                !current.is_empty() && current.len() <= 32 && deps.len() <= 128,
                "rule limit",
            )?;
            for k in &current {
                if !k.starts_with('.') && first.is_none() {
                    first = Some(k.clone())
                }
                let rule = g.rules.entry(k.clone()).or_default();
                rule.deps.extend(deps.iter().cloned());
                if let Some(s) = recipe {
                    rule.lines.push(s.trim_start().into())
                }
            }
        }
        if g.goals.is_empty() {
            g.goals.push(first.ok_or("no targets")?)
        }
        Ok(g)
    }
    fn visit(
        &mut self,
        k: &str,
        fs: &mut Fs,
        visiting: &mut Set<String>,
        done: &mut Set<String>,
        budget: &mut usize,
        audit: &mut dyn FnMut(RecipeEvent),
    ) -> R<()> {
        fs.step()?;
        if done.contains(k) {
            return Ok(());
        }
        check(
            visiting.len() < 32 && visiting.insert(k.into()),
            "cyclic dependency",
        )?;
        let exists = fs.files.contains_key(&fs.path(k)?);
        if let Some(rule) = self.rules.get(k) {
            let deps = rule.deps.clone();
            for d in &deps {
                self.visit(d, fs, visiting, done, budget, audit)?
            }
            let rule = &self.rules[k];
            if self.force || self.phony.contains(k) || !exists || !deps.is_empty() {
                self.vars.insert("@".into(), k.into());
                self.vars
                    .insert("<".into(), deps.first().cloned().unwrap_or_default());
                let mut seen = Set::new();
                self.vars.insert(
                    "^".into(),
                    deps.into_iter()
                        .filter(|v| seen.insert(v.clone()))
                        .collect::<Vec<_>>()
                        .join(" "),
                );
                for raw in &rule.lines {
                    fs.step()?;
                    let line = raw.trim_start();
                    let cmd = line.trim_start_matches(['@', '-']);
                    let flags = &line[..line.len() - cmd.len()];
                    let command = expand(cmd, &self.vars, 0, budget)?;
                    if !self.silent && !flags.contains('@') {
                        fs.emit(command.as_bytes())?;
                        fs.emit(b"\n")?
                    }
                    let args = words(&command)?;
                    if let Err(e) = recipe(fs, &args, audit)
                        && !flags.contains('-')
                    {
                        return Err(format!("*** [{k}] {e}"));
                    }
                }
            } else {
                fs.emit(format!("make: '{k}' is up to date.\n").as_bytes())?
            }
        } else if !exists && !self.phony.contains(k) {
            return Err(format!("No rule to make target '{k}'"));
        }
        visiting.remove(k);
        done.insert(k.into());
        Ok(())
    }
}
fn recipe(fs: &mut Fs, argv: &[String], audit: &mut dyn FnMut(RecipeEvent)) -> R<()> {
    let Some((cmd, a)) = argv.split_first() else {
        return Ok(());
    };
    // Keep the return paired with the call even when a builtin exits via ?.
    // The caller handles make's ignore-error prefix only after this event.
    let mut observe = |tool: &'static str, execute: &mut dyn FnMut() -> R<()>| {
        audit(RecipeEvent::Enter(tool));
        let result = execute();
        let status = match result.as_ref().err().map(String::as_str) {
            None => 0,
            Some("cancelled") => 130,
            Some(_) if tool == "unavailable" => 127,
            Some(_) => 1,
        };
        audit(RecipeEvent::Return(status));
        result
    };
    match cmd.as_str() {
        "gfortran" => observe("gfortran", &mut || fortran::compile(fs, a)),
        "coqc" => observe("coqc", &mut || proof::run(fs, "coqc", a)),
        "echo" => observe("echo", &mut || {
            fs.emit(format!("{}\n", a.join(" ")).as_bytes())
        }),
        "true" => observe("true", &mut || Ok(())),
        ":" => observe(":", &mut || Ok(())),
        "false" => observe("false", &mut || Err("Error 1".into())),
        "rm" => observe("rm", &mut || {
            let mut force = false;
            for name in a {
                if name == "-f" {
                    force = true;
                    continue;
                }
                check(!name.starts_with('-'), "unknown rm option")?;
                let targets = if let Some(ext) = name.strip_prefix("*.") {
                    let suffix = format!(".{ext}");
                    fs.files
                        .keys()
                        .filter(|k| {
                            parent(k) == fs.cwd && !base(k).starts_with('.') && k.ends_with(&suffix)
                        })
                        .cloned()
                        .collect::<Vec<_>>()
                } else {
                    vec![fs.path(name)?]
                };
                check(force || !targets.is_empty(), "missing file")?;
                for p in targets {
                    check(!fs.dirs.contains_key(&p), "cannot remove a directory")?;
                    if !fs.files.contains_key(&p) && force {
                        continue;
                    }
                    fs.dir(parent(&p), 0o300)?;
                    let file = fs.files.remove(&p).ok_or("missing file")?;
                    fs.used -= file.data.len();
                    fs.changed.entry(p).or_insert(true);
                }
            }
            Ok(())
        }),
        s if s.starts_with("./") => observe("executable", &mut || fortran::execute(fs, s)),
        _ => observe("unavailable", &mut || {
            Err(format!("{cmd}: not available in native recipes"))
        }),
    }
}
pub(super) fn run(fs: &mut Fs, args: &[String], audit: &mut dyn FnMut(RecipeEvent)) -> R<()> {
    let mut g = Make::parse(fs, args, None)?;
    let mut done = Set::new();
    let mut budget = LIMIT;
    for k in g.goals.clone() {
        g.visit(&k, fs, &mut Set::new(), &mut done, &mut budget, audit)?
    }
    Ok(())
}
pub(super) fn inputs(fs: &NativeRequest, args: &[String], out: &mut Set<String>) -> R<()> {
    let mut g = Make::parse(fs, args, Some(out))?;
    let mut stack = g.goals;
    let mut seen = Set::new();
    let mut budget = LIMIT;
    while let Some(k) = stack.pop() {
        if !seen.insert(k.clone()) {
            continue;
        }
        out.insert(fs.path(&k)?);
        if let Some(rule) = g.rules.get(&k) {
            stack.extend(rule.deps.iter().cloned());
            g.vars.insert("@".into(), k);
            g.vars
                .insert("<".into(), rule.deps.first().cloned().unwrap_or_default());
            g.vars.insert("^".into(), rule.deps.join(" "));
            for line in &rule.lines {
                let cmd = expand(line.trim_start_matches(['@', '-']), &g.vars, 0, &mut budget)?;
                let args = words(&cmd)?;
                if let Some((name, rest)) = args.split_first() {
                    match name.as_str() {
                        "gfortran" => fortran::inputs(fs, rest, out),
                        "coqc" => proof::inputs(fs, name, rest, out),
                        "rm" => {
                            for p in rest.iter().filter(|s| !s.starts_with('-')) {
                                out.insert(fs.path(p)?);
                            }
                        }
                        s if s.starts_with("./") => {
                            out.insert(fs.path(s)?);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    Ok(())
}
