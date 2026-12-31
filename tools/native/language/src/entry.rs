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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Program<'a> {
    Python(&'a str),
    Pip,
}
fn program(name: &str) -> Option<Program<'_>> {
    match name.rsplit('/').next()? {
        name @ ("python" | "python3") => Some(Program::Python(name)),
        "pip" | "pip3" => Some(Program::Pip),
        _ => None,
    }
}

pub fn owns(name: &str) -> bool {
    program(name).is_some()
}

/// The selected input, after processing switches and the option terminator.
/// The tail in PythonOptions::args is passed through even when it looks like
/// another interpreter command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PythonInput<'a> {
    Stdin(&'a str),
    Code(&'a str),
    Module(&'a str),
    Compile,
    File(&'a str),
    Version,
    Missing(&'a str),
    Unknown(&'a str),
}

pub struct PythonOptions<'a> {
    pub index: usize,
    pub no_site: bool,
    pub ignore_env: bool,
    pub interactive: bool,
    pub quiet: bool,
    pub literal: bool,
    pub input: PythonInput<'a>,
    pub args: &'a [String],
    pub(crate) executable: &'a str,
    pub(crate) compiler: Option<bytecode::Compilation<'a>>,
}

fn options<'a>(argv: &'a [String], executable: &'a str) -> PythonOptions<'a> {
    use PythonInput::*;
    let mut opts = PythonOptions {
        index: 1,
        no_site: false,
        ignore_env: false,
        interactive: false,
        quiet: false,
        literal: false,
        input: Stdin(""),
        args: &[],
        compiler: None,
        executable,
    };
    // -c and -m consume either the rest of their switch group or one
    // following argument. Never interpret a script's own argv as options.
    'options: while let [first, rest @ ..] = &argv[opts.index..] {
        let word = first.as_str();
        if !opts.literal && word == "--" {
            opts.literal = true;
            opts.index += 1;
            continue;
        }
        opts.args = rest;
        if word == "-" {
            opts.input = Stdin(word);
            break;
        }
        if opts.literal || !word.starts_with('-') {
            opts.input = File(word);
            break;
        }
        if word == "--version" {
            opts.input = Version;
            break;
        }
        for (i, flag) in word.bytes().enumerate().skip(1) {
            match flag {
                b'B' | b'u' => (),
                b'S' => opts.no_site = true,
                b'E' => opts.ignore_env = true,
                b'i' => opts.interactive = true,
                b'q' => opts.quiet = true,
                b'c' | b'm' => {
                    let value = if i + 1 < word.len() {
                        &word[i + 1..]
                    } else if let [value, args @ ..] = rest {
                        opts.args = args;
                        value.as_str()
                    } else {
                        opts.input = Missing(if flag == b'c' { "-c" } else { "-m" });
                        break 'options;
                    };
                    opts.input = match (flag, value) {
                        (b'c', code) => Code(code),
                        (_, "py_compile") => {
                            opts.compiler = bytecode::Compilation::parse(opts.args);
                            Compile
                        }
                        (_, name) => Module(name),
                    };
                    break 'options;
                }
                _ => {
                    opts.input = if flag == b'V' { Version } else { Unknown(word) };
                    break 'options;
                }
            }
        }
        opts.index += 1;
        opts.args = &[];
    }
    opts
}

impl PythonOptions<'_> {
    /// Initial import order shared by sparse staging and sys.path. Relative
    /// entries are interpreted by the workspace at the time of lookup.
    pub fn search_roots<'a>(
        &self,
        cwd: &'a str,
        script_dir: Option<&'a str>,
        env: &'a BTreeMap<String, String>,
    ) -> impl Iterator<Item = alloc::borrow::Cow<'a, str>> {
        let env_path = if self.ignore_env {
            None
        } else {
            env.get("PYTHONPATH")
        };
        core::iter::once(script_dir.unwrap_or(cwd))
            .chain(
                env_path
                    .into_iter()
                    .flat_map(|s| s.split(':'))
                    .map(move |p| if p.is_empty() { cwd } else { p }),
            )
            .map(alloc::borrow::Cow::Borrowed)
            .chain((!self.no_site).then(|| wheel::site(env)))
    }
}

