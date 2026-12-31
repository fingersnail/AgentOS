//! Synchronous native process calls. Arguments remain distinct until the
//! selected entry consumes them. No command line or shell is constructed.
use super::*;
use V::*;
use wagent_native_protocol::ChildError;

// The standalone package cannot link the outer dispatcher (it depends on
// language). Compile the same byte renderer used by its command handler.
#[path = "../../core/src/commands/print.rs"]
mod print;
type Result<T> = core::result::Result<T, String>;
const MAX_BYTES: usize = 1024 * 1024;
const MAX_ARGS: usize = 1024;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Process {
    pub args: V,
    pub status: i32,
    pub stdout: V,
    pub stderr: V,
}

impl Process {
    pub fn check(self: &Rc<Self>, vm: &Vm) -> R<V> {
        if self.status == 0 {
            return Ok(Nil);
        }
        let msg = format!(
            "Command '{}' returned non-zero exit status {}.",
            vm.show(&self.args, false)?,
            self.status
        );
        Err(Exception::Called(self.clone(), msg.into()))
    }

    pub fn attr(&self, name: &str, error: bool) -> R<V> {
        Ok(match name {
            "returncode" => I(self.status.into()),
            "stdout" => self.stdout.clone(),
            "stderr" => self.stderr.clone(),
            "output" if error => self.stdout.clone(),
            "cmd" if error => self.args.clone(),
            "args" if !error => self.args.clone(),
            _ => return Err(format!("AttributeError: {name}").into()),
        })
    }
}

#[derive(PartialEq)]
enum Stream {
    Inherit,
    Pipe,
    Null,
    Merge,
}

impl Stream {
    fn parse(v: Option<V>, capture: bool, err: bool) -> R<Self> {
        match v {
            None | Some(Nil) => Ok(if capture { Self::Pipe } else { Self::Inherit }),
            _ if capture => Err(
                "ValueError: stdout and stderr arguments may not be used with capture_output"
                    .into(),
            ),
            Some(I(-1)) => Ok(Self::Pipe),
            Some(I(-2)) if err => Ok(Self::Merge),
            Some(I(-3)) => Ok(Self::Null),
            _ => Err("NotImplementedError: subprocess descriptor".into()),
        }
    }
    fn output(&self, data: Vec<u8>, text: bool, inherited: &mut Vec<u8>) -> R<V> {
        Ok(match self {
            Self::Pipe if text => {
                let s = String::from_utf8(data)
                    .map_err(|_| "UnicodeDecodeError: child output is not UTF-8")?;
                V::text(s.replace("\r\n", "\n").replace('\r', "\n"))
            }
            Self::Pipe => Bytes(data.into()),
            Self::Inherit => {
                push(inherited, &data)?;
                Nil
            }
            Self::Null | Self::Merge => Nil,
        })
    }
}

fn vector(vm: &Vm, args: &V) -> R<Vec<String>> {
    let items = match args {
        Obj(i) if let Object::Seq(_, values) = &vm.arena[*i] => values.as_slice(),
        S(_) | Path(_) | Bytes(_) => core::slice::from_ref(args),
        _ => return Err("TypeError: expected argument sequence".into()),
    };
    if items.is_empty() {
        return Err("IndexError: list index out of range".into());
    }
    let mut bytes = 0;
    limited(items.len(), MAX_ARGS)?;
    items
        .iter()
        .map(|v| {
            let s: &str = match v {
                S(s) | Path(s) => s,
                Bytes(b) => core::str::from_utf8(b)
                    .map_err(|_| "UnicodeDecodeError: native argv requires UTF-8")?,
                _ => return Err("TypeError: expected str, bytes or path".into()),
            };
            bytes += s.len();
            limited(bytes, MAX_BYTES)?;
            if s.contains('\0') {
                return Err("ValueError: embedded null byte".into());
            }
            Ok(s.into())
        })
        .collect()
}

