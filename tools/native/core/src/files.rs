//! Directory walks use immediate children and a bounded work list. Never follow
//! names returned by a provider outside their own parent.
use super::*;
mod find;
mod stat;

// English ASCII names compare on the base letters and digits first. Case
// and punctuation only break ties. Keep byte order for the C locale. The
// comparison has no locale tables for accented or non-Latin characters.
fn english_name(left: &str, right: &str) -> core::cmp::Ordering {
    fn significant(b: &u8) -> bool {
        b.is_ascii_alphanumeric() || *b == b'$' || !b.is_ascii()
    }
    let primary = |b: u8| b.to_ascii_lowercase();
    let case = |b: u8| b.is_ascii_uppercase();
    left.bytes()
        .filter(significant)
        .map(primary)
        .cmp(right.bytes().filter(significant).map(primary))
        .then_with(|| {
            left.bytes()
                .filter(significant)
                .map(case)
                .cmp(right.bytes().filter(significant).map(case))
        })
        .then_with(|| {
            // A punctuation mark before the next letter sorts before the
            // unadorned letter, while a suffix follows the shorter name.
            let weight = |b: u8| (!b.is_ascii_punctuation() || b == b'$', b);
            left.bytes().map(weight).cmp(right.bytes().map(weight))
        })
}

