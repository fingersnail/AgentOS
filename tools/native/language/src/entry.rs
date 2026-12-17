//! The wire format ends here. A child invocation and a retained interpreter
//! receive the same workspace, clock, cancellation and process capabilities.
use super::*;
use wagent_native_protocol as protocol;

fn parse(request: &[u8]) -> R<protocol::Request> {
    protocol::parse_request(request, MAX * 2).map_err(|error| match error {
        // v1 distinguished incompatible workspace versions from malformed JSON.
        protocol::Error::Version => "invalid v1 workspace".into(),
        _ => "invalid v1 request".into(),
    })
}

pub fn owns(command: &str) -> bool {
    matches!(basename(command), "python" | "python3" | "pip" | "pip3")
}
fn basename(command: &str) -> &str {
    command.rsplit('/').next().unwrap_or_default()
}

/// Position of the entry point after interpreter switches. Workspace staging
/// can use the same policy as the interpreter, including combined switches.
#[derive(Default)]
pub struct PythonOptions {
    pub index: usize,
    pub no_site: bool,
    pub ignore_env: bool,
    pub interactive: bool,
    pub quiet: bool,
    pub literal: bool,
}
pub fn python_options(argv: &[String]) -> Option<PythonOptions> {
    if !matches!(basename(argv.first()?), "python" | "python3") {
        return None;
    }
    let mut opts = PythonOptions {
        index: 1,
        ..Default::default()
    };
    for opt in &argv[1..] {
        if opt == "--" {
            opts.index += 1;
            opts.literal = true;
            break;
        }
        if !opt.starts_with('-')
            || opt.len() == 1
            || !opt[1..].chars().all(|c| "BuSEiq".contains(c))
        {
            break;
        }
        opts.no_site |= opt.contains('S');
        opts.ignore_env |= opt.contains('E');
        opts.interactive |= opt.contains('i');
        opts.quiet |= opt.contains('q');
        opts.index += 1;
    }
    Some(opts)
}
pub enum Command<'a> {
    Python(PythonOptions),
    Pip(&'a [String]),
}
pub fn command(argv: &[String]) -> Option<Command<'_>> {
    if matches!(basename(argv.first()?), "pip" | "pip3") {
        return Some(Command::Pip(&argv[1..]));
    }
    let opts = python_options(argv)?;
    Some(match &argv[opts.index..] {
        [m, p, args @ ..] if !opts.literal && m == "-m" && p == "pip" => Command::Pip(args),
        _ => Command::Python(opts),
    })
}
pub fn pip_args(argv: &[String]) -> Option<&[String]> {
    match command(argv)? {
        Command::Python(_) => None,
        Command::Pip(args) => Some(args),
    }
}

fn decode_request(req: protocol::Request) -> R<NativeRequest> {
    let mut remaining = MAX;
    let mut bytes = |encoded: &str| -> R<Vec<u8>> {
        let data = protocol::decode(encoded, remaining).map_err(|e| match e {
            protocol::Error::Limit => "MemoryError: native allocation limit",
            _ => "invalid base64",
        })?;
        remaining -= data.len();
        Ok(data)
    };
    let stdin = bytes(&req.stdin_b64)?;
    let mut files = BTreeMap::new();
    for (path, f) in req.files {
        files.insert(
            path,
            NativeFile {
                mode: f.mode,
                data: bytes(&f.data_b64)?,
            },
        );
    }
    Ok(NativeRequest {
        v: req.v,
        argv: req.argv,
        cwd: req.cwd,
        env: req.env,
        stdin,
        files,
        dirs: req.dirs,
    })
}
fn wire(reply: NativeResponse) -> Vec<u8> {
    // The output streams and workspace writes were already bounded by Fs.
    let encode = |v: Vec<u8>| B64.encode(v);
    let writes = reply
        .writes
        .into_iter()
        .map(|(p, f)| {
            (
                p,
                protocol::File {
                    mode: f.mode,
                    data_b64: encode(f.data),
                },
            )
        })
        .collect();
    serde_json::to_vec(&protocol::Response {
        v: reply.v,
        status: reply.status,
        stdout_b64: encode(reply.stdout),
        stderr_b64: encode(reply.stderr),
        writes,
        mkdirs: reply.mkdirs,
        removes: reply.removes,
    })
    .expect("serializable v1 fields")
}