impl Vm<'_> {
    pub fn subprocess(&mut self, mut a: Vec<V>, mut kw: Kw) -> R<V> {
        let args = match (a.len(), kw.remove("args")) {
            (1, None) => a.pop().unwrap(),
            (0, Some(v)) => v,
            _ => return Err("TypeError: expected a single args vector".into()),
        };
        let mut flag = |name: &str| kw.remove(name).is_some_and(|v| self.truth(&v));
        let check = flag("check");
        let capture = flag("capture_output");
        let text = flag("text");
        if flag("shell") {
            return Err("NotImplementedError: subprocess shell".into());
        }
        let out = Stream::parse(kw.remove("stdout"), capture, false)?;
        let err = Stream::parse(kw.remove("stderr"), capture, true)?;
        let input = kw.remove("input").filter(|v| *v != Nil);
        let stdin = Stream::parse(kw.remove("stdin"), false, false)?;
        if input.is_some() && stdin != Stream::Inherit {
            return Err("ValueError: stdin and input arguments may not both be used".into());
        }
        if let Some(key) = kw.keys().next() {
            return Err(format!("TypeError: unsupported subprocess argument {key}").into());
        }
        let data = match &input {
            Some(S(s)) if text => Some(s.as_bytes()),
            Some(Bytes(b)) if !text => Some(b.as_ref()),
            Some(_) => return Err("TypeError: input must match text mode".into()),
            None if stdin == Stream::Inherit => None,
            None => Some(&[][..]),
        };
        limited(data.map_or(0, <[u8]>::len), MAX_BYTES)?;
        let argv = vector(self, &args)?;
        self.checkpoint()?;
        if self.interrupted {
            return Err("KeyboardInterrupt".into());
        }
        let (status, stdout, stderr) =
            self.child_command(argv, data.map(<[u8]>::to_vec), err == Stream::Merge)?;
        self.checkpoint()?;
        limited(stdout.len() + stderr.len(), MAX_BYTES)?;
        self.charge(
            128 + if out == Stream::Pipe { stdout.len() } else { 0 }
                + if err == Stream::Pipe { stderr.len() } else { 0 },
        )?;
        let process = Rc::new(Process {
            args,
            status,
            stdout: out.output(stdout, text, &mut self.fs.out)?,
            stderr: err.output(stderr, text, &mut self.fs.err)?,
        });
        if check {
            process.check(self)?;
        }
        self.alloc(Object::Completed(process))
    }

    fn child_command(
        &mut self,
        argv: Vec<String>,
        input: Option<Vec<u8>>,
        merge: bool,
    ) -> R<(i32, Vec<u8>, Vec<u8>)> {
        let cmd = &argv[0];
        let path = self
            .fs
            .env
            .get("PATH")
            .map_or("/usr/bin:/bin", String::as_str);
        let missing = || {
            Exception::from(format!(
                "FileNotFoundError: [Errno 2] No such file or directory: '{cmd}'"
            ))
        };
        let name = match cmd.rsplit_once('/') {
            Some(("/usr/bin" | "/bin", name)) => name,
            None if path.split(':').any(|d| matches!(d, "/usr/bin" | "/bin")) => cmd,
            _ => return Err(missing()),
        };
        if let Some(command) = command(&argv) {
            if merge {
                return Err("NotImplementedError: merged Python descriptors".into());
            }
            return self.child_python(command, input);
        }
        let stdin_inherited = input.is_none();
        let tool = match name {
            "printf" => Tool::Format,
            "echo" => Tool::Echo,
            "true" => Tool::Exit(0),
            "false" => Tool::Exit(1),
            "pwd" => Tool::Pwd(self.fs.cwd.clone()),
            "cat" if argv.len() == 1 || argv[1..] == ["-"] => {
                Tool::Copy(input.unwrap_or_else(|| self.fs.input.clone()))
            }
            "cat" => return Err("NotImplementedError: child cat operands".into()),
            _ => return Err(missing()),
        };
        let consume = matches!(tool, Tool::Copy(_)) && stdin_inherited;
        // Standalone v1 has no activity provider. Its synchronous entry
        // runs the same bounded byte command. Never retry a failed submit.
        let r = if self.timer.and_then(Timer::child_activities).is_some() {
            let ctx = Context {
                cancelled: self.cancelled,
                timer: self.timer,
                pid: self.pid,
                snapshot: None,
            };
            let job = ctx
                .submit_child(Box::new(move |ctx| {
                    if (ctx.cancelled)() {
                        return NativeResponse {
                            v: 1,
                            status: 130,
                            ..Default::default()
                        };
                    }
                    tool.run(&argv[1..])
                }))
                .map_err(|e| self.child_error(e))?;
            self.checkpoint()?;
            job.reap().map_err(|e| self.child_error(e))?
        } else {
            tool.run(&argv[1..])
        };
        if r.status == 130 {
            return Err(self.interrupt());
        }
        if consume {
            self.fs.input.clear();
        }
        if merge && !r.stderr.is_empty() {
            Ok((r.status, r.stderr, Vec::new()))
        } else {
            Ok((r.status, r.stdout, r.stderr))
        }
    }

    fn child_error(&mut self, error: ChildError) -> Exception {
        if error == ChildError::Cancelled {
            self.interrupt()
        } else {
            bytecode::pool::scheduling(error)
        }
    }
}

// Only owned parameters enter the guest scheduler. These small native
// utilities have no filesystem effects and each writes at most one stream.
enum Tool {
    Format,
    Echo,
    Exit(i32),
    Pwd(String),
    Copy(Vec<u8>),
}

impl Tool {
    fn run(self, args: &[String]) -> NativeResponse {
        let mut r = NativeResponse {
            v: 1,
            ..Default::default()
        };
        let result = match self {
            Self::Format => print::format_args(args),
            Self::Echo => echo(args),
            Self::Exit(status) => {
                r.status = status;
                return r;
            }
            Self::Pwd(cwd) => Ok(format!("{cwd}\n").into_bytes()),
            Self::Copy(bytes) => Ok(bytes),
        };
        match result {
            Ok(bytes) if bytes.len() <= MAX_BYTES => r.stdout = bytes,
            Ok(_) => {
                r.status = 125;
                r.stderr = b"output limit\n".to_vec();
            }
            Err(msg) => {
                r.status = 1;
                r.stderr = format!("{msg}\n").into_bytes();
            }
        }
        r
    }
}

fn echo(args: &[String]) -> Result<Vec<u8>> {
    let mut newline = true;
    let mut escape = false;
    let mut rest = args;
    while let Some(flags) = rest.first().and_then(|s| s.strip_prefix('-')) {
        if flags.is_empty() || !flags.chars().all(|c| matches!(c, 'n' | 'e' | 'E')) {
            break;
        }
        for c in flags.chars() {
            if c == 'n' {
                newline = false
            } else {
                escape = c == 'e'
            }
        }
        rest = &rest[1..];
    }
    let s = rest.join(" ");
    let mut out = Vec::new();
    if escape {
        newline &= !print::escaped(&mut out, &s)?;
    } else {
        out = s.into_bytes();
    }
    if newline {
        out.push(b'\n')
    }
    Ok(out)
}