pub(super) fn sort_names(env: &BTreeMap<String, String>, names: &mut [String]) {
    let locale = ["LC_ALL", "LC_COLLATE", "LANG"]
        .iter()
        .find_map(|key| env.get(*key).filter(|v| !v.is_empty()));
    if locale.is_some_and(|s| s.split('.').next() == Some("en_US")) {
        names.sort_by(|a, b| english_name(a, b));
    } else {
        names.sort();
    }
}
fn matches(pattern: &str, name: &str) -> bool {
    matches_quoted(pattern, name, &[])
}
fn matches_quoted(pattern: &str, name: &str, quoted: &[u8]) -> bool {
    let (p, s) = (pattern.as_bytes(), name.as_bytes());
    let (mut i, mut j, mut star, mut start) = (0, 0, None, 0);
    let active = |k: usize| quoted.get(k) != Some(&1);
    while j < s.len() {
        if p.get(i) == Some(&b'*') && active(i) {
            i += 1;
            star = Some(i);
            start = j;
        } else if p.get(i) == Some(&s[j]) || (p.get(i) == Some(&b'?') && active(i)) {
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
    (i..p.len()).all(|k| p[k] == b'*' && active(k))
}
struct Node {
    display: String,
    path: String,
    info: Stat,
    depth: usize,
}
impl Context<'_> {
    pub(super) fn list_names(&mut self, args: &[String]) -> Result<Output> {
        let (mut long, mut all, mut almost, mut no_walk, mut options) =
            (false, false, false, false, true);
        let mut paths = Vec::new();
        for arg in args {
            if options && arg == "--" {
                options = false;
            } else if options && arg.starts_with('-') && arg.len() > 1 {
                for c in arg[1..].chars() {
                    match c {
                        'l' => long = true,
                        '1' => long = false,
                        'a' => all = true,
                        'A' => almost = true,
                        'd' => no_walk = true,
                        _ => return Err("unsupported ls option".into()),
                    }
                }
            } else {
                paths.push(arg.clone());
            }
        }
        if paths.is_empty() {
            paths.push(".".into());
        }
        sort_names(&self.session.env, &mut paths);
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        for name in &paths {
            let path = self.path(name)?;
            let info = self.info(&path)?;
            if info.dir && !no_walk {
                if info.mode & 0o400 == 0 || (long && info.mode & 0o100 == 0) {
                    return Err(format!("{name}: Permission denied"));
                }
                dirs.push((name, path));
            } else {
                files.push((name.clone(), path, info));
            }
        }
        let mut out = Vec::new();
        let now = self.fs.unix_time();
        let mut proof = if long {
            self.fs.dispatch_log().and_then(|log| log.listing())
        } else {
            None
        };
        type Entries = Vec<(String, String, Stat)>;
        let mut print = |entries: Entries, root: Option<(&str, &str)>| -> Result<()> {
            if let Some((root, _)) = root {
                if paths.len() > 1 {
                    if !out.is_empty() {
                        out.push(b'\n');
                    }
                    out.extend(format!("{root}:\n").bytes());
                }
                if long {
                    let blocks: u128 = entries.iter().map(|(_, _, s)| s.blocks()).sum();
                    #[cfg(feature = "observation")]
                    if let Some(log) = self.fs.observation() {
                        log.record(
                            "total",
                            serde_json::json!({"operand":root,"entries":entries.len(),
                            "blocks":blocks as u64,"block_bytes":512,"unit_bytes":1024,
                            "total":blocks.div_ceil(2) as u64}),
                        );
                    }
                    out.extend(format!("total {}\n", blocks.div_ceil(2)).bytes());
                }
            }
            for (name, path, st) in entries {
                if self.fs.cancelled() {
                    return Err("cancelled".into());
                }
                if long {
                    out.push(if st.dir { b'd' } else { b'-' });
                    for (i, c) in b"rwxrwxrwx".iter().enumerate() {
                        let on = st.mode & (256 >> i) != 0;
                        out.push(match i {
                            2 if st.mode & 0o4000 != 0 => {
                                if on {
                                    b's'
                                } else {
                                    b'S'
                                }
                            }
                            5 if st.mode & 0o2000 != 0 => {
                                if on {
                                    b's'
                                } else {
                                    b'S'
                                }
                            }
                            8 if st.mode & 0o1000 != 0 => {
                                if on {
                                    b't'
                                } else {
                                    b'T'
                                }
                            }
                            _ => {
                                if on {
                                    *c
                                } else {
                                    b'-'
                                }
                            }
                        });
                    }
                    // As in the guest stat interface, a private directory has
                    // one 4096-byte block and the guest account owns the view.
                    let size = st.size();
                    let modified = self.fs.modified(&path)?;
                    let (time, format) = clock::listing(modified, now)?;
                    let links = Stat::LINKS;
                    let owner = Stat::OWNER;
                    #[cfg(feature = "observation")]
                    if let Some(log) = self.fs.observation() {
                        log.record(
                            "listing",
                            serde_json::json!({"name":name,"path":path,
                            "modified":modified,"now":now,"display_time":time,"owner":owner,
                            "group":owner,"links":links,"mode":st.mode,"size":size,
                            "blocks":st.blocks() as u64,"directory":st.dir}),
                        );
                    }
                    out.extend(
                        format!("    {links} {owner}    {owner}    {size:>9} {time} ").bytes(),
                    );
                    if st.dir
                        && let Some(proof) = &mut proof
                    {
                        let end = out.len() - 1;
                        proof.directory(
                            root.map(|(_, p)| p),
                            &name,
                            &path,
                            st.mode,
                            modified,
                            format,
                            end - time.len()..end,
                        );
                    }
                }
                out.extend(name.bytes());
                out.push(b'\n');
                if out.len() > MAX_BYTES {
                    return Err("output limit".into());
                }
            }
            Ok(())
        };
        print(files, None)?;
        for (root, path) in dirs {
            let mut names = self.fs.list(&path)?;
            if all {
                names.extend([".".into(), "..".into()]);
            } else if !almost {
                names.retain(|n| !n.starts_with('.'));
            }
            sort_names(&self.session.env, &mut names);
            let mut entries = Vec::new();
            for name in names {
                if name.is_empty() || name.contains('/') {
                    return Err("invalid child".into());
                }
                let p = resolve(&path, &name)?;
                let s = self.info(&p)?;
                entries.push((name, p, s));
            }
            print(entries, Some((root, &path)))?;
        }
        if let Some(proof) = proof
            && let Some(log) = self.fs.dispatch_log()
        {
            log.listed(proof, now, &out);
        }
        Ok(Output::bytes(out))
    }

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
                sort_names(&self.session.env, &mut names);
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

    pub(super) fn stage_tree(
        &mut self,
        root: &str,
        suffix: &str,
        paths: &mut alloc::collections::BTreeSet<String>,
    ) -> Result<()> {
        for node in self.walk(root, usize::MAX, true)? {
            if node.info.dir || node.path.ends_with(suffix) {
                paths.insert(node.path);
                if paths.len() > MAX_ARGS {
                    return Err("package file limit".into());
                }
            }
        }
        Ok(())
    }
    pub(super) fn glob(&self, p: &str) -> Result<Vec<String>> {
        self.glob_quoted(p, &[])
    }
    pub(super) fn glob_quoted(&self, p: &str, quoted: &[u8]) -> Result<Vec<String>> {
        let active = |offset: usize, part: &str| {
            part.bytes()
                .enumerate()
                .any(|(i, b)| matches!(b, b'*' | b'?') && quoted.get(offset + i) != Some(&1))
        };
        if !active(0, p) {
            return Ok(vec![p.into()]);
        }
        if p.len() > 4096 || p.contains('\0') {
            return Err("invalid path".into());
        }
        // Keep the spelling passed to argv separate from the authorized lookup
        // path. Each component uses the original word's byte mask, even when
        // the preceding directory matched a name of a different length.
        let root = if p.starts_with('/') {
            "/"
        } else {
            &self.session.cwd
        };
        let mut paths = vec![(String::new(), root.to_string())];
        let mut offset = 0;
        let mut remaining = 4096usize;
        for part in p.split_inclusive('/') {
            let pattern = part.trim_end_matches('/');
            let directory = part.ends_with('/');
            let wildcard = active(offset, pattern);
            let mask = quoted.get(offset..).unwrap_or_default();
            offset += part.len();
            let mut next = Vec::new();
            let mut size = 0;
            for (prefix, parent) in paths {
                if self.fs.cancelled() || self.fs.interrupted() {
                    return Err("cancelled".into());
                }
                let required = if wildcard { 0o500 } else { 0o100 };
                if !self
                    .fs
                    .stat(&parent)?
                    .is_some_and(|s| s.dir && s.mode & required == required)
                {
                    continue;
                }
                let mut visit = |name: &str| -> Result<()> {
                    remaining = remaining.checked_sub(1).ok_or("wildcard limit")?;
                    if wildcard {
                        if name.contains('/')
                            || name.contains('\0')
                            || matches!(name, "" | "." | "..")
                        {
                            return Err("invalid child".into());
                        }
                        if (name.starts_with('.') && !pattern.starts_with('.'))
                            || !matches_quoted(pattern, name, mask)
                        {
                            return Ok(());
                        }
                    }
                    let path = if name.is_empty() {
                        parent.clone()
                    } else {
                        resolve(&parent, name)?
                    };
                    if (directory || !wildcard)
                        && !self.fs.stat(&path)?.is_some_and(|s| !directory || s.dir)
                    {
                        return Ok(());
                    }
                    size += prefix.len() + name.len() + usize::from(directory);
                    if next.len() >= MAX_ARGS || size > MAX_BYTES {
                        return Err("wildcard limit".into());
                    }
                    let slash = if directory { "/" } else { "" };
                    next.push((format!("{prefix}{name}{slash}"), path));
                    Ok(())
                };
                if wildcard {
                    for name in self.fs.list(&parent)? {
                        visit(&name)?;
                    }
                } else {
                    visit(pattern)?;
                }
            }
            if next.is_empty() {
                return Ok(vec![p.into()]);
            }
            paths = next;
        }
        let mut matches: Vec<_> = paths.into_iter().map(|(name, _)| name).collect();
        sort_names(&self.session.env, &mut matches);
        Ok(matches)
    }

    pub(super) fn files(&mut self, name: &str, a: &[String]) -> Result<Output> {
        let mut out = vec![];
        match name {
            "stat" => return self.stat_files(a),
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
                        self.fs.write_owned(&target, data, mode)?;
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
                let (mut flag, mut hidden, mut report, mut depth) =
                    (false, false, true, usize::MAX);
                let mut operands = a;
                while let [word, rest @ ..] = operands {
                    match word.as_str() {
                        "--" => {
                            operands = rest;
                            break;
                        }
                        "--noreport" => report = false,
                        "-L" => {
                            let Some((level, more)) = rest.split_first() else {
                                return Err("tree: missing level".into());
                            };
                            depth = level
                                .parse()
                                .ok()
                                .filter(|n| *n > 0)
                                .ok_or("tree: invalid level")?;
                            operands = more;
                            continue;
                        }
                        s if s.starts_with('-') && s.len() > 1 => {
                            for c in s[1..].chars() {
                                match c {
                                    'F' => flag = true,
                                    'a' => hidden = true,
                                    _ => return Err("unsupported tree option".into()),
                                }
                            }
                        }
                        _ => break,
                    }
                    operands = rest;
                }
                let (mut dirs, mut files) = (0, 0);
                let mut status = 0;
                for root in operands
                    .iter()
                    .map(String::as_str)
                    .chain(operands.is_empty().then_some("."))
                {
                    let path = self.path(root)?;
                    let info = self.fs.stat(&path)?;
                    if !info.is_some_and(|s| s.dir) {
                        out.extend(root.bytes());
                        if let Some(file) = info {
                            files += 1;
                            if flag && file.mode & 0o111 != 0 {
                                out.push(b'*')
                            }
                        } else {
                            status = 2;
                        }
                        out.extend(b"  [error opening dir]\n");
                        continue;
                    }
                    let nodes = self.walk(root, depth, hidden)?;
                    dirs += usize::from(nodes.len() > 1);
                    let mut last = BTreeMap::new();
                    for (i, n) in nodes.iter().enumerate().skip(1) {
                        last.insert(parent(&n.path), i);
                    }
                    let mut more = vec![];
                    for (i, n) in nodes.iter().enumerate() {
                        if i == 0 {
                            out.extend(root.bytes());
                            if flag {
                                out.push(b'/')
                            }
                            out.push(b'\n');
                            continue;
                        }
                        more.truncate(n.depth - 1);
                        for &m in &more {
                            out.extend(if m { "│\u{a0}\u{a0} " } else { "    " }.bytes())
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
                if report {
                    out.extend(
                        format!(
                            "\n{dirs} director{}, {files} file{}\n",
                            if dirs == 1 { "y" } else { "ies" },
                            if files == 1 { "" } else { "s" }
                        )
                        .bytes(),
                    );
                }
                return Ok(Output {
                    status,
                    stdout: out,
                    stderr: vec![],
                });
            }
            "find" => return find::run(self, a),
            "view_image" => {
                let (file, metadata) = match a {
                    [file] => (file, false),
                    [opt, end, file] if opt == "--metadata" && end == "--" => (file, true),
                    _ => return Err("expected image path".into()),
                };
                out = image::view(self.read(&self.path(file)?)?, metadata)?;
            }
            _ => return Err("unsupported file operation".into()),
        }
        Ok(Output::bytes(out))
    }
}
