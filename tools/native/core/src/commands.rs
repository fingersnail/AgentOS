use super::*;
use packages::Package;
const DEFAULT_PATH: &str = "/usr/bin:/bin:/native/bin";
// Builtins can shadow workspace files. Dual entries also have an
// absolute installation path.
#[derive(Clone, Copy)]
enum Location {
    Builtin,
    Dual,
    System,
    Native,
}
fn location(name: &str) -> Option<Location> {
    Some(match name {
        "cd" | "umask" | "export" | "set" | "unset" | "exit" | "." | "source" | "command"
        | "wait" | "shift" | "read" | "jobs" | ":" => Location::Builtin,
        "echo" | "printf" | "test" | "true" | "false" | "pwd" | "[" | "kill" => Location::Dual,
        "sh" | "bash" | "date" | "sleep" | "ps" | "cat" | "chmod" | "stat" | "busybox" | "ls"
        | "mkdir" | "rm" | "rmdir" | "touch" | "mv" | "cp" | "find" | "tree" | "which" => {
            Location::System
        }
        "file" | "write_file" | "view_image" => Location::Native,
        _ => return None,
    })
}
pub fn owns(cmd: &str) -> bool {
    location(cmd.rsplit('/').next().unwrap()).is_some()
}

enum Target {
    Core,
    Linked(Package),
    Workspace(FileTarget),
}
enum Open {
    Read,
    Execute,
    Search,
}
enum FileTarget {
    Script(String, Stat),
    Directory,
    Denied,
    Missing,
}

