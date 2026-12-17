use super::*;
const DEFAULT_PATH: &str = "/usr/bin:/bin:/native/bin";
fn builtin(s: &str) -> bool {
    matches!(
        s,
        "echo"
            | "printf"
            | "test"
            | "true"
            | "false"
            | "pwd"
            | "["
            | "umask"
            | "cd"
            | "export"
            | "set"
            | "unset"
            | "exit"
            | "."
            | "source"
            | "command"
            | "wait"
            | "shift"
            | "read"
            | "kill"
            | "jobs"
            | ":"
    )
}
// Keep the minimal system tools and the optional native inspection and
// transfer tools in separate installation directories. PATH, explicit paths,
// command -v and which all consult one catalog.
fn installed(dir: &str, name: &str) -> bool {
    if name.contains('/') || (!owns(name) && packages::package(name).is_none()) {
        return false;
    }
    match name {
        "file" | "write_file" | "view_image" => dir == "/native/bin",
        "cd" | "umask" | "export" | "set" | "unset" | "exit" | "." | "source" | "command"
        | "wait" | "shift" | "read" | "jobs" | ":" => false,
        _ => matches!(dir, "/usr/bin" | "/bin"),
    }
}
pub(super) fn owns(cmd: &str) -> bool {
    matches!(
        cmd.rsplit('/').next().unwrap(),
        "sh" | "bash"
            | "echo"
            | "printf"
            | "pwd"
            | "date"
            | "sleep"
            | "wait"
            | "shift"
            | "read"
            | "kill"
            | "jobs"
            | "ps"
            | "cd"
            | "true"
            | "false"
            | ":"
            | "exit"
            | "cat"
            | "chmod"
            | "ls"
            | "mkdir"
            | "set"
            | "rm"
            | "rmdir"
            | "touch"
            | "mv"
            | "cp"
            | "find"
            | "tree"
            | "source"
            | "."
            | "which"
            | "command"
            | "umask"
            | "view_image"
            | "test"
            | "["
            | "write_file"
            | "file"
            | "export"
            | "unset"
    )
}
fn symbolic(arg: &str, mode: u16, dir: bool, mask: u16) -> Result<u16> {
    if let Ok(n) = u16::from_str_radix(arg, 8) {
        return (n <= 0o7777)
            .then_some(n)
            .ok_or_else(|| "invalid mode".into());
    }
    let mut m = mode;
    for part in arg.split(',') {
        let i = part.find(['+', '-', '=']).ok_or("invalid mode")?;
        let mut who = 0;
        for c in part[..i].chars() {
            who |= match c {
                'a' => 0o777,
                'u' => 0o700,
                'g' => 0o070,
                'o' => 7,
                _ => return Err("invalid mode".into()),
            }
        }
        if who == 0 {
            who = 0o777 & !mask
        }
        let mut bits = 0;
        for c in part[i + 1..].chars() {
            bits |= match c {
                'r' => 0o444,
                'w' => 0o222,
                'x' => 0o111,
                'X' if dir || m & 0o111 != 0 => 0o111,
                'X' => 0,
                _ => return Err("invalid mode".into()),
            }
        }
        m = match part.as_bytes()[i] {
            b'+' => m | (who & bits),
            b'-' => m & !(who & bits),
            _ => m & !who | bits & who,
        };
    }
    Ok(m)
}
fn print(args: &[String]) -> Result<Vec<u8>> {
    let mut out = String::new();
    let Some(fmt) = args.first() else {
        return Err("missing format".into());
    };
    let mut values = args[1..].iter();
    loop {
        let before = values.len();
        let mut cs = fmt.chars();
        while let Some(c) = cs.next() {
            match c {
                '\\' => match cs.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some('\\') => out.push('\\'),
                    Some(c) => {
                        out.push('\\');
                        out.push(c)
                    }
                    None => out.push('\\'),
                },
                '%' => match cs.next() {
                    Some('%') => out.push('%'),
                    Some('s') => out.push_str(values.next().map_or("", String::as_str)),
                    Some('d') => out.push_str(
                        &values
                            .next()
                            .map_or("0", String::as_str)
                            .parse::<i64>()
                            .map_err(|_| "invalid integer")?
                            .to_string(),
                    ),
                    _ => return Err("unsupported format".into()),
                },
                _ => out.push(c),
            }
            if out.len() > MAX_BYTES {
                return Err("output limit".into());
            }
        }
        if before == values.len() || values.len() == 0 {
            break;
        }
    }
    Ok(out.into_bytes())
}
impl Context<'_> {
    fn test(&self, args: &[String]) -> Result<bool> {
        Ok(match args {
            [] => false,
            [s] => !s.is_empty(),
            [flag, s] if flag == "-z" => s.is_empty(),
            [flag, s] if flag == "-n" => !s.is_empty(),
            [flag, s] => {
                let Some(f) = self.fs.stat(&self.path(s)?)? else {
                    return Ok(false);
                };
                match flag.as_str() {
                    "-d" => f.dir,
                    "-f" => !f.dir,
                    "-e" => true,
                    "-s" => f.len != 0,
                    "-x" => f.mode & 0o100 != 0,
                    "-w" => f.mode & 0o200 != 0,
                    "-r" => f.mode & 0o400 != 0,
                    _ => return Err("invalid file test".into()),
                }
            }
            [a, op, b] => match op.as_str() {
                "=" | "==" => a == b,
                "!=" => a != b,
                "-eq" | "-ne" | "-gt" | "-ge" | "-lt" | "-le" => {
                    let a = a.parse::<i64>().map_err(|_| "invalid integer")?;
                    let b = b.parse::<i64>().map_err(|_| "invalid integer")?;
                    match op.as_str() {
                        "-eq" => a == b,
                        "-ne" => a != b,
                        "-gt" => a > b,
                        "-ge" => a >= b,
                        "-lt" => a < b,
                        _ => a <= b,
                    }
                }
                _ => return Err("invalid comparison".into()),
            },
            _ => return Err("invalid test".into()),
        })
    }
    fn script_file(
        &mut self,
        name: &str,
        args: &[String],
        stdin: &[u8],
        exec: bool,
    ) -> Result<Output> {
        let path = self.path(name)?;
        let Some(info) = self.fs.stat(&path)? else {
            return Ok(Output::error(
                127,
                format!("{name}: No such file or directory"),
            ));
        };
        if exec && (info.mode & 0o100 == 0 || info.dir) {
            return Ok(Output::error(126, format!("{name}: Permission denied")));
        }
        let bytes = self.read(&path)?;
        if exec && wagent_native_build::is_executable(&bytes) {
            return self.native_executable(path, bytes, args, stdin);
        }
        if bytes.starts_with(b"\x7fELF") || bytes.contains(&0) {
            return Ok(Output::error(126, "binary execution prohibited"));
        }
        let source = core::str::from_utf8(&bytes).map_err(|_| "not a text script")?;
        if exec
            && let Some(line) = source.strip_prefix("#!").and_then(|s| s.lines().next())
            && !matches!(
                line.trim(),
                "/bin/sh" | "/bin/bash" | "/usr/bin/env bash" | "/usr/bin/env sh"
            )
        {
            return Ok(Output::error(126, "unsupported interpreter"));
        }
        self.subshell(name, args, source, stdin)
    }
    fn subshell(
        &mut self,
        zero: &str,
        args: &[String],
        source: &str,
        stdin: &[u8],
    ) -> Result<Output> {
        let old = self.session.clone();
        self.session.positional = vec![zero.into()];
        self.session.positional.extend_from_slice(args);
        self.session.status = 0;
        self.session.errexit = false;
        self.session.pipefail = false;
        self.session.nounset = false;
        self.session.last_pid = None;
        let o = self.script(source, stdin);
        *self.session = old;
        o
    }
    pub(super) fn command(&mut self, argv: &[String], stdin: &[u8]) -> Result<Output> {
        let cmd = &argv[0];
        let a = &argv[1..];
        let name = match cmd.rsplit_once('/') {
            Some((dir, base)) if installed(dir, base) => base,
            Some(_) => return self.script_file(cmd, a, stdin, true),
            None if !builtin(cmd) => {
                let path = self
                    .session
                    .env
                    .get("PATH")
                    .map_or(DEFAULT_PATH, String::as_str);
                let mut present = false;
                for dir in path.split(':') {
                    if installed(dir, cmd) {
                        present = true;
                        break;
                    }
                    let p = resolve(
                        &self.session.cwd,
                        &format!("{}/{cmd}", if dir.is_empty() { "." } else { dir }),
                    )?;
                    if self.path(&p).is_ok()
                        && self
                            .fs
                            .stat(&p)?
                            .is_some_and(|s| !s.dir && s.mode & 0o100 != 0)
                    {
                        return self.script_file(&p, a, stdin, true);
                    }
                }
                if !present {
                    return Ok(Output::error(127, format!("{cmd}: command not found")));
                }
                cmd.as_str()
            }
            None => cmd.as_str(),
        };
        let mut out = vec![];
        match name {
            "sh" | "bash" => match a {
                [flag, src, rest @ ..] if flag == "-c" => {
                    let (zero, args) = rest
                        .split_first()
                        .map_or((name, &[][..]), |(z, a)| (z.as_str(), a));
                    return self.subshell(zero, args, src, stdin);
                }
                [] => {
                    return self.subshell(
                        name,
                        &[],
                        core::str::from_utf8(stdin).map_err(|_| "invalid script")?,
                        &[],
                    );
                }
                [file, args @ ..] => return self.script_file(file, args, stdin, false),
            },
            "true" | ":" => {}
            "wait" => {
                let pid = match a {
                    [] => None,
                    [p] => Some(p.parse().map_err(|_| "wait: invalid pid")?),
                    _ => return Err("wait: expected one pid or none".into()),
                };
                return Ok(self.fs.reap(pid).unwrap_or_else(|e| Output::error(127, e)));
            }
            "kill" => {
                let (sig, ids) = match a {
                    [s, rest @ ..] if s.starts_with('-') => (
                        match s.as_str() {
                            "-0" => 0,
                            "-INT" | "-SIGINT" | "-2" => 2,
                            "-TERM" | "-SIGTERM" | "-15" => 15,
                            _ => return Err("kill: unsupported signal".into()),
                        },
                        rest,
                    ),
                    ids => (15, ids),
                };
                if ids.is_empty() {
                    return Err("kill: missing pid".into());
                }
                for id in ids {
                    self.fs
                        .signal(id.parse().map_err(|_| "kill: invalid pid")?, sig)?;
                }
            }
            "jobs" | "ps" => {
                let long = matches!(a,[f] if name=="ps" && f=="-ef");
                if !long && !a.is_empty() {
                    return Err(format!("{name}: unsupported options"));
                }
                if name == "ps" {
                    out.extend_from_slice(if long {
                        b"UID PID PPID CMD\nworker 1 0 sh\n"
                    } else {
                        b"PID CMD\n1 sh\n"
                    });
                }
                for (pid, cmd, done) in self.fs.processes()? {
                    let line = if name == "jobs" {
                        format!("[{pid}] {} {cmd}\n", if done { "Done" } else { "Running" })
                    } else if long {
                        format!("worker {pid} 1 {cmd}\n")
                    } else {
                        format!("{pid} {cmd}\n")
                    };
                    out.extend_from_slice(line.as_bytes())
                }
            }
            "sleep" => {
                let ns = shell::duration(a)?;
                if ns != 0 {
                    if self.depth != 2 || self.delay.is_none() {
                        return Err("sleep: scheduler required at a command boundary".into());
                    }
                    self.delay = Some(ns);
                }
            }
            "read" => {
                let raw = a.first().is_some_and(|s| s == "-r");
                let names = &a[usize::from(raw)..];
                let key = match names {
                    [] => "REPLY",
                    [k] if shell::ident(k) => k,
                    _ => return Err("read: expected [-r] [name]".into()),
                };
                let line = stdin.split(|&b| b == b'\n').next().unwrap_or_default();
                let line = core::str::from_utf8(line).map_err(|_| "read: invalid text")?;
                let mut chars = line.chars();
                let mut value = String::new();
                while let Some(c) = chars.next() {
                    if !raw && c == '\\' {
                        if let Some(c) = chars.next() {
                            value.push(c)
                        }
                    } else if c != '\0' {
                        value.push(c)
                    }
                }
                if !names.is_empty() {
                    value = value.trim_matches([' ', '\t']).into()
                }
                self.session.env.insert(key.into(), value);
                return Ok(Output {
                    status: i32::from(!stdin.contains(&b'\n')),
                    ..Output::default()
                });
            }
            "shift" => {
                let n = match a {
                    [] => 1,
                    [n] => n.parse::<usize>().map_err(|_| "shift: invalid count")?,
                    _ => return Err("shift: too many arguments".into()),
                };
                if n >= self.session.positional.len() {
                    return Ok(Output {
                        status: 1,
                        ..Output::default()
                    });
                }
                self.session.positional.drain(1..1 + n);
            }
            "set" => {
                let mut it = a.iter();
                if a.is_empty() {
                    return Err("set: expected options".into());
                }
                while let Some(opt) = it.next() {
                    if opt == "--" {
                        self.session.positional.truncate(1);
                        self.session.positional.extend(it.cloned());
                        break;
                    }
                    let on = opt.starts_with('-');
                    if opt.len() < 2 || !on && !opt.starts_with('+') {
                        return Err("set: unsupported arguments".into());
                    }
                    for flag in opt[1..].chars() {
                        match flag {
                            'e' => self.session.errexit = on,
                            'u' => self.session.nounset = on,
                            'o' if it.next().map(String::as_str) == Some("pipefail") => {
                                self.session.pipefail = on
                            }
                            _ => return Err("set: unsupported option".into()),
                        }
                    }
                }
            }
            "rm" | "rmdir" | "touch" | "mv" | "cp" | "find" | "tree" | "view_image" => {
                return self.files(name, a);
            }
            "source" | "." => {
                let [file, args @ ..] = a else {
                    return Err("expected source file".into());
                };
                let src = self.read(&self.path(file)?)?;
                let text = core::str::from_utf8(&src).map_err(|_| "invalid source")?;
                if text.contains('\0') {
                    return Err("binary source rejected".into());
                }
                if args.is_empty() {
                    return self.script(text, stdin);
                }
                let old = self.session.positional.clone();
                self.session.positional.truncate(1);
                self.session.positional.extend_from_slice(args);
                let o = self.script(text, stdin);
                self.session.positional = old;
                return o;
            }
            "umask" => match a {
                [] => out = format!("{:04o}\n", self.session.umask).into_bytes(),
                [value] => {
                    self.session.umask = u16::from_str_radix(value, 8)
                        .ok()
                        .filter(|n| *n <= 0o777)
                        .ok_or("invalid mask")?
                }
                _ => return Err("invalid mask".into()),
            },
            "which" | "command" => {
                let names = if name == "which" {
                    a
                } else if let [option, rest @ ..] = a
                    && option == "-v"
                {
                    rest
                } else if !a.is_empty() {
                    return Ok(self.run(a, stdin));
                } else {
                    return Err("missing command".into());
                };
                let mut status = 0;
                for tool in names {
                    if name == "command" && builtin(tool) {
                        out.extend(format!("{tool}\n").bytes());
                        continue;
                    }
                    let dirs = self
                        .session
                        .env
                        .get("PATH")
                        .map_or(DEFAULT_PATH, String::as_str);
                    let mut found = false;
                    for dir in dirs.split(':') {
                        let p = if tool.contains('/') {
                            self.path(tool)?
                        } else {
                            resolve(
                                &self.session.cwd,
                                &format!("{}/{tool}", if dir.is_empty() { "." } else { dir }),
                            )?
                        };
                        if installed(parent(&p), p.rsplit('/').next().unwrap())
                            || self.path(&p).is_ok()
                                && self
                                    .fs
                                    .stat(&p)?
                                    .is_some_and(|st| !st.dir && st.mode & 0o100 != 0)
                        {
                            out.extend(format!("{p}\n").bytes());
                            found = true;
                            break;
                        }
                    }
                    if !found {
                        status = 1
                    }
                    if out.len() > MAX_BYTES {
                        return Err("output limit".into());
                    }
                }
                return Ok(Output {
                    status,
                    stdout: out,
                    ..Default::default()
                });
            }
            "date" => {
                let seconds = self.fs.unix_time().ok_or("UTC clock unavailable")?;
                out = super::clock::date(seconds, a)?.into_bytes();
            }
            "false" => {
                return Ok(Output {
                    status: 1,
                    ..Output::default()
                });
            }
            "exit" => {
                return Ok(Output {
                    status: a
                        .first()
                        .map_or(Ok(self.session.status), |n| n.parse::<i32>())
                        .map_err(|_| "invalid exit code")?
                        & 255,
                    ..Output::default()
                });
            }
            "echo" => {
                let (mut no, mut escape, mut i) = (false, false, 0);
                for opt in a {
                    let Some(flags) = opt.strip_prefix('-') else {
                        break;
                    };
                    if flags.is_empty() || !flags.chars().all(|c| matches!(c, 'e' | 'E' | 'n')) {
                        break;
                    }
                    for c in flags.chars() {
                        if c == 'n' {
                            no = true
                        } else {
                            escape = c == 'e'
                        }
                    }
                    i += 1
                }
                let text = a[i..].join(" ");
                out = if escape {
                    print(&[text.replace('%', "%%")])?
                } else {
                    text.into_bytes()
                };
                if !no {
                    out.push(b'\n')
                }
            }
            "printf" => out = print(a)?,
            "pwd" => out = format!("{}\n", self.session.cwd).into_bytes(),
            "cd" => {
                let p = self.path(
                    a.first()
                        .or(self.session.env.get("HOME"))
                        .ok_or("missing directory")?,
                )?;
                let f = self.info(&p)?;
                if !f.dir || f.mode & 0o100 == 0 {
                    return Err("not searchable".into());
                }
                self.session.cwd = p
            }
            "export" => {
                for s in a {
                    let (k, v) = s.split_once('=').ok_or("expected NAME=value")?;
                    if !shell::ident(k) {
                        return Err("invalid name".into());
                    }
                    self.session.env.insert(k.into(), v.into());
                }
            }
            "unset" => {
                for s in a {
                    self.session.env.remove(s);
                }
            }
            "[" | "test" => {
                let mut args = if name == "[" {
                    if !a.last().is_some_and(|x| x == "]") {
                        return Err("missing ]".into());
                    }
                    &a[..a.len() - 1]
                } else {
                    a
                };
                let invert = args.first().is_some_and(|x| x == "!");
                if invert {
                    args = &args[1..]
                }
                return Ok(Output {
                    status: i32::from(self.test(args)? == invert),
                    ..Output::default()
                });
            }
            "cat" => {
                let (mut show, mut numbered) = (false, false);
                let mut files = a;
                while let Some((flag, rest)) = files.split_first() {
                    if flag == "--" {
                        files = rest;
                        break;
                    }
                    if !flag.starts_with('-') || flag == "-" {
                        break;
                    }
                    for ch in flag[1..].chars() {
                        match ch {
                            'A' => show = true,
                            'n' => numbered = true,
                            _ => return Err("cat: unsupported option".into()),
                        }
                    }
                    files = rest;
                }
                let mut line = 0;
                let mut new_line = true;
                let mut input = Some(stdin);
                for f in files
                    .iter()
                    .map(String::as_str)
                    .chain(files.is_empty().then_some("-"))
                {
                    let data = if f == "-" {
                        input.take().unwrap_or_default().to_vec()
                    } else {
                        self.read(&self.path(f)?)?
                    };
                    if data.len() + out.len() > MAX_BYTES {
                        return Err("output limit".into());
                    }
                    if numbered || show {
                        for mut b in data {
                            if numbered && new_line {
                                line += 1;
                                out.extend(format!("{line:6}\t").bytes());
                            }
                            new_line = b == b'\n';
                            if !show {
                                out.push(b)
                            } else if new_line {
                                out.extend(b"$\n")
                            } else {
                                // Show high-bit bytes as M- followed by the
                                // visible form of the low seven bits.
                                if b >= 128 {
                                    out.extend(b"M-");
                                    b &= 127;
                                }
                                match b {
                                    0..=31 => out.extend([b'^', b + 64]),
                                    127 => out.extend(b"^?"),
                                    _ => out.push(b),
                                }
                            }
                            if out.len() > MAX_BYTES {
                                return Err("output limit".into());
                            }
                        }
                    } else {
                        out.extend(data)
                    }
                }
            }
            "write_file" => {
                let [path, text] = a else {
                    return Err("expected path and text".into());
                };
                self.write(&self.path(path)?, text.as_bytes(), false)?;
            }
            "chmod" => {
                let [mode, paths @ ..] = a else {
                    return Err("missing mode".into());
                };
                if paths.is_empty() {
                    return Err("missing operand".into());
                }
                for n in paths {
                    let p = self.path(n)?;
                    let f = self.info(&p)?;
                    self.fs
                        .chmod(&p, symbolic(mode, f.mode, f.dir, self.session.umask)?)?;
                }
            }
            "mkdir" => {
                let parents = a.first().is_some_and(|x| x == "-p");
                let paths = &a[usize::from(parents)..];
                if paths.is_empty() {
                    return Err("missing path".into());
                }
                for n in paths {
                    let full = resolve(&self.session.cwd, n)?;
                    let mut p = String::new();
                    for part in full.split('/').filter(|s| !s.is_empty()) {
                        p.push('/');
                        p.push_str(part);
                        self.path(&p)?;
                        match self.fs.stat(&p)? {
                            Some(s) if s.dir && (parents || p != full) => (),
                            None if parents || p == full => {
                                self.writable(&p)?;
                                self.fs.mkdir(&p, 0o777 & !self.session.umask)?
                            }
                            _ => return Err(format!("cannot create {p}")),
                        }
                    }
                }
            }
            "ls" => {
                let mut long = false;
                let mut all = false;
                let mut paths = vec![];
                for f in a {
                    if let Some(flags) = f.strip_prefix('-') {
                        for c in flags.chars() {
                            match c {
                                'l' => long = true,
                                'a' => all = true,
                                '1' => {}
                                _ => return Err("unsupported ls option".into()),
                            }
                        }
                    } else {
                        paths.push(f.as_str())
                    }
                }
                if paths.is_empty() {
                    paths.push(".")
                }
                for f in paths {
                    let p = self.path(f)?;
                    let s = self.info(&p)?;
                    let mut entries = if s.dir {
                        if s.mode & 0o400 == 0 {
                            return Err("Permission denied".into());
                        }
                        let mut v = self.fs.list(&p)?;
                        if all {
                            v.extend([".".into(), "..".into()])
                        } else {
                            v.retain(|n| !n.starts_with('.'))
                        }
                        v
                    } else {
                        vec![f.into()]
                    };
                    files::sort_names(&self.session.env, &mut entries);
                    for e in entries {
                        if long {
                            let st = if s.dir {
                                self.info(&resolve(&p, &e)?)?
                            } else {
                                s
                            };
                            out.push(if st.dir { b'd' } else { b'-' });
                            for (i, c) in b"rwxrwxrwx".iter().enumerate() {
                                out.push(if st.mode & (256 >> i) != 0 { *c } else { b'-' })
                            }
                            out.extend(format!(" 1 {} ", st.len).bytes())
                        }
                        out.extend(e.bytes());
                        out.push(b'\n');
                        if out.len() > MAX_BYTES {
                            return Err("output limit".into());
                        }
                    }
                }
            }
            "file" => {
                if a.is_empty() {
                    return Err("missing operand".into());
                }
                for f in a {
                    let d = self.read(&self.path(f)?)?;
                    let kind = if d.starts_with(b"#!/bin/bash\n") {
                        "Bourne-Again shell script, ASCII text executable"
                    } else if d.is_empty() {
                        "empty"
                    } else if d.is_ascii() && !d.contains(&0) {
                        "ASCII text"
                    } else {
                        "data"
                    };
                    out.extend(format!("{f}: {kind}\n").bytes())
                }
            }
            _ => {
                return Ok(self
                    .external(argv, stdin)?
                    .unwrap_or_else(|| Output::error(127, format!("{cmd}: command not found"))));
            }
        }
        Ok(Output::bytes(out))
    }
}
