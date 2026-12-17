//! Directory walks use immediate children and a bounded work list. Never follow
//! names returned by a provider outside their own parent.
use super::*;
fn matches(pattern: &str, name: &str) -> bool {
    let (p, s) = (pattern.as_bytes(), name.as_bytes());
    let (mut i, mut j, mut star, mut start) = (0, 0, None, 0);
    while j < s.len() {
        if p.get(i) == Some(&b'*') {
            i += 1;
            star = Some(i);
            start = j;
        } else if p.get(i) == Some(&s[j]) || p.get(i) == Some(&b'?') {
            i += 1;
            j += 1
        } else if let Some(next) = star {
            i = next;
            start += 1;
            j = start
        } else {
            return false;
        }
    }
    p[i..].iter().all(|c| *c == b'*')
}
struct Node {
    display: String,
    path: String,
    info: Stat,
    depth: usize,
}
impl Context<'_> {
    fn walk(&mut self, name: &str, max: usize, hidden: bool) -> Result<Vec<Node>> {
        let root = self.path(name)?;
        let mut next = vec![(name.to_string(), root, 0)];
        let mut out = Vec::new();
        let mut size = 0;
        while let Some((display, path, depth)) = next.pop() {
            if self.fs.cancelled() {
                return Err("cancelled".into());
            }
            if self.left == 0 {
                return Err("walk limit".into());
            }
            self.left -= 1;
            let info = self.info(&path)?;
            if info.dir && depth < max {
                if info.mode & 0o500 != 0o500 {
                    return Err(format!("{display}: Permission denied"));
                }
                let mut names = self.fs.list(&path)?;
                names.sort();
                if names.len() + next.len() > self.left {
                    return Err("walk limit".into());
                }
                for child in names.into_iter().rev() {
                    if child.contains('/') || matches!(child.as_str(), "" | "." | "..") {
                        return Err("invalid child".into());
                    }
                    if !hidden && child.starts_with('.') {
                        continue;
                    }
                    size += display.len() + path.len() + 2 * (child.len() + 1);
                    if size > MAX_BYTES {
                        return Err("path limit".into());
                    }
                    let full = resolve(&path, &child)?;
                    next.push((
                        format!("{}/{child}", display.trim_end_matches('/')),
                        full,
                        depth + 1,
                    ))
                }
            }
            out.push(Node {
                display,
                path,
                info,
                depth,
            })
        }
        Ok(out)
    }

    pub(super) fn glob(&self, p: &str) -> Result<Vec<String>> {
        let (prefix, pattern) = p
            .rsplit_once('/')
            .map_or(("", p), |(d, s)| (&p[..d.len() + 1], s));
        if !pattern.contains(['*', '?']) {
            return Ok(vec![p.into()]);
        }
        let parent = self.path(if prefix.is_empty() { "." } else { prefix })?;
        if self.info(&parent)?.mode & 0o500 != 0o500 {
            return Err(format!("{parent}: Permission denied"));
        }
        let mut paths = vec![];
        let mut size = 0;
        for name in self.fs.list(&parent)? {
            if (pattern.starts_with('.') || !name.starts_with('.')) && matches(pattern, &name) {
                size += name.len() + prefix.len();
                if paths.len() >= MAX_ARGS || size > MAX_BYTES {
                    return Err("wildcard limit".into());
                }
                paths.push(format!("{prefix}{name}"));
            }
        }
        if paths.is_empty() {
            paths.push(p.into())
        }
        paths.sort();
        Ok(paths)
    }

    pub(super) fn files(&mut self, name: &str, a: &[String]) -> Result<Output> {
        let mut out = vec![];
        match name {
            "cp" | "mv" => {
                let mut preserve = false;
                let mut args = a;
                while let [flag, tail @ ..] = args {
                    if !flag.starts_with('-') {
                        break;
                    }
                    args = tail;
                    match flag.as_str() {
                        "--" => break,
                        "-f" => {}
                        "-p" if name == "cp" => preserve = true,
                        _ => return Err("unsupported copy option".into()),
                    }
                }
                let Some((dest, sources)) = args.split_last() else {
                    return Err("missing destination".into());
                };
                let dest = self.path(dest)?;
                let dir = self.fs.stat(&dest)?.is_some_and(|s| s.dir);
                if sources.is_empty() || sources.len() > 1 && !dir {
                    return Err("invalid destination".into());
                }
                for f in sources {
                    let src = self.path(f)?;
                    let target = if dir {
                        self.path(&resolve(&dest, src.rsplit('/').next().unwrap())?)?
                    } else {
                        dest.clone()
                    };
                    if src == target || src == "/" {
                        return Err("same file or invalid source".into());
                    }
                    let info = self.info(&src)?;
                    if name == "mv" {
                        self.writable(&src)?;
                        self.writable(&target)?;
                        self.fs.rename(&src, &target)?;
                    } else {
                        let data = self.read(&src)?;
                        let old = self.fs.stat(&target)?;
                        if old.is_some_and(|s| s.dir || s.mode & 0o200 == 0) {
                            return Err("destination not writable".into());
                        }
                        if old.is_none() {
                            self.writable(&target)?
                        }
                        let mode = if preserve {
                            info.mode & 0o777
                        } else {
                            old.map_or(info.mode & 0o777 & !self.session.umask, |s| s.mode)
                        };
                        self.fs.write(&target, &data, mode)?;
                    }
                }
            }
            "rm" | "rmdir" => {
                let (mut force, mut recursive, mut args) = (false, false, a);
                while let [flag, tail @ ..] = args {
                    if !flag.starts_with('-') {
                        break;
                    }
                    args = tail;
                    if flag == "--" {
                        break;
                    }
                    for c in flag[1..].chars() {
                        match c {
                            'f' if name == "rm" => force = true,
                            'r' | 'R' if name == "rm" => recursive = true,
                            _ => return Err("invalid removal option".into()),
                        }
                    }
                }
                if args.is_empty() && !force {
                    return Err("missing operand".into());
                }
                for f in args {
                    if matches!(
                        f.trim_end_matches('/').rsplit('/').next(),
                        Some("." | ".." | "")
                    ) {
                        return Err("protected path".into());
                    }
                    let p = self.path(f)?;
                    let Some(st) = self.fs.stat(&p)? else {
                        if force {
                            continue;
                        }
                        return Err(format!("{p}: missing"));
                    };
                    if st.dir && !recursive && name == "rm" || !st.dir && name == "rmdir" {
                        return Err("wrong file type".into());
                    }
                    if st.dir && !recursive && !self.fs.list(&p)?.is_empty() {
                        return Err("directory not empty".into());
                    }
                    for n in self
                        .walk(f, if recursive { usize::MAX } else { 0 }, true)?
                        .into_iter()
                        .rev()
                    {
                        self.writable(&n.path)?;
                        self.fs.remove(&n.path)?;
                    }
                }
            }
            "touch" => {
                if a.is_empty() {
                    return Err("missing path".into());
                }
                for s in a {
                    let p = self.path(s)?;
                    match self.fs.stat(&p)? {
                        Some(_) => self.fs.touch(&p)?,
                        None => self.write(&p, &[], false)?,
                    }
                }
            }
            "tree" => {
                if matches!(a,[s] if s=="--version") {
                    return Ok(Output::bytes(b"tree (wagent-native-core) 0.1.0\n".to_vec()));
                }
                let flag = a.first().is_some_and(|s| s == "-F");
                let operands = &a[usize::from(flag)..];
                let (mut dirs, mut files) = (0, 0);
                for root in operands
                    .iter()
                    .map(String::as_str)
                    .chain(operands.is_empty().then_some("."))
                {
                    if root.starts_with('-') {
                        return Err("unsupported tree option".into());
                    }
                    let nodes = self.walk(root, usize::MAX, false)?;
                    let mut last = BTreeMap::new();
                    for (i, n) in nodes.iter().enumerate().skip(1) {
                        last.insert(parent(&n.path), i);
                    }
                    let mut more = vec![];
                    for (i, n) in nodes.iter().enumerate() {
                        if i == 0 {
                            out.extend(root.bytes());
                            out.push(b'\n');
                            continue;
                        }
                        more.truncate(n.depth - 1);
                        for &m in &more {
                            out.extend(if m { "│   " } else { "    " }.bytes())
                        }
                        let branch = last[parent(&n.path)] != i;
                        more.push(branch);
                        out.extend(if branch { "├── " } else { "└── " }.bytes());
                        out.extend(n.path.rsplit('/').next().unwrap().bytes());
                        if n.info.dir {
                            dirs += 1;
                            if flag {
                                out.push(b'/')
                            }
                        } else {
                            files += 1;
                            if flag && n.info.mode & 0o111 != 0 {
                                out.push(b'*')
                            }
                        }
                        out.push(b'\n');
                        if out.len() > MAX_BYTES {
                            return Err("output limit".into());
                        }
                    }
                }
                out.extend(
                    format!(
                        "\n{dirs} director{}, {files} file{}\n",
                        if dirs == 1 { "y" } else { "ies" },
                        if files == 1 { "" } else { "s" }
                    )
                    .bytes(),
                )
            }
            "find" => {
                let n = a
                    .iter()
                    .take_while(|s| !s.starts_with('-') && *s != "!")
                    .count();
                let expr = &a[n..];
                let max = expr
                    .iter()
                    .position(|s| s == "-maxdepth")
                    .map(|i| {
                        expr.get(i + 1)
                            .and_then(|s| s.parse().ok())
                            .ok_or("invalid depth")
                    })
                    .transpose()?
                    .unwrap_or(usize::MAX);
                for root in a[..n]
                    .iter()
                    .map(String::as_str)
                    .chain((n == 0).then_some("."))
                {
                    for node in self.walk(root, max, true)? {
                        if predicate(expr, &node)? {
                            out.extend(node.display.bytes());
                            out.push(b'\n');
                        }
                        if out.len() > MAX_BYTES {
                            return Err("output limit".into());
                        }
                    }
                }
            }
            "view_image" => {
                let [file] = a else {
                    return Err("expected image path".into());
                };
                out = self.read(&self.path(file)?)?;
                // Return the original image for the caller's image renderer.
                if !((out.starts_with(b"\x89PNG\r\n\x1a\n")
                    && out.get(12..16) == Some(b"IHDR")
                    && out.ends_with(b"IEND\xaeB`\x82"))
                    || (out.starts_with(b"\xff\xd8\xff") && out.ends_with(b"\xff\xd9")))
                {
                    return Err("expected PNG or JPEG".into());
                }
            }
            _ => return Err("unsupported file operation".into()),
        }
        Ok(Output::bytes(out))
    }
}
fn predicate(expr: &[String], n: &Node) -> Result<bool> {
    let mut it = expr.iter();
    let (mut yes, mut group, mut invert) = (false, true, false);
    while let Some(tok) = it.next() {
        let val = match tok.as_str() {
            "-not" | "!" => {
                invert = !invert;
                continue;
            }
            "-or" | "-o" => {
                yes |= group;
                group = true;
                continue;
            }
            "-a" | "-and" | "-print" => continue,
            "-maxdepth" => {
                it.next().ok_or("missing depth")?;
                continue;
            }
            "-mindepth" => {
                n.depth
                    >= it
                        .next()
                        .and_then(|s| s.parse().ok())
                        .ok_or("invalid depth")?
            }
            "-type" => match it.next().map(String::as_str) {
                Some("f") => !n.info.dir,
                Some("d") => n.info.dir,
                _ => return Err("unsupported type".into()),
            },
            "-size" => {
                let arg = it.next().ok_or("missing size")?;
                let value = arg.trim_start_matches(['+', '-']);
                let (count, scale) = match value.as_bytes().last() {
                    Some(b'c') => (&value[..value.len() - 1], 1),
                    Some(b'k') => (&value[..value.len() - 1], 1024),
                    Some(b'M') => (&value[..value.len() - 1], 1024 * 1024),
                    _ => (value, 512),
                };
                let size = count.parse::<usize>().map_err(|_| "invalid size")?;
                let actual = n.info.len.div_ceil(scale);
                if arg.starts_with('+') {
                    actual > size
                } else if arg.starts_with('-') {
                    actual < size
                } else {
                    actual == size
                }
            }
            "-perm" => {
                n.info.mode & 0o7777
                    == u16::from_str_radix(it.next().ok_or("missing mode")?, 8)
                        .map_err(|_| "invalid mode")?
            }
            "-name" | "-path" => matches(
                it.next().ok_or("missing pattern")?,
                if tok == "-name" {
                    n.path.rsplit('/').next().unwrap()
                } else {
                    &n.display
                },
            ),
            _ => return Err(format!("unsupported predicate {tok}")),
        };
        group &= val ^ invert;
        invert = false;
    }
    if invert {
        return Err("missing predicate".into());
    }
    Ok(group || yes)
}