pub fn python_options(argv: &[String]) -> Option<PythonOptions<'_>> {
    match program(argv.first()?)? {
        Program::Python(name) => Some(options(argv, name)),
        Program::Pip => None,
    }
}
pub enum Command<'a> {
    Python(PythonOptions<'a>),
    Pip(&'a [String]),
}
pub fn command(argv: &[String]) -> Option<Command<'_>> {
    Some(match program(argv.first()?)? {
        Program::Pip => Command::Pip(&argv[1..]),
        Program::Python(name) => {
            let opts = options(argv, name);
            if opts.input == PythonInput::Module("pip") {
                Command::Pip(opts.args)
            } else {
                Command::Python(opts)
            }
        }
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
    fn start(req: NativeRequest, mut ctx: Context<'a>) -> R<Self> {
        let mut fs = Fs {
            snapshot: ctx.snapshot.take(),
            ..Default::default()
        };
        fs.init(req)?;
        Ok(Self::in_context(fs, &ctx))
    }
    pub(crate) fn in_context(fs: Fs, ctx: &Context<'a>) -> Self {
        let mut vm = Self::new(fs, ctx.cancelled);
        vm.timer = ctx.timer;
        vm.fs.workspace = ctx
            .timer
            .and_then(Timer::workspace_bytes)
            .map(|n| n.min(WORKSPACE_BYTES));
        vm.pid = ctx.pid;
        vm
    }
    pub(crate) fn exit(&mut self, result: R<i32>, interactive: bool) -> (R<i32>, bool) {
        match result {
            _ if self.interrupted
                || matches!(&result, Err(e) if e.kind() == "KeyboardInterrupt") =>
            {
                let _ = push(&mut self.fs.err, b"KeyboardInterrupt\n");
                (Ok(130), false)
            }
            Err(Exception::SystemExit(exit)) => {
                let status = match exit {
                    Exit::None => Ok(0),
                    Exit::Integer(n) => Ok(i32::from(n as u8)),
                    Exit::Boolean(b) => Ok(i32::from(b)),
                    Exit::Message(text) => Err(Exception::Error(text)),
                };
                (status, false)
            }
            other => (other, interactive),
        }
    }
    fn complete(&mut self, result: R<i32>, interactive: bool) -> (NativeResponse, bool) {
        let (mut result, mut keep) = self.exit(result, interactive);
        // Check the final exit status, including SystemExit. A failed batch
        // must not survive in an interactive session or publish a prefix.
        let staged = !self.fs.staged.is_empty();
        if staged && !self.fs.can_stage() && matches!(result, Ok(0)) {
            result =
                Err("OSError: staged output requires new files in existing directories".into());
        }
        let exhausted = self.left == 0 && matches!(&result, Err(e) if e.kind()=="TimeoutError");
        if self.fs.failed || exhausted || (staged && !matches!(result, Ok(0))) {
            self.fs.dirty.clear();
            self.fs.new_dirs.clear();
            self.fs.removed.clear();
            keep = false;
            if matches!(result, Ok(0)) {
                result = Err("OSError: output transaction failed".into());
            }
        }
        if !keep {
            self.finish_workers();
            self.arena.clear();
        }
        (self.fs.finish(result, keep), keep)
    }
}

// Decide ownership before touching a wire payload. Native children already
// own their bytes, so their path has no wire round trip.
fn selected(argv: &[String]) -> Option<R<Command<'_>>> {
    if argv.is_empty() || argv.len() > 1024 {
        return (argv.is_empty() || owns(&argv[0])).then(|| Err("invalid v1 request".into()));
    }
    command(argv).map(Ok)
}
fn dispatch(
    argv: Vec<String>,
    request: impl FnOnce() -> R<NativeRequest>,
    ctx: Context<'_>,
    native: bool,
) -> Option<NativeResponse> {
    let cmd = match selected(&argv)? {
        Ok(c) => c,
        Err(err) => return Some(failure(err)),
    };
    Some(match request() {
        Ok(workspace) => cmd.execute(workspace, ctx, native, None, None),
        Err(error) => failure(error),
    })
}

impl Command<'_> {
    /// Execute the command inspected during staging. The workspace carries
    /// only data and capabilities. Never substitute another argv after
    /// discovery or reinterpret a script argument as a new switch.
    pub fn invoke(self, workspace: NativeRequest, ctx: Context<'_>) -> NativeResponse {
        self.execute(workspace, ctx, true, None, None)
    }
    /// Diagnostic execution only. The trusted caller binds this stream to the
    /// activity, resolved command and kernel. Each frame includes its LF.
    /// Require a valid final seal even if the command succeeds.
    pub fn invoke_with_audit(
        self,
        workspace: NativeRequest,
        ctx: Context<'_>,
        emit: &mut dyn FnMut(&[u8]) -> bool,
    ) -> NativeResponse {
        self.execute(workspace, ctx, true, Some(emit), None)
    }
    /// The native bridge lends a read-only namespace for the duration of
    /// this invocation. Listing a directory never transfers file contents.
    pub fn invoke_in_workspace<'a>(
        self,
        workspace: NativeRequest,
        ctx: Context<'a>,
        paths: &'a dyn DirectoryView,
        emit: Option<&'a mut dyn FnMut(&[u8]) -> bool>,
    ) -> NativeResponse {
        self.execute(workspace, ctx, true, emit, Some(paths))
    }
    fn execute<'a>(
        self,
        workspace: NativeRequest,
        ctx: Context<'a>,
        native: bool,
        emit: Option<&'a mut dyn FnMut(&[u8]) -> bool>,
        paths: Option<&'a dyn DirectoryView>,
    ) -> NativeResponse {
        let audit = emit.map(|sink| vm::observe::Audit::begin(sink, ctx.pid, &workspace));
        let start = if workspace.argv.is_empty() {
            Vm::start(workspace, ctx)
        } else {
            Err("unexpected argv after command selection".into())
        };
        let mut vm = match start {
            Ok(vm) => vm,
            Err(err) => {
                let response = failure(err);
                if let Some(audit) = audit {
                    audit.borrow_mut().end(&response, None)
                }
                return response;
            }
        };
        vm.audit = audit;
        vm.paths = paths;
        if native {
            vm.schedule();
        }
        let mut result = if native {
            vm.checkpoint().and_then(|_| vm.main(self))
        } else {
            vm.main(self)
        };
        if native
            && vm.timer.is_some()
            && let Err(err) = vm.checkpoint()
        {
            result = Err(err)
        }
        if let Err(error) = &result {
            vm.observed_exit(error);
        }
        let response = vm.complete(result, false).0;
        if let Some(audit) = vm.audit.take() {
            audit.borrow_mut().end(&response, Some(vm.left))
        }
        response
    }
}

