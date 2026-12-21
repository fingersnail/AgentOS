//! POSIX paths in the supplied workspace view. Path construction is lexical.
//! Access and permission checks happen at the operation, including on a
//! path produced by joining several components.
use super::*;
use crate::builtins::arg;
use V::*;

impl V {
    pub fn filename(&self) -> R<&str> {
        match self {
            S(v) | Path(v) => Ok(v),
            _ => Err("TypeError: expected str or path".into()),
        }
    }
}
fn lexical(s: &str) -> R<V> {
    limited(s.len(), 4096)?;
    let mut name = if s.starts_with('/') {
        String::from("/")
    } else {
        String::new()
    };
    for part in s.split('/').filter(|p| !matches!(*p, "" | ".")) {
        if !name.is_empty() && name != "/" {
            name.push('/')
        }
        name.push_str(part)
    }
    if name.is_empty() {
        name.push('.')
    }
    Ok(Path(name.into()))
}
fn join(a: &str, b: &str) -> R<V> {
    if b.starts_with('/') {
        lexical(b)
    } else {
        lexical(&format!("{a}/{b}"))
    }
}
fn basename(s: &str) -> &str {
    if s == "." {
        ""
    } else {
        s.rsplit('/').next().unwrap_or("")
    }
}
fn child<'a>(p: &'a str, base: &str) -> Option<&'a str> {
    if p == base {
        return Some("");
    }
    p.strip_prefix(base.trim_end_matches('/'))?
        .strip_prefix('/')
}
pub(super) fn attribute(p: &str, key: &str) -> R<Option<V>> {
    let name = basename(p);
    let ext = name
        .rfind('.')
        .filter(|i| *i > 0 && *i + 1 < name.len())
        .unwrap_or(name.len());
    Ok(Some(match key {
        "parent" => lexical(
            p.rsplit_once('/')
                .map_or(".", |(p, _)| if p.is_empty() { "/" } else { p }),
        )?,
        "name" => V::text(name),
        "stem" => V::text(&name[..ext]),
        "suffix" => V::text(&name[ext..]),
        _ => return Ok(None),
    }))
}
pub(super) fn joined(a: &V, b: &V) -> R<V> {
    join(a.filename()?, b.filename()?)
}
fn mode(v: &V, inherited: u16) -> R<u16> {
    let m = u16::try_from(v.int()?).map_err(|_| "ValueError: mode")?;
    // A creation delta cannot express a subsequent change to setgid. In
    // particular, the workspace would re-apply a parent's bit on publish.
    if m & !0o777 != inherited {
        return Err("NotImplementedError: special permission bits".into());
    }
    Ok(m)
}