impl<'a> Vm<'a> {
    fn start(mut req: NativeRequest, ctx: Context<'a>) -> R<(Self, Vec<String>)> {
        if req.argv.is_empty() || req.argv.len() > 1024 {
            return Err("invalid v1 request".into());
        }
        let argv = core::mem::take(&mut req.argv);
        let mut fs = Fs {
            snapshot: ctx.snapshot,
            ..Default::default()
        };
        fs.init(req)?;
        let mut vm = Self::new(fs, ctx.cancelled);
        vm.timer = ctx.timer;
        vm.pid = ctx.pid;
        Ok((vm, argv))
    }
    fn complete(&mut self, result: R<i32>, interactive: bool) -> (NativeResponse, bool) {
        let (result, keep) = match result {
            _ if self.interrupted || matches!(&result,Err(e) if e=="KeyboardInterrupt") => {
                let _ = push(&mut self.fs.err, b"KeyboardInterrupt\n");
                (Ok(130), false)
            }
            Err(e) if e.starts_with("SystemExit: ") => {
                let value = &e[12..];
                (
                    value
                        .parse::<i32>()
                        .map(|v| v & 255)
                        .map_err(|_| value.into()),
                    false,
                )
            }
            other => (other, interactive),
        };
        if !keep {
            self.arena.clear();
        }
        (self.fs.finish(result, keep), keep)
    }
}

pub fn invoke_native(req: NativeRequest, ctx: Context<'_>) -> Option<NativeResponse> {
    if req.argv.first().is_some_and(|name| !owns(name)) {
        return None;
    }
    Some(match Vm::start(req, ctx) {
        Ok((mut vm, argv)) => {
            let result = vm.main(&argv);
            vm.complete(result, false).0
        }
        Err(e) => Fs::default().finish(Err(e), false),
    })
}

pub fn invoke(request: &[u8]) -> Option<Vec<u8>> {
    invoke_with_cancel(request, &|| false)
}
pub fn invoke_with_cancel(request: &[u8], cancelled: &dyn Fn() -> bool) -> Option<Vec<u8>> {
    invoke_timed(request, cancelled, None)
}
pub fn invoke_timed(
    request: &[u8],
    cancelled: &dyn Fn() -> bool,
    timer: Option<&dyn Timer>,
) -> Option<Vec<u8>> {
    invoke_in_process(request, cancelled, timer, None)
}
pub fn invoke_in_process(
    request: &[u8],
    cancelled: &dyn Fn() -> bool,
    timer: Option<&dyn Timer>,
    pid: Option<core::num::NonZeroU32>,
) -> Option<Vec<u8>> {
    let req = parse(request);
    if let Ok(r) = &req
        && r.argv.first().is_some_and(|n| !owns(n))
    {
        return None;
    }
    match req.and_then(decode_request) {
        Ok(r) => invoke_native(
            r,
            Context {
                cancelled,
                timer,
                pid,
                snapshot: None,
            },
        )
        .map(wire),
        Err(e) => Some(wire(Fs::default().finish(Err(e), false))),
    }
}

/// A fresh handle has no access to earlier sessions. Files are retained
/// across cells, but only changes since the last response are returned.
pub struct Interpreter<'a> {
    vm: Option<Vm<'a>>,
}
impl<'a> Interpreter<'a> {
    pub fn new(
        request: &[u8],
        cancelled: &'a dyn Fn() -> bool,
        timer: Option<&'a dyn Timer>,
    ) -> R<Self> {
        let req = parse(request)?;
        Self::new_native(
            decode_request(req)?,
            Context {
                cancelled,
                timer,
                ..Default::default()
            },
        )
    }
    pub fn new_native(req: NativeRequest, ctx: Context<'a>) -> R<Self> {
        if req.argv.len() != 1 || python_options(&req.argv).is_none() {
            return Err("expected a Python session".into());
        }
        let (mut vm, _) = Vm::start(req, ctx)?;
        vm.argv.push(String::new());
        vm.define("__name__", V::text("__main__"));
        Ok(Self { vm: Some(vm) })
    }
    pub fn is_closed(&self) -> bool {
        self.vm.is_none()
    }
    pub fn execute(&mut self, code: &str, stdin: &[u8]) -> Vec<u8> {
        wire(self.execute_native(code, stdin))
    }
    /// Cell instructions and retained allocations share the session budget.
    pub fn execute_native(&mut self, code: &str, stdin: &[u8]) -> NativeResponse {
        let Some(vm) = self.vm.as_mut() else {
            return Fs::default().finish(Err("RuntimeError: session closed".into()), false);
        };
        let result = (|| -> R<i32> {
            limited(vm.fs.input.len().saturating_add(stdin.len()), MAX)?;
            vm.charge(code.len().saturating_mul(8).saturating_add(stdin.len()))?;
            vm.fs.input.extend_from_slice(stdin);
            vm.tick()?;
            let block = syntax::parse(code)?;
            for st in block.iter() {
                if let syntax::Stmt::Eval(e) = st {
                    let v = vm.eval(e)?;
                    vm.display_result(v)?;
                } else if !matches!(vm.block(core::slice::from_ref(st))?, Flow::Next) {
                    return Err("SyntaxError: unexpected flow".into());
                }
            }
            Ok(0)
        })();
        let (reply, keep) = vm.complete(result, true);
        if !keep {
            self.vm = None;
        }
        reply
    }
}