fn failure(err: Exception) -> NativeResponse {
    Fs::default().finish(Err(err), false)
}

pub fn invoke_native(mut req: NativeRequest, ctx: Context<'_>) -> Option<NativeResponse> {
    dispatch(core::mem::take(&mut req.argv), || Ok(req), ctx, true)
}
/// Same selection rules as invoke_native. No VM is started for unknown
/// commands. A caller must reject a missing stream on a selected invocation.
pub fn invoke_native_with_audit(
    mut req: NativeRequest,
    ctx: Context<'_>,
    emit: &mut dyn FnMut(&[u8]) -> bool,
) -> Option<NativeResponse> {
    let argv = core::mem::take(&mut req.argv);
    let cmd = match selected(&argv)? {
        Ok(c) => c,
        Err(err) => {
            let r = failure(err);
            vm::observe::Audit::begin(emit, ctx.pid, &req)
                .borrow_mut()
                .end(&r, None);
            return Some(r);
        }
    };
    Some(cmd.invoke_with_audit(req, ctx, emit))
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
    let mut req = match parse(request) {
        Ok(req) => req,
        Err(e) => return Some(wire(failure(e))),
    };
    dispatch(
        core::mem::take(&mut req.argv),
        || decode_request(req),
        Context {
            cancelled,
            timer,
            pid,
            snapshot: None,
        },
        false,
    )
    .map(wire)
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
    ) -> Result<Self, String> {
        let req = parse(request).map_err(Exception::into_text)?;
        Self::new_native(
            decode_request(req).map_err(Exception::into_text)?,
            Context {
                cancelled,
                timer,
                ..Default::default()
            },
        )
    }
    pub fn new_native(mut req: NativeRequest, ctx: Context<'a>) -> Result<Self, String> {
        let argv = core::mem::take(&mut req.argv);
        let opts = python_options(&argv)
            .filter(|_| argv.len() == 1)
            .ok_or("expected a Python session")?;
        let mut vm = Vm::start(req, ctx).map_err(Exception::into_text)?;
        vm.start_main(&opts, "", None)
            .map_err(Exception::into_text)?;
        vm.echo = Echo::TopLevel;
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
            return failure("RuntimeError: session closed".into());
        };
        let result = (|| -> R<i32> {
            limited(vm.fs.input.len().saturating_add(stdin.len()), MAX)?;
            vm.charge(code.len().saturating_mul(8).saturating_add(stdin.len()))?;
            vm.fs.input.extend_from_slice(stdin);
            vm.tick()?;
            vm.run_top(&syntax::parse(code)?)?;
            Ok(0)
        })();
        let (reply, keep) = vm.complete(result, true);
        if !keep {
            self.vm = None;
        }
        reply
    }
}

#[test]
fn session_exhaustion_is_terminal_across_cells() {
    let mut py = Interpreter::new(
        br#"{"v":1,"argv":["python"],"cwd":"/work"}"#,
        &|| false,
        None,
    )
    .unwrap();
    let vm = py.vm.as_mut().unwrap();
    assert_eq!(vm.left, 1_000_000_000);
    vm.left = 1024;
    assert_eq!(py.execute_native("x=7", b"").status, 0);
    let left = py.vm.as_ref().unwrap().left;
    assert!(left > 0 && left < 1024);
    let r = py.execute_native("open('before','w').write('a')\nwhile True:\n x+=1", b"");
    assert!(r.writes.is_empty() && py.is_closed());
    assert_eq!(r.stderr, b"TimeoutError: instruction limit\n");
    assert_eq!(py.execute_native("pass", b"").status, 1);
}