fn symbolic(arg: &str, mode: u16, dir: bool, mask: u16) -> Result<u16> {
    if let Ok(n) = u16::from_str_radix(arg, 8) {
        return (n <= 0o7777)
            .then_some(if dir && arg.len() < 5 {
                // A short octal mode preserves a directory's setgid bit.
                // g-s or a five-digit mode clears it explicitly.
                n | (mode & SETGID)
            } else {
                n
            })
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
                's' if dir && who == 0o070 => {
                    who |= SETGID;
                    SETGID
                },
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
                    "-d" | "-f" | "-e" | "-s" | "-x" | "-w" | "-r" | "-g"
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
                let passes = match flag.as_str() {
                    "-d" => f.dir,
                    "-f" => !f.dir,
                    "-e" => true,
                    "-s" => f.len != 0,
                    "-g" => f.mode & SETGID != 0,
                    "-x" => f.mode & 0o100 != 0,
                    "-w" => f.mode & 0o200 != 0,
                    "-r" => f.mode & 0o400 != 0,
                    _ => return Err("invalid file test".into()),
                };
                #[cfg(feature = "observation")]
                if let Some(log) = self.fs.observation() {
                    log.record(
                        "predicate",
                        serde_json::json!({"path":path,"test":flag,"passes":passes,"mode":f.mode}),
                    );
                }
                passes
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
        let line = self.session.position.line;
        let out = if line == 0 {
            Output::error(status, format!("{name}: {reason}"))
        } else {
            let shell = &self.session.positional[0];
            Output::error(status, format!("{shell}: line {line}: {name}: {reason}"))
        };
        #[cfg(feature = "observation")]
        if let Some(log) = self.fs.observation() {
            log.record(
                "diagnostic",
                serde_json::json!({
                    "position":self.session.position.fields(), "status":status, "reason":reason,
                    "stderr_sha256":Observation::digest(&out.stderr),
                }),
            );
        }
        out
    }
    fn file_target(&self, name: &str, mode: Open) -> Result<FileTarget> {
        #[cfg(feature = "observation")]
        if let Some(log) = self.fs.observation() {
            log.record(
                "probe",
                serde_json::json!({"operand":name,"lookup":match mode {
                    Open::Execute=>"execute", Open::Read=>"read", Open::Search=>"path"
                }}),
            );
        }
        let path = match self.checked_path(name) {
            Ok(path) => path,
            Err(PathError::Workspace(error)) => return Err(error),
            Err(PathError::Denied(_)) if !matches!(mode, Open::Search) => {
                return Ok(FileTarget::Denied);
            }
            Err(_) => return Ok(FileTarget::Missing),
        };
        let info = self.fs.stat(&path)?;
        #[cfg(feature = "observation")]
        if let Some(log) = self.fs.observation() {
            log.record(
                "candidate",
                serde_json::json!({"path":path,"mode":info.map(|st|st.mode),
                "directory":info.map(|st|st.dir)}),
            );
        }
        Ok(match info {
            None => FileTarget::Missing,
            Some(info) if info.dir => FileTarget::Directory,
            Some(info) if !matches!(mode, Open::Read) && info.mode & 0o100 == 0 => {
                FileTarget::Denied
            }
            Some(info) => FileTarget::Script(path, info),
        })
    }

    fn script_file(
        &mut self,
        name: &str,
        target: FileTarget,
        args: &[String],
        stdin: &mut Input<'_>,
        options: Option<Options>,
    ) -> Result<Output> {
        let (path, info) = match target {
            FileTarget::Script(path, info) => (path, info),
            FileTarget::Denied => return Ok(self.launch_error(126, name, "Permission denied")),
            FileTarget::Directory => return Ok(self.launch_error(126, name, "Is a directory")),
            FileTarget::Missing => {
                return Ok(self.launch_error(127, name, "No such file or directory"));
            }
        };
        if info.mode & 0o400 == 0 {
            return Ok(self.launch_error(126, name, "Permission denied"));
        }
        let exec = options.is_none();
        let bytes = self.read_known(&path, info)?;
        if exec && wagent_native_build::is_executable(&bytes) {
            if let Some(log) = self.fs.dispatch_log() {
                log.resolve("executable", "build");
            }
            return self.native_executable(path, bytes, args, stdin);
        }
        if bytes.starts_with(b"\x7fELF") || bytes.contains(&0) {
            if let Some(log) = self.fs.dispatch_log() {
                log.rejected("binary");
            }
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
            if let Some(log) = self.fs.dispatch_log() {
                log.rejected("interpreter");
            }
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
    // Keep PATH's spelling for $0, diagnostics and command -v. Retain the
    // first non-executable only until a later executable is found.
    fn lookup<'a>(&self, cmd: &'a str, builtins: bool) -> Result<(Cow<'a, str>, Target)> {
        let explicit = cmd.rsplit_once('/');
        let name = explicit.map_or(cmd, |(_, base)| base);
        let kind = location(name);
        if builtins
            && explicit.is_none()
            && matches!(kind, Some(Location::Builtin | Location::Dual))
        {
            return Ok((Cow::Borrowed(cmd), Target::Core));
        }
        let handler = if kind.is_some() {
            Some(Target::Core)
        } else {
            packages::package(name).map(Target::Linked)
        };
        let installed = |dir: &str| match kind {
            Some(Location::Builtin) => false,
            Some(Location::Native) => dir == "/native/bin",
            _ => matches!(dir, "/usr/bin" | "/bin"),
        };
        if let Some((dir, _)) = explicit {
            let target = match handler {
                Some(handler) if installed(dir) => handler,
                _ => Target::Workspace(self.file_target(cmd, Open::Execute)?),
            };
            return Ok((Cow::Borrowed(cmd), target));
        }
        let path = self
            .session
            .value("PATH")
            .map_or(DEFAULT_PATH, String::as_str);
        let mut denied = None;
        for dir in path.split(':') {
            let dir = if dir.is_empty() { "." } else { dir };
            let candidate = Cow::Owned(format!("{dir}/{cmd}"));
            if installed(dir)
                && let Some(target) = handler
            {
                return Ok((candidate, target));
            }
            match self.file_target(&candidate, Open::Search)? {
                target @ FileTarget::Script(..) => {
                    return Ok((candidate, Target::Workspace(target)));
                }
                FileTarget::Denied if denied.is_none() => {
                    denied = Some((candidate, Target::Workspace(FileTarget::Denied)));
                }
                _ => {}
            }
        }
        Ok(denied.unwrap_or((Cow::Borrowed(cmd), Target::Workspace(FileTarget::Missing))))
    }

    pub(super) fn command(
        &mut self,
        argv: &[String],
        stdin: &mut Input<'_>,
        redirect: Option<&str>,
    ) -> Result<Output> {
        let cmd = &argv[0];
        let a = &argv[1..];
        let name = cmd.rsplit('/').next().unwrap();
        let (path, target) = self.lookup(cmd, true)?;
        #[cfg(feature = "observation")]
        if let Some(log) = self.fs.observation() {
            log.record(
                "lookup",
                serde_json::json!({
                    "selected":match &target {
                        Target::Workspace(FileTarget::Missing)=>None,
                        _=>Some(path.as_ref()),
                    },
                    "workspace":matches!(&target,Target::Workspace(_))
                }),
            );
        }
        if let Some(log) = self.fs.dispatch_log() {
            match &target {
                Target::Core => log.resolve(name, "core"),
                Target::Linked(package) => log.resolve(
                    name,
                    match package {
                        Package::Data => "data",
                        Package::Language => "language",
                        Package::Build => "build",
                        #[cfg(test)]
                        Package::Test(_) => "test",
                    },
                ),
                Target::Workspace(FileTarget::Script(..)) => log.resolve("script", "core"),
                Target::Workspace(file) => {
                    // Unknown words and private workspace names stay out of receipts.
                    log.resolve(if owns(name) { name } else { "lookup" }, "core");
                    log.rejected(if matches!(file, FileTarget::Missing) {
                        "not-found"
                    } else {
                        "not-executable"
                    });
                }
            }
        }
        match target {
            Target::Core => self.core_command(name, cmd, a, stdin, redirect),
            Target::Linked(owner) => Ok(self
                .from_package(owner, argv, stdin, None, redirect)?
                .unwrap_or_else(|| Output::error(127, format!("{cmd}: command not found")))),
            Target::Workspace(FileTarget::Missing) if !cmd.contains('/') => {
                Ok(self.launch_error(127, cmd, "command not found"))
            }
            Target::Workspace(file) => self.script_file(&path, file, a, stdin, None),
        }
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
                if self.depth == 2
                    && matches!(self.delay, Some(Delay::Armed { allow_wait: true }))
                    && let Some(ns) = self.fs.defer_reap(pid)
                {
                    self.delay = Some(Delay::Child(pid, ns.max(1)));
                    return Ok(Output::default());
                }
                return Ok(self.reap_child(pid));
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
                    self.delay = Some(Delay::Sleep(ns));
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
                let which = name == "which";
                let describe = !which && a.first().is_some_and(|s| s == "-v");
                let names = &a[usize::from(describe)..];
                let names = if names.first().is_some_and(|s| s == "--") {
                    &names[1..]
                } else {
                    names
                };
                if !which && !describe {
                    return Ok(if names.is_empty() {
                        Output::default()
                    } else {
                        self.run(names, stdin, redirect)
                    });
                }
                let mut found = 0;
                for tool in names {
                    let (path, target) = self.lookup(tool, !which)?;
                    match target {
                        Target::Workspace(FileTarget::Missing | FileTarget::Directory) => continue,
                        Target::Workspace(FileTarget::Denied) if which || tool.contains('/') => {
                            continue;
                        }
                        _ => {}
                    }
                    out.extend_from_slice(path.as_bytes());
                    out.push(b'\n');
                    found += 1;
                    if out.len() > MAX_BYTES {
                        return Err("output limit".into());
                    }
                }
                return Ok(Output {
                    status: i32::from(if which {
                        names.is_empty() || found != names.len()
                    } else {
                        !names.is_empty() && found == 0
                    }),
                    stdout: out,
                    ..Output::default()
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