impl Fs {
    fn rename(&mut self, p: &str, to: &str) -> R<()> {
        self.access(p, false, true, false)?;
        if p == to {
            return Ok(());
        }
        self.access(to, false, true, true)?;
        if self.dirs[parent(p)] & 0o300 != 0o300 || self.dirs[parent(to)] & 0o300 != 0o300 {
            return Err("PermissionError: rename".into());
        }
        if self.deleted_dirs.contains_key(to) {
            return Err("NotImplementedError: replace directory with file".into());
        }
        // Do not allocate or charge a temporary second copy. Complete all
        // fallible reads and withdrawals before changing either binding.
        let existed = self.is_file(to);
        self.restore(p)?;
        self.withdraw(to)?;
        let file = self
            .files
            .remove(p)
            .ok_or("OSError: missing rename source")?;
        self.dirty.remove(p);
        if !self.created.remove(p) {
            self.removed.insert(p.into());
        }
        if !self.removed.remove(to) && !existed {
            self.created.insert(to.into());
        }
        self.files.insert(to.into(), file);
        self.closed.remove(p);
        self.closed.insert(to.into());
        self.dirty.insert(to.into());
        Ok(())
    }
    fn unlink(&mut self, p: &str, dir: bool) -> R<()> {
        if p == "/" || child(&self.cwd, p).is_some() {
            return Err("PermissionError: active directory".into());
        }
        if self.pinned(p) {
            return Err("PermissionError: immutable snapshot".into());
        }
        let is_dir = self.dirs.contains_key(p);
        if !is_dir && !self.is_file(p) {
            return Err("FileNotFoundError".into());
        }
        if self.dirs[parent(p)] & 0o300 != 0o300 {
            return Err("PermissionError".into());
        }
        if dir {
            if !is_dir {
                return Err("NotADirectoryError".into());
            }
            if self
                .files
                .keys()
                .chain(self.staged.keys())
                .chain(self.snapshot.iter().map(|s| &s.path))
                .chain(self.dirs.keys())
                .any(|k| parent(k) == p)
            {
                return Err("OSError: Directory not empty".into());
            }
            let mode = self.dirs.remove(p).ok_or("FileNotFoundError")?;
            if self.new_dirs.remove(p).is_none() {
                self.deleted_dirs.insert(p.into(), mode);
                self.removed.insert(p.into());
            }
        } else {
            if is_dir {
                return Err("IsADirectoryError".into());
            }
            self.withdraw(p)?;
            self.closed.remove(p);
            self.files.remove(p);
            self.dirty.remove(p);
            if !self.created.remove(p) {
                self.removed.insert(p.into());
            }
        }
        Ok(())
    }
    fn tree(&self, p: &str) -> R<Vec<String>> {
        if !self.dirs.contains_key(p) {
            return Err(if self.is_file(p) {
                "NotADirectoryError"
            } else {
                "FileNotFoundError"
            }
            .into());
        }
        let mut names = Vec::new();
        for (k, m) in &self.dirs {
            if child(k, p).is_some() {
                if m & 0o500 != 0o500 {
                    return Err("PermissionError".into());
                }
                if k != p {
                    names.push(k.clone())
                }
            }
        }
        names.extend(
            self.files
                .keys()
                .chain(self.staged.keys())
                .filter(|k| child(k, p).is_some())
                .cloned(),
        );
        if let Some(s) = &self.snapshot
            && child(&s.path, p).is_some()
        {
            names.push(s.path.clone());
        }
        names.sort_unstable();
        Ok(names)
    }
    fn rmtree(&mut self, p: &str) -> R<()> {
        if child(&self.cwd, p).is_some() {
            return Err("PermissionError: active directory".into());
        }
        if self
            .snapshot
            .as_ref()
            .is_some_and(|s| child(&s.path, p).is_some())
        {
            return Err("PermissionError: immutable snapshot".into());
        }
        for k in self.tree(p)?.into_iter().rev() {
            self.unlink(&k, self.dirs.contains_key(&k))?
        }
        self.unlink(p, true)
    }
    // Called parent first, after checking the plan. Keep the session's view
    // and the returned delta consistent with workspace creation.
    pub(super) fn insert_dir(&mut self, dir: String, permissions: u16) {
        let mode = permissions | (self.dirs[parent(&dir)] & SETGID);
        self.dirs.insert(dir.clone(), mode);
        if self.deleted_dirs.remove(&dir).is_some() {
            self.removed.remove(&dir);
        } else {
            self.new_dirs.insert(dir, mode);
        }
    }
    pub(super) fn make_dirs(&mut self, p: &str, mode: u16, recursive: bool, ok: bool) -> R<()> {
        let mut d = p;
        let mut stack = vec![];
        while !self.dirs.contains_key(d) {
            if self.is_file(d) {
                return Err("FileExistsError".into());
            }
            stack.push((d, if d == p { mode & 0o755 } else { 0o755 }));
            d = parent(d)
        }
        if stack.is_empty() && !ok {
            return Err("FileExistsError".into());
        }
        if stack.len() > 1 && !recursive {
            return Err("FileNotFoundError".into());
        }
        // Every missing ancestor inherits the same bit. Recreating a removed
        // directory can only cancel its removal if the effective mode matches.
        let inherited = self.dirs[d] & SETGID;
        for &(dir, permissions) in &stack {
            if self.removed.contains(dir)
                && self.deleted_dirs.get(dir) != Some(&(permissions | inherited))
            {
                return Err(
                    "NotImplementedError: change of workspace entry type or directory mode".into(),
                );
            }
        }
        for (dir, permissions) in stack.into_iter().rev() {
            if self.dirs[parent(dir)] & 0o300 != 0o300 {
                return Err("PermissionError".into());
            }
            limited(self.dirs.len() + 1, 4096)?;
            self.insert_dir(dir.into(), permissions);
        }
        Ok(())
    }
}
impl Vm<'_> {
    pub fn path_call(&mut self, n: &str, a: Vec<V>, mut kw: Kw) -> R<V> {
        if n == "pathlib.Path" && kw.is_empty() {
            let mut path = lexical(".")?;
            for part in &a {
                path = joined(&path, part)?;
            }
            return Ok(path);
        }
        let p = self.fs.path(arg(&a, 0)?.filename()?)?;
        if matches!(n, "os.unlink" | "os.remove" | "shutil.rmtree")
            && self.arena.iter().any(
                |obj| matches!(obj,Object::File{path,closed:false,..} if child(path,&p).is_some()),
            )
        {
            return Err("NotImplementedError: removing an open file".into());
        }
        match n {
            "os.rename" | "os.replace" if a.len() == 2 && kw.is_empty() => {
                let dest = self.fs.path(a[1].filename()?)?;
                if self.arena.iter().any(|o| match o {
                    Object::File {
                        path,
                        closed: false,
                        ..
                    } => path == &p || path == &dest,
                    Object::Database(Some(db)) => {
                        db.path.as_ref().is_some_and(|s| s == &p || s == &dest)
                    }
                    _ => false,
                }) {
                    return Err("NotImplementedError: moving an open file".into());
                }
                self.fs.rename(&p, &dest)?
            }
            "os.remove" | "os.unlink" | "os.rmdir" if a.len() == 1 && kw.is_empty() => {
                self.fs.unlink(&p, n == "os.rmdir")?
            }
            "shutil.rmtree" if a.len() == 1 => {
                let ignore = kw.remove("ignore_errors").is_some_and(|x| self.truth(&x));
                if !kw.is_empty() {
                    return Err("TypeError: rmtree keyword".into());
                }
                if let Err(e) = self.fs.rmtree(&p)
                    && !ignore
                {
                    return Err(e);
                }
            }
            "os.chmod" if a.len() == 2 && kw.is_empty() => {
                if self.fs.pinned(&p) {
                    return Err("PermissionError: immutable snapshot".into());
                }
                let inherited = self.fs.dirs.get(&p).copied().unwrap_or(0) & SETGID;
                let m = mode(&a[1], inherited)?;
                self.fs.restore(&p)?;
                if let Some(f) = self.fs.files.get_mut(&p) {
                    if f.0 & 0o200 == 0 && !self.fs.created.contains(&p) {
                        return Err("PermissionError: read-only workspace file".into());
                    }
                    f.0 = m;
                    self.fs.dirty.insert(p);
                } else if self.fs.new_dirs.contains_key(&p) {
                    self.fs.dirs.insert(p.clone(), m);
                    self.fs.new_dirs.insert(p, m);
                } else if let Some(existing) = self.fs.dirs.get(&p) {
                    if *existing == m {
                        return Ok(Nil);
                    }
                    return Err("NotImplementedError: chmod existing directory".into());
                } else {
                    return Err("FileNotFoundError".into());
                }
            }
            "os.mkdir" | "os.makedirs" | "mkdir" => {
                let positional = |i: usize, name: &str, kw: &mut Kw| -> Option<V> {
                    if let Some(x) = a.get(i) {
                        Some(x.clone())
                    } else {
                        kw.remove(name)
                    }
                };
                let m = positional(1, "mode", &mut kw)
                    .as_ref()
                    .map(|v| mode(v, 0))
                    .transpose()?
                    .unwrap_or(0o777);
                let parents = if n == "mkdir" {
                    positional(2, "parents", &mut kw).is_some_and(|v| self.truth(&v))
                } else {
                    n == "os.makedirs"
                };
                let max = match n {
                    "os.mkdir" => 2,
                    "mkdir" => 4,
                    _ => 3,
                };
                let ok = n != "os.mkdir"
                    && positional(max - 1, "exist_ok", &mut kw).is_some_and(|v| self.truth(&v));
                if !kw.is_empty() || a.len() > max {
                    return Err("TypeError: mkdir arguments".into());
                }
                self.fs.make_dirs(&p, m, parents, ok)?
            }
            _ => return Err(format!("NotImplementedError: {n} arguments").into()),
        }
        Ok(Nil)
    }
    pub fn path_method(&mut self, name: &str, n: &str, mut a: Vec<V>, mut kw: Kw) -> R<V> {
        if n == "relative_to" && a.len() == 1 && kw.is_empty() {
            let base = lexical(a[0].filename()?)?;
            let base = base.filename()?;
            return if base == "." && !name.starts_with('/') {
                lexical(name)
            } else {
                lexical(child(name, base).ok_or("ValueError: not a relative path")?)
            };
        }
        if n == "as_posix" && a.is_empty() && kw.is_empty() {
            return Ok(V::text(name));
        }
        if matches!(n, "mkdir" | "unlink" | "rmdir" | "chmod" | "open") {
            a.insert(0, V::text(name));
            return match n {
                "open" => self.builtin("open", a, kw),
                "mkdir" => self.path_call("mkdir", a, kw),
                _ => self.path_call(&format!("os.{n}"), a, kw),
            };
        }
        let p = self.fs.path(name)?;
        if matches!(n, "write_text" | "read_text") {
            let count = usize::from(n == "write_text");
            let encoding = if a.len() == count + 1 {
                a.pop()
            } else {
                kw.remove("encoding")
            };
            if encoding.as_ref().is_some_and(|e| {
                !matches!(e, Nil) && !matches!(e.string(), Ok("utf8" | "utf-8" | "UTF-8"))
            }) {
                return Err("LookupError: encoding".into());
            }
        }
        if !kw.is_empty() {
            return Err(format!("TypeError: Path.{n} keywords").into());
        }
        Ok(match (n, a.as_slice()) {
            ("read_text", []) => V::text(
                core::str::from_utf8(self.fs.read(&p)?)
                    .map_err(|_| "UnicodeDecodeError")?
                    .replace("\r\n", "\n")
                    .replace('\r', "\n"),
            ),
            ("read_bytes", []) => Bytes(self.fs.read(&p)?.into()),
            ("write_text", [S(text)]) => {
                self.fs.write(&p, text.as_bytes(), 0, true)?;
                I(text.chars().count() as i64)
            }
            ("write_bytes", [Bytes(b)]) => {
                self.fs.write(&p, b, 0, true)?;
                I(b.len() as i64)
            }
            ("is_dir", []) => B(self.fs.dirs.contains_key(&p)),
            ("is_file", []) => B(self.fs.is_file(&p)),
            ("exists", []) => B(self.fs.is_file(&p) || self.fs.dirs.contains_key(&p)),
            ("resolve", []) => lexical(&p)?,
            ("rglob", [S(pattern)])
                if pattern.as_ref() == "*"
                    || pattern.starts_with("*.")
                        && !pattern[1..].contains(['*', '?', '[', '/']) =>
            {
                let mut out = vec![];
                for f in self.fs.tree(&p)? {
                    if !f.ends_with(&pattern[1..]) {
                        continue;
                    }
                    self.tick()?;
                    out.push(join(name, child(&f, &p).unwrap())?);
                }
                self.list(out)?
            }
            _ => return Err(format!("NotImplementedError: Path.{n} arguments").into()),
        })
    }
}
