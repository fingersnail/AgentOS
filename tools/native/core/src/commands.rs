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
pub fn owns(cmd: &str) -> bool {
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
            | "stat"
            | "busybox"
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
mod options;
mod print;
use options::Options;
impl Context<'_> {
    fn test(&self, args: &[String]) -> Result<bool> {
        Ok(match args {
            [] => false,
            [s] => !s.is_empty(),
            [flag, s] if flag == "-z" => s.is_empty(),
            [flag, s] if flag == "-n" => !s.is_empty(),
            [flag, s]
                if matches!(
                    flag.as_str(),
                    "-d" | "-f" | "-e" | "-s" | "-x" | "-w" | "-r"
                ) =>
            {
                // File predicates are false on lookup failure, including a
                // missing intermediate directory. Negation applies afterwards.
                let Ok(path) = self.path(s) else {
                    return Ok(false);
                };
                let Some(f) = self.fs.stat(&path)? else {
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
    fn launch_error(&self, status: i32, name: &str, reason: &str) -> Output {
        let line = self.session.line;
        if line == 0 {
            return Output::error(status, format!("{name}: {reason}"));
        }
        let shell = &self.session.positional[0];
        Output::error(status, format!("{shell}: line {line}: {name}: {reason}"))
    }
    fn script_file(
        &mut self,
        name: &str,
        args: &[String],
        stdin: &mut Input<'_>,
        options: Option<Options>,
    ) -> Result<Output> {
        let exec = options.is_none();
        if exec && let Some(log) = self.fs.dispatch_log() {
            log.resolve("script", "core");
        }
        let path = self.path(name)?;
        let Some(info) = self.fs.stat(&path)? else {
            return Ok(self.launch_error(127, name, "No such file or directory"));
        };
        if info.dir {
            return Ok(self.launch_error(126, name, "Is a directory"));
        }
        if exec && info.mode & 0o100 == 0 {
            return Ok(self.launch_error(126, name, "Permission denied"));
        }
        let bytes = self.read(&path)?;
        if exec && wagent_native_build::is_executable(&bytes) {
            if let Some(log) = self.fs.dispatch_log() {
                log.resolve("executable", "build");
            }
            return self.native_executable(path, bytes, args, stdin.take());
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
        self.subshell(name, args, source, stdin, options.unwrap_or_default())
    }
    fn subshell(
        &mut self,
        zero: &str,
        args: &[String],
        source: &str,
        stdin: &mut Input<'_>,
        opts: Options,
    ) -> Result<Output> {
        let mut child = Session::new(&self.session.cwd)?;
        child.umask = self.session.umask;
        child.env = self.session.env.clone();
        // Shell startup resets inherited separators. Sourced scripts and
        // command substitutions keep their caller's field splitting rules.
        if let Some(ifs) = child.env.get_mut("IFS") {
            *ifs = " \t\n".into();
        } else {
            child.locals.insert("IFS".into(), " \t\n".into());
        }
        child.positional = vec![zero.into()];
        child.positional.extend_from_slice(args);
        opts.apply(&mut child);
        let old = core::mem::replace(self.session, child);
        let o = self.script(source, stdin);
        *self.session = old;
        o
    }
    pub(super) fn command(
        &mut self,
        argv: &[String],
        stdin: &mut Input<'_>,
        redirect: Option<&str>,
    ) -> Result<Output> {
        let cmd = &argv[0];
        let a = &argv[1..];
        let name = match cmd.rsplit_once('/') {
            Some((dir, base)) if installed(dir, base) => base,
            Some(_) => return self.script_file(cmd, a, stdin, None),
            None if !builtin(cmd) => {
                let path = self
                    .session
                    .value("PATH")
                    .map_or(DEFAULT_PATH, String::as_str);
                let mut present = false;
                for dir in path.split(':') {
                    if installed(dir, cmd) {
                        present = true;
                        break;
                    }
                    let candidate = format!("{}/{cmd}", if dir.is_empty() { "." } else { dir });
                    if let Ok(p) = self.path(&candidate)
                        && self
                            .fs
                            .stat(&p)?
                            .is_some_and(|s| !s.dir && s.mode & 0o100 != 0)
                    {
                        return self.script_file(&p, a, stdin, None);
                    }
                }
                if !present {
                    return Ok(self.launch_error(127, cmd, "command not found"));
                }
                cmd.as_str()
            }
            None => cmd.as_str(),
        };
        if let Some(log) = self.fs.dispatch_log() {
            if owns(name) {
                log.resolve(name, "core");
            } else if let Some(owner) = packages::package(name) {
                use packages::Package;
                log.resolve(
                    name,
                    match owner {
                        Package::Data => "data",
                        Package::Language => "language",
                        Package::Build => "build",
                        #[cfg(test)]
                        Package::Test(_) => "test",
                    },
                );
            }
        }
        if !owns(name) {
            if let Some(path) = redirect
                && let Some(output) = self.inflate_to_file(name, a, stdin, path)?
            {
                return Ok(output);
            }
            return Ok(self
                .external(argv, stdin)?
                .unwrap_or_else(|| Output::error(127, format!("{cmd}: command not found"))));
        }
        self.core_command(name, cmd, a, stdin, redirect)
    }

    // File utilities and job control have substantial local state. Keep
    // those frames off the call chain of other packages and their VMs.
    #[inline(never)]
    fn core_command(
        &mut self,
        name: &str,
        cmd: &str,
        a: &[String],
        stdin: &mut Input<'_>,
        redirect: Option<&str>,
    ) -> Result<Output> {
        let mut out = vec![];
        match name {
            "sh" | "bash" => return self.interpreter(cmd, a, stdin),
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
                if ns != 0 && self.depth == 2 && self.delay.is_some() {
                    self.delay = Some(ns);
                } else if ns != 0 {
                    // A loop, nested script or pipeline still owns its stack.
                    // Park its current activity on the guest timer, without
                    // replaying a prefix or restarting the wait on a signal.
                    let clock = self.fs.timer().ok_or("sleep: scheduler required")?;
                    if !shell::sleep_until(clock, ns, || {
                        self.fs.cancelled() || self.fs.interrupted()
                    })? {
                        return Ok(Output {
                            status: 130,
                            ..Output::default()
                        });
                    }
                }
            }
            "read" => return self.read_vars(a, stdin),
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
            "set" => self.set_options(a)?,
            // A multi-call binary resolves an applet internally. Never look up
            // a workspace executable or run an arbitrary command through PATH.
            "busybox" => {
                let Some(applet) = a.first() else {
                    return Err("busybox: expected applet".into());
                };
                if !matches!(applet.as_str(), "grep" | "awk" | "stat") {
                    return Ok(Output::error(127, format!("{applet}: applet not found")));
                }
                let mut cmd = a.to_vec();
                cmd[0] = format!("/bin/{applet}");
                return Ok(self.run(&cmd, stdin, redirect));
            }
            "rm" | "rmdir" | "touch" | "mv" | "cp" | "find" | "tree" | "view_image" | "stat" => {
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
                    return Ok(self.run(a, stdin, redirect));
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
                        .value("PATH")
                        .map_or(DEFAULT_PATH, String::as_str);
                    let mut found = false;
                    for dir in dirs.split(':') {
                        let candidate = if tool.contains('/') {
                            tool.clone()
                        } else {
                            format!("{}/{tool}", if dir.is_empty() { "." } else { dir })
                        };
                        if let Some((dir, name)) = candidate.rsplit_once('/')
                            && installed(dir, name)
                        {
                            out.extend(format!("{candidate}\n").bytes());
                            found = true;
                            break;
                        }
                        if let Ok(p) = self.path(&candidate)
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
                self.session.exiting = true;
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
                if escape {
                    no |= print::escaped(&mut out, &text)?;
                } else {
                    out = text.into_bytes();
                }
                if !no {
                    out.push(b'\n')
                }
            }
            "printf" => out = print::format_args(a)?,
            "pwd" => out = format!("{}\n", self.session.cwd).into_bytes(),
            "cd" => {
                let p = self.path(
                    a.first()
                        .or(self.session.value("HOME"))
                        .ok_or("missing directory")?,
                )?;
                let f = self.info(&p)?;
                if !f.dir || f.mode & 0o100 == 0 {
                    return Err("not searchable".into());
                }
                self.session.cwd = p
            }
            "export" => self.session.export_vars(a)?,
            "unset" => {
                for s in a {
                    self.session.unset(s)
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
                for f in files
                    .iter()
                    .map(String::as_str)
                    .chain(files.is_empty().then_some("-"))
                {
                    let data = if f == "-" {
                        stdin.cat(self.fs)?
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
                    } else if out.is_empty() {
                        out = data;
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
                let cwd = self.session.cwd.clone();
                let mode = 0o777 & !self.session.umask;
                for n in paths {
                    let p = walk_path(&cwd, n, |dir, ordinary| {
                        if self.fs.cancelled() || self.fs.interrupted() {
                            return Err("cancelled".into());
                        }
                        match self.fs.stat(dir)? {
                            Some(s) if s.dir && s.mode & 0o100 != 0 => Ok(()),
                            None if parents && ordinary => {
                                self.writable(dir)?;
                                self.fs.mkdir(dir, mode | 0o300)
                            }
                            _ => Err(format!("{dir}: not searchable")),
                        }
                    })?;
                    match self.fs.stat(&p)? {
                        Some(s) if parents && s.dir => (),
                        None => {
                            self.writable(&p)?;
                            self.fs.mkdir(&p, mode)?
                        }
                        _ => return Err(format!("cannot create {p}")),
                    }
                }
            }
            "ls" => return self.list_names(a),
            "file" => {
                if a.is_empty() {
                    return Err("missing operand".into());
                }
                for f in a {
                    let d = self.read(&self.path(f)?)?;
                    let png = image::png_description(&d);
                    let kind = if let Some(label) = png.as_deref() {
                        label
                    } else if d.starts_with(b"#!/bin/bash\n") {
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
            _ => return Ok(self.launch_error(127, cmd, "command not found")),
        }
        Ok(Output::bytes(out))
    }
}
