use super::*;
mod classes;
mod compact;
mod console;
mod modules;
pub(crate) mod observe;
const STEPS: usize = 1_000_000_000;
const VERSION_TEXT: &[u8] = b"Python 3 (AgentOS native subset)\n";
mod recycle;
mod sets;
use sets::Members;
mod table;
use syntax::{Block, E, Ex, Stmt};
pub(crate) use table::{Slot, Table};

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum V {
    Isolated,
    Numeric(Rc<array::View>),
    Npi(i64),
    Npf(f64),
    Dtype(array::Kind),
    OGrid,
    Stamp(crate::data::Date),
    Delta(i64),
    Range(span::Span),
    Nil,
    B(bool),
    I(i64),
    Fraction(i64, i64),
    Decimal(decimal::Number),
    F(f64),
    S(Rc<str>),
    Path(Rc<str>),
    Bytes(Rc<[u8]>),
    Obj(usize),
    Bound(usize, usize),
    Module(String),
    Builtin(String),
    Method(Box<V>, String),
    Exc(Exception),
    Slice(Option<i64>, Option<i64>, Option<i64>),
}
use V::*;
impl V {
    pub fn text(x: impl AsRef<str>) -> Self {
        S(x.as_ref().into())
    }
    pub fn string(&self) -> R<&str> {
        match self {
            S(s) => Ok(s),
            _ => Err("TypeError: expected str".into()),
        }
    }
    pub fn int(&self) -> R<i64> {
        match self {
            I(n) | Npi(n) => Ok(*n),
            B(b) => Ok(*b as i64),
            _ => Err("TypeError: expected int".into()),
        }
    }
    pub fn num(&self) -> R<f64> {
        match self {
            Fraction(n, d) => Ok(*n as f64 / *d as f64),
            Decimal(n) => n
                .decimal_string()
                .parse()
                .map_err(|_| "ValueError: decimal conversion".into()),
            F(f) | Npf(f) => Ok(*f),
            _ => self.int().map(|n| n as f64),
        }
    }
    pub fn id(&self) -> R<usize> {
        match self {
            Obj(j) => Ok(*j),
            _ => Err("TypeError: expected object".into()),
        }
    }
}
#[derive(Clone)]
pub(crate) struct Func {
    pub decl: Rc<syntax::Declaration>,
    pub parent: usize,
    pub args: Vec<(String, Option<V>)>,
    pub body: Block,
    pub async_: bool,
}
pub(crate) enum Object {
    Vacant,
    CsvWriter(V, char),
    Until(Option<Box<(V, V)>>),
    SetIter(usize, usize, core::cell::Cell<usize>),
    RangeIter(span::Span, core::cell::Cell<usize>),
    Iter(Vec<V>, core::cell::Cell<usize>),
    Enumerate(Option<tasks::Values>, Option<i64>),
    Hash(Box<sha2::Sha256>),
    Pattern(Rc<fancy_regex::Regex>),
    Groups(Vec<V>),
    Executor {
        limit: usize,
        closed: bool,
        image: Option<Arc<bytecode::pool::Image>>,
    },
    Future(Option<R<V>>),
    Completed(Rc<subprocess::Process>),
    Database(Option<Box<database::Db>>),
    Cursor(database::Rows),
    FrameQuery(Option<Box<database::frames::Connection>>),
    Async(tasks::Awaitable),
    Grid(crate::grid::Tensor),
    Picture(crate::picture::Picture),
    Data(crate::data::Data),

    Seq(char, Vec<V>),
    Map(Table),
    Set(Members),
    Function(Func),
    Class(String, usize),
    Instance(usize, Kw),
    Graph(Box<rdf::Store>),
    TermValue(Box<rdf::Term>),
    Signature(String),
    Symbol(Box<convex::Node>),
    Generator(Option<Box<tasks::Task>>, bool),
    Deque(alloc::collections::VecDeque<V>),
    File {
        path: String,
        pos: core::cell::Cell<usize>,
        mode: String,
        closed: bool,
    },
}
use Object::*;
#[derive(Default)]
pub(crate) struct Scope {
    pub vars: BTreeMap<String, V>,
    package_dir: Option<String>,
    parent: Option<usize>,
    bindings: BTreeMap<String, usize>,
    captured: bool,
    class: bool,
    frame_charge: usize,
}
// A retained cell displays its top-level expressions. The command-line
// interactive compiler also displays expressions inside a compound suite.
pub(super) enum Echo {
    Off,
    TopLevel,
    Interactive,
}

pub(crate) struct Vm<'a> {
    pub fs: Fs,
    pub paths: Option<&'a dyn DirectoryView>,
    pub(crate) audit: Option<observe::Observer<'a>>,
    pub rng: Option<random::Generator>,
    pub timer: Option<&'a dyn Timer>,
    pub pid: Option<core::num::NonZeroU32>,
    pub tasks: tasks::Scheduler,
    pub workers: BTreeMap<usize, (usize, wagent_native_protocol::Child<'a>)>,
    pub arena: Vec<Object>,
    recycler: recycle::Recycler,
    pub scopes: Vec<Scope>,
    pub at: usize,
    pub modules: BTreeMap<String, usize>,
    pub factories: BTreeMap<usize, V>,
    pub patterns: BTreeMap<String, Rc<fancy_regex::Regex>>,
    pub exe: String,
    nesting: usize,
    stack_base: usize,
    pub argv: V,
    pub search: V,
    pub exc: Option<Exception>,
    pub left: usize,
    deadline: Option<u64>,
    next_yield: usize,
    pub depth: usize,
    pub budget: usize,
    pub reclaimed: Rc<core::cell::Cell<usize>>,
    pub interrupted: bool,
    pub(super) echo: Echo,
    pub cancelled: &'a dyn Fn() -> bool,
}
pub type Kw = BTreeMap<String, V>;
enum Source<'a> {
    Code(&'a str),
    File(&'a str, &'a [u8]),
    Stdin(&'a [u8]),
    Bundled(&'a str, &'a str),
}

pub enum Flow {
    Next,
    Return(V),
    Break,
    Continue,
}
use Flow::*;

impl<'a> Vm<'a> {
    pub fn new(fs: Fs, cancelled: &'a dyn Fn() -> bool) -> Self {
        Self {
            fs,
            paths: None,
            rng: None,
            audit: None,
            cancelled,
            interrupted: false,
            echo: Echo::Off,
            timer: None,
            pid: None,
            tasks: tasks::Scheduler::default(),
            workers: BTreeMap::new(),
            arena: vec![],
            recycler: Default::default(),
            scopes: vec![Scope::default()],
            at: 0,
            modules: BTreeMap::new(),
            factories: BTreeMap::new(),
            patterns: BTreeMap::new(),
            search: Nil,
            exe: "python3".into(),
            nesting: 0,
            stack_base: 0,
            argv: Nil,
            exc: None,
            left: STEPS,
            deadline: None,
            next_yield: 0,
            depth: 0,
            budget: 32 * MAX,
            reclaimed: Default::default(),
        }
    }
    pub(super) fn interrupt(&mut self) -> Exception {
        self.interrupted = true;
        self.left = self.left.min(65536);
        self.next_yield = 0;
        "KeyboardInterrupt".into()
    }
    // Only the native dispatcher can opt in. One absolute scheduler
    // deadline, one monotonically decreasing fuel account across all yields.
    pub(super) fn schedule(&mut self) {
        if self.deadline.is_none()
            && let Some(timer) = self.timer
            && let Some(end) = timer.execution_deadline_ns()
        {
            self.deadline = Some(end);
            self.next_yield = self.left.saturating_sub(65536);
            if self.fs.workspace.is_some_and(|n| n > MAX) {
                self.fs.output = timer.file_output();
            }
        }
    }
    pub fn checkpoint(&mut self) -> R<()> {
        if self.interrupted {
            return Ok(());
        }
        if (self.cancelled)() {
            return Err(self.interrupt());
        }
        if let (Some(end), Some(clock)) = (self.deadline, self.timer) {
            if clock.now_ns() >= end {
                self.left = 0;
                return Err("TimeoutError: execution deadline".into());
            }
            if self.left != 0 && self.left <= self.next_yield {
                self.next_yield = self.left.saturating_sub(65536);
                clock.yield_now();
                if (self.cancelled)() {
                    return Err(self.interrupt());
                }
                if clock.now_ns() >= end {
                    self.left = 0;
                    return Err("TimeoutError: execution deadline".into());
                }
            }
        }
        Ok(())
    }
    #[inline]
    pub fn tick(&mut self) -> R<()> {
        if self.deadline.is_some() {
            if self.left & 1023 == 0 || self.left <= self.next_yield {
                self.checkpoint()?;
            }
        } else if !self.interrupted && (self.cancelled)() {
            return Err(self.interrupt());
        }
        self.left = self
            .left
            .checked_sub(1)
            .ok_or("TimeoutError: instruction limit")?;
        Ok(())
    }
    pub fn charge(&mut self, n: usize) -> R<()> {
        self.budget += self.reclaimed.replace(0);
        self.budget = self
            .budget
            .checked_sub(n)
            .ok_or("MemoryError: allocation budget")?;
        Ok(())
    }
    fn object_charge(&self, o: &mut Object) -> R<usize> {
        let size = match &*o {
            Seq(_, v) | Iter(v, _) => v.len(),
            Map(v) => v.len() * 2,
            Set(v) => {
                limited(v.len(), ITEMS)?;
                return Ok(128 + v.cost());
            }
            _ => 2,
        };
        limited(size, ITEMS * 2)?;
        let extra = match o {
            Map(v) => {
                v.order = v.initial_order(self);
                v.order.len()
            }
            _ => 0,
        };
        Ok(128 + size * core::mem::size_of::<V>() + extra * 4)
    }
    pub fn alloc(&mut self, mut o: Object) -> R<V> {
        // Arrow tables and schemas are retained by the arena. Charge the
        // owned frame and labels even when the input was compressed, or a
        // caller keeps reading the same file. Schema views share the layout.
        match &o {
            Data(data::Data::Arrow(frame, fields)) => {
                frame.check()?;
                self.charge((frame.rows.len() + 1) * (frame.cols.len() + 1) * 64)?;
                self.charge(fields.iter().map(|(name, ..)| name.len() * 2).sum())?;
            }
            Data(data::Data::Schema(fields)) => {
                self.charge(fields.iter().map(|(name, ..)| name.len() + 64).sum())?;
            }
            Data(data::Data::ParquetFile(_, layout)) => {
                self.charge(layout.fields.iter().map(|(name, ..)| name.len() + 64).sum())?;
            }
            _ => {}
        }
        let charge = self.object_charge(&mut o)?;
        self.charge(charge)?;
        if let Function(f) = &o {
            self.scopes[f.parent].captured = true;
        }
        let i = self.recycler.insert(&mut self.arena, o, charge);
        self.allocated(i);
        Ok(Obj(i))
    }
    pub fn list(&mut self, v: Vec<V>) -> R<V> {
        self.alloc(Seq('[', v))
    }
    pub fn define(&mut self, name: &str, v: V) {
        self.binding(name, &v);
        let s = self.scopes[self.at]
            .bindings
            .get(name)
            .copied()
            .unwrap_or(self.at);
        let vars = &mut self.scopes[s].vars;
        if let Some(old) = vars.get_mut(name) {
            *old = v;
        } else {
            vars.insert(name.into(), v);
        }
    }
    // A suspended coroutine, imported module or closure may keep a scope.
    // Only recycle an uncaptured synchronous frame at the top of the stack.
    pub(super) fn leave_local(&mut self, caller: usize) {
        if self.at + 1 == self.scopes.len() && !self.scopes[self.at].captured {
            // Release only the charge for the dropped bindings. The values
            // they reference may still be in the arena or held by the caller.
            let frame = self.scopes.pop().unwrap();
            self.budget += frame.frame_charge;
        }
        self.at = caller;
    }
    pub fn lookup(&self, n: &str) -> Option<V> {
        let mut s = Some(self.at);
        while let Some(i) = s {
            let sc = &self.scopes[i];
            let t = sc.bindings.get(n).copied().unwrap_or(i);
            if let Some(v) = self.scopes[t].vars.get(n) {
                return Some(v.clone());
            }
            s = sc.parent;
        }
        None
    }
    pub(crate) fn start_main(
        &mut self,
        opts: &PythonOptions<'_>,
        name: &str,
        script_dir: Option<&str>,
    ) -> R<()> {
        // sys.argv and sys.path are mutable Python lists shared by the
        // initializer, __main__ and later cells. Keep one identity per VM.
        limited(
            opts.args
                .iter()
                .fold(name.len(), |n, s| n.saturating_add(s.len())),
            MAX,
        )?;
        let args = core::iter::once(V::text(name))
            .chain(opts.args.iter().map(V::text))
            .collect();
        self.exe = opts.executable.into();
        self.argv = self.list(args)?;
        let mut paths = vec![];
        let mut bytes = 0usize;
        for path in opts.search_roots(&self.fs.cwd, script_dir, &self.fs.env) {
            limited(paths.len() + 1, ITEMS)?;
            bytes = bytes.saturating_add(path.len());
            limited(bytes, MAX)?;
            paths.push(V::text(path));
        }
        self.search = self.list(paths)?;
        self.define("__name__", V::text("__main__"));
        Ok(())
    }

    pub fn main(&mut self, cmd: Command<'_>) -> R<i32> {
        self.tick()?;
        let opts = match cmd {
            Command::Pip(args) => return self.pip(args),
            Command::Python(opts) => opts,
        };
        use PythonInput::*;
        let code = match opts.input {
            Version => {
                push(&mut self.fs.out, VERSION_TEXT)?;
                return Ok(0);
            }
            Unknown(flag) | Missing(flag) => {
                let msg = if matches!(opts.input, Missing(_)) {
                    format!("Argument expected for the {flag} option\n")
                } else {
                    format!("Unknown option: {flag}\n")
                };
                push(&mut self.fs.err, msg.as_bytes())?;
                return Ok(2);
            }
            Compile => return self.py_compile(opts.compiler),
            Code(text) => {
                self.start_main(&opts, "-c", None)?;
                self.parse_at(Source::Code(text))
            }
            Stdin(name) => {
                self.start_main(&opts, name, None)?;
                if opts.interactive {
                    return self.console(!opts.quiet);
                }
                self.define("__file__", V::text("<stdin>"));
                let raw = core::mem::take(&mut self.fs.input);
                self.parse_at(Source::Stdin(&raw))
            }
            Module(name) => {
                // A package initializer sees the original argument tail, with
                // "-m" in place of the file still being located.
                self.start_main(&opts, "-m", None)?;
                let (path, package) = self.module_entry(name)?;
                let Seq(_, argv) = &mut self.arena[self.argv.id()?] else {
                    return Err("TypeError: sys.argv must be a list".into());
                };
                *argv.first_mut().ok_or("IndexError: sys.argv is empty")? = V::text(&path);
                self.define("__package__", V::text(package));
                self.define("__file__", V::text(&path));
                self.parse_path(&path)
            }
            File(name) => {
                let path = self.fs.path(name)?;
                self.start_main(&opts, name, Some(parent(&path)))?;
                self.define("__file__", V::text(&path));
                let bytes = match self.fs.readable(&path) {
                    Ok(data) => data.clone(),
                    Err(e) => {
                        let cmd = opts.executable;
                        push(
                            &mut self.fs.err,
                            format!("{cmd}: can't open file '{path}': {e}\n").as_bytes(),
                        )?;
                        return Ok(2);
                    }
                };
                if path.ends_with(".pyc") {
                    {
                        self.audit_gap("bytecode");
                        bytecode::load(&bytes)
                    }
                } else {
                    self.parse_at(Source::File(&path, &bytes))
                }
            }
        };
        let result = code.and_then(|body| self.top_level(&body, !opts.interactive));
        if opts.interactive {
            if let Err(error) = result {
                self.console_error(error)?;
            }
            self.console(false)
        } else {
            result.map(|()| 0)
        }
    }

    pub(super) fn run_top(&mut self, block: &Block) -> R<()> {
        self.top_level(block, false)
    }

    fn top_level(&mut self, block: &Block, terminal: bool) -> R<()> {
        match self.run_frame(block, terminal)? {
            Next => Ok(()),
            _ => Err("SyntaxError: flow outside block".into()),
        }
    }

    fn parse_path(&mut self, path: &str) -> R<Block> {
        let bytes = self.fs.readable(path)?.clone();
        self.parse_at(Source::File(path, &bytes))
    }

    fn absolute_module(&self, name: &str) -> R<String> {
        let suffix = name.trim_start_matches('.');
        let level = name.len() - suffix.len();
        if level == 0 {
            return Ok(name.into());
        }
        let Some(S(package)) = self.lookup("__package__") else {
            return Err("ImportError: relative import without a package".into());
        };
        let mut base = package.as_ref();
        for _ in 1..level {
            base = base
                .rsplit_once('.')
                .ok_or("ImportError: beyond top-level package")?
                .0;
        }
        if base.is_empty() {
            return Err("ImportError: relative import without a package".into());
        }
        Ok(if suffix.is_empty() {
            base.into()
        } else {
            format!("{base}.{suffix}")
        })
    }
    fn run(&mut self, body: &Block) -> R<Flow> {
        self.run_frame(body, false)
    }
    fn run_frame(&mut self, body: &Block, terminal: bool) -> R<Flow> {
        if self.depth + self.stack_base >= 44 {
            return Err("RecursionError: maximum nesting".into());
        }
        self.depth += 1;
        let site = self.current_site();
        let result = self.statements(body, terminal);
        self.restore(site);
        self.depth -= 1;
        result
    }
    pub fn block(&mut self, body: &[Stmt]) -> R<Flow> {
        self.statements(body, false)
    }
    fn statements(&mut self, body: &[Stmt], terminal: bool) -> R<Flow> {
        use Stmt as T;
        for (i, st) in body.iter().enumerate() {
            let (_, guard) = self.position(st);
            if self.depth == 1
                && self.at == 0
                && matches!(st, T::While(..))
                && let Some(flow) = self.region(&body[i..], terminal)
            {
                return flow;
            }
            self.tick()?;
            let f = match st {
                T::Eval(e) => {
                    let value = self.eval(e)?;
                    if self.at == 0
                        && match self.echo {
                            Echo::Off => false,
                            Echo::TopLevel => self.depth == 1,
                            Echo::Interactive => true,
                        }
                    {
                        self.display_result(value)?;
                    }
                    Next
                }
                T::Set(vars, op, e) => {
                    let mut v = self.eval(e)?;
                    for a in vars {
                        if op != "=" {
                            let prev = self.eval(a)?;
                            v = self.bin(&op[..op.len() - 1], prev, v)?
                        }
                        self.assign(a, v.clone())?
                    }
                    Next
                }
                T::For(a, s, b, other) => {
                    let seq = self.eval(s)?;
                    let mut values = self.iter_values(&seq)?;
                    let mut normal = true;
                    let boundary = self.recycler.boundary();
                    loop {
                        let next = values.advance_into(self, a)?;
                        if !self.branch("for", next) {
                            break;
                        }
                        self.tick()?;
                        self.recycle(boundary)?;
                        let flow = self.run(b);
                        if let tasks::Values::Observed(id, _) = &values {
                            self.iteration_done(*id, &flow)
                        }
                        match flow? {
                            Break => {
                                normal = false;
                                break;
                            }
                            Return(v) => return Ok(Return(v)),
                            _ => {}
                        }
                    }
                    if normal { self.run(other)? } else { Next }
                }
                T::While(c, b, other) => {
                    let boundary = self.recycler.boundary();
                    loop {
                        self.tick()?;
                        self.recycle(boundary)?;
                        let t = self.eval(c)?;
                        if !self.branch("while", self.truth(&t)) {
                            break self.run(other)?;
                        }
                        match self.run(b)? {
                            Break => break Next,
                            Return(v) => return Ok(Return(v)),
                            _ => {}
                        }
                    }
                }
                T::If(c, b, no) => {
                    let v = self.eval(c)?;
                    self.run(
                        if self.branch(if guard { "suite" } else { "if" }, self.truth(&v)) {
                            b
                        } else {
                            no
                        },
                    )?
                }
                T::Yield(_) => return Err("SyntaxError: unexpected yield".into()),
                T::Return(x) => return Ok(Return(self.eval(x)?)),
                T::Break => {
                    self.branch("break", true);
                    return Ok(Break);
                }
                T::Continue => {
                    self.branch("continue", true);
                    return Ok(Continue);
                }
                T::Class(name, body) => {
                    self.class_body(name, body)?;
                    Next
                }
                T::Fn(decl, args, b, async_) => {
                    let mut params = vec![];
                    for (k, e) in args {
                        params.push((k.clone(), e.as_ref().map(|x| self.eval(x)).transpose()?))
                    }
                    let v = self.alloc(Function(Func {
                        decl: decl.clone(),
                        args: params,
                        parent: self.lexical_parent(),
                        body: b.clone(),
                        async_: *async_,
                    }))?;
                    self.define(&decl.name, v);
                    Next
                }
                T::Import(from, m, alias) => {
                    let (name, v) = if from.is_empty() {
                        self.import(m)?;
                        if alias.is_empty() {
                            let base = m.split('.').next().unwrap();
                            (base, Module(base.into()))
                        } else {
                            (alias.as_str(), Module(m.clone()))
                        }
                    } else {
                        let from = self.absolute_module(from)?;
                        (
                            if alias.is_empty() { m } else { alias }.as_str(),
                            self.import_member(&from, m)?,
                        )
                    };
                    self.define(name, v);
                    Next
                }
                T::Scope(k, n) => {
                    let mut j = self.at;
                    while let Some(outer) = self.scopes[j].parent {
                        j = outer;
                        if k == "nonlocal" && self.scopes[j].vars.contains_key(n) {
                            break;
                        }
                    }
                    self.scopes[self.at].bindings.insert(n.clone(), j);
                    Next
                }
                T::With(_, _, true) => {
                    return Err("SyntaxError: async with outside coroutine".into());
                }
                T::With(items, b, false) => {
                    let mut resources = vec![];
                    let mut res = (|| {
                        for (e, name) in items {
                            let manager = self.eval(e)?;
                            let (val, exit) = self.enter(&manager)?;
                            resources.push((manager, exit));
                            if let Some(a) = name {
                                self.assign(a, val)?;
                            }
                        }
                        self.run(b)
                    })();
                    for (manager, exit) in resources.into_iter().rev() {
                        res = self.exit_context(manager, exit, res);
                    }
                    res?
                }
                T::Assert(e, m) => {
                    let v = self.eval(e)?;
                    if !self.truth(&v) {
                        let msg = if let Some(m) = m {
                            let val = self.eval(m)?;
                            format!(": {}", self.show(&val, false)?)
                        } else {
                            String::new()
                        };
                        return Err(format!("AssertionError{msg}").into());
                    }
                    Next
                }
                T::Raise(e) => {
                    return Err(if let Some(e) = e {
                        match self.eval(e)? {
                            Exc(e) => e,
                            Builtin(s) if s == "SystemExit" => Exception::SystemExit(Exit::None),
                            Builtin(s) => s.into(),
                            _ => "TypeError: exceptions must derive from BaseException".into(),
                        }
                    } else {
                        self.exc
                            .clone()
                            .unwrap_or_else(|| "RuntimeError: No active exception".into())
                    });
                }
                T::Try(b, catches, other, fin) => {
                    let mut res = self.run(b);
                    if let Err(e) = res.as_ref() {
                        if self.left == 0 || self.budget == 0 {
                            return res;
                        }
                        if let Some((_, n, handler)) =
                            catches.iter().find(|(v, _, _)| tasks::catches(self, v, e))
                        {
                            if !n.is_empty() {
                                self.define(n, Exc(e.clone()))
                            }
                            let old = self.exc.replace(e.clone());
                            res = self.run(handler);
                            self.exc = old;
                        }
                    } else if matches!(res, Ok(Next)) {
                        res = self.run(other)
                    }
                    match self.run(fin)? {
                        Next => res?,
                        v => v,
                    }
                }
                T::Pass => Next,
            };
            if !matches!(f, Next) {
                return Ok(f);
            }
        }
        Ok(Next)
    }
    pub fn assign(&mut self, a: &Ex, val: V) -> R<()> {
        match a.as_ref() {
            E::Atom(n) => {
                self.define(n, val);
                Ok(())
            }
            E::Collect('(' | '[', v) => {
                let items = self.consume(&val)?;
                if v.len() != items.len() {
                    return Err("ValueError: unpacking length".into());
                }
                for (k, x) in v.iter().zip(items) {
                    self.assign(k, x)?
                }
                Ok(())
            }
            E::Dot(a, attr) => {
                let name = match self.eval(a)? {
                    Obj(id) => return self.assign_attr(id, attr, val),
                    Module(name) => name,
                    _ => return Err("AttributeError: object is read only".into()),
                };
                let id = *self
                    .modules
                    .get(&name)
                    .ok_or("AttributeError: read-only native module")?;
                if !self.scopes[id].vars.contains_key(attr) {
                    self.charge(128 + attr.len())?
                }
                self.scopes[id].vars.insert(attr.clone(), val);
                Ok(())
            }
            E::Index(a, b) => {
                let x = self.eval(a)?;
                let i = self.eval(b)?;
                self.put(x, i, val)
            }
            _ => Err("SyntaxError: unsupported assignment target".into()),
        }
    }
    pub fn eval(&mut self, e: &Ex) -> R<V> {
        self.tick()?;
        if self.depth + self.stack_base >= 56 {
            return Err("RecursionError: expression depth".into());
        }
        self.depth += 1;
        let (site, _) = self.position(e.as_ref());
        let res = self.expr(e);
        self.restore(site);
        self.depth -= 1;
        res
    }
    fn load_name(&self, n: &str) -> R<V> {
        match self.lookup(n) {
            Some(Isolated) => {
                return Err(format!("TypeError: {n} is private to the parent process").into());
            }
            value => value,
        }
        .or_else(|| builtin(n).then(|| Builtin(n.into())))
        .ok_or_else(|| format!("NameError: name '{n}' is not defined").into())
    }
    fn operand(&mut self, operand: &syntax::Operand) -> R<V> {
        use syntax::Operand::*;
        match operand {
            Name(n) => self.load_name(n),
            Integer(n) => Ok(I(*n)),
            Float(f) => Ok(F(*f)),
            Expr(e) => self.eval(e),
        }
    }
    fn expr(&mut self, e: &Ex) -> R<V> {
        match e.as_ref() {
            E::Atom(n) => match n.as_str() {
                "True" => Ok(B(true)),
                "False" => Ok(B(false)),
                "None" => Ok(Nil),
                _ if n.as_bytes()[0].is_ascii_digit() || n.starts_with('.') => {
                    let clean;
                    let s = if n.contains('_') {
                        clean = n.replace('_', "");
                        clean.as_str()
                    } else {
                        n.as_str()
                    };
                    for (p, radix) in [
                        ("0o", 8),
                        ("0O", 8),
                        ("0b", 2),
                        ("0B", 2),
                        ("0x", 16),
                        ("0X", 16),
                    ] {
                        if let Some(x) = s.strip_prefix(p) {
                            return i64::from_str_radix(x, radix)
                                .map(I)
                                .map_err(|_| "SyntaxError: bad integer literal".into());
                        }
                    }
                    if s.contains(['.', 'e', 'E']) {
                        s.parse()
                            .map(F)
                            .map_err(|_| "SyntaxError: invalid float".into())
                    } else {
                        s.parse()
                            .map(I)
                            .map_err(|_| "OverflowError: integer literal".into())
                    }
                }
                _ => self.load_name(n),
            },
            E::Text(s) => {
                self.charge(s.len())?;
                Ok(V::text(s))
            }
            E::Bytes(b) => {
                self.charge(b.len())?;
                Ok(Bytes(b.clone().into()))
            }
            E::Fmt(parts) => {
                let mut s = String::new();
                for (x, fmt) in parts {
                    let v = self.eval(x)?;
                    s += &if fmt.is_empty() || fmt == "!r" {
                        self.str_value(&v, fmt == "!r")?
                    } else {
                        self.format(&v, fmt)?
                    };
                    limited(s.len(), MAX)?
                }
                Ok(V::text(s))
            }
            E::Unary(op, e) => {
                let x = self.eval(e)?;
                match op.as_str() {
                    "not" => Ok(B(!self.truth(&x))),
                    "-" => self.bin("-", I(0), x),
                    "+" => Ok(x),
                    "~" => Ok(I(!x.int()?)),
                    _ => Err("NotImplementedError: await".into()),
                }
            }
            E::Choice(c, a, b) => {
                let v = self.eval(c)?;
                self.eval(if self.branch("choice", self.truth(&v)) {
                    a
                } else {
                    b
                })
            }
            E::Arithmetic(op, a, b) => {
                let x = self.operand(a)?;
                let y = self.operand(b)?;
                self.bin(op, x, y)
            }
            E::Binary(op, a, b) => {
                if matches!(op.as_str(), "==" | "!=" | "<" | ">" | ">=" | "<=")
                    && let E::Binary(prev, left, middle) = a.as_ref()
                    && matches!(prev.as_str(), "==" | "!=" | "<" | ">" | ">=" | "<=")
                {
                    let l = self.eval(left)?;
                    let m = self.eval(middle)?;
                    let lower = self.bin(prev, l, m.clone())?;
                    if !self.branch("chain", self.truth(&lower)) {
                        return Ok(lower);
                    }
                    let r = self.eval(b)?;
                    return self.bin(op, m, r);
                }
                let x = self.eval(a)?;
                if op == "and" || op == "or" {
                    if self.branch(if op == "or" { "or" } else { "and" }, self.truth(&x))
                        == (op == "or")
                    {
                        return Ok(x);
                    }
                    return self.eval(b);
                }
                let y = self.eval(b)?;
                if self.audit.is_some() && matches!(op.as_str(), "in" | "not in") {
                    return self.observe_op(op, x, y);
                }
                self.bin(op, x, y)
            }
            E::Dot(a, n) => {
                let v = self.eval(a)?;
                self.getattr(v, n)
            }
            E::Index(a, b) => {
                let v = self.eval(a)?;
                let k = self.eval(b)?;
                if self.audit.is_some()
                    && (self.tensor(&v).is_some() || matches!(&v, Builtin(_) | Numeric(_) | OGrid))
                {
                    return self.observe_op("index", v, k);
                }
                self.get(v, k)
            }
            E::Slice(a, b, c) => {
                let mut part = |e: &Option<Ex>| e.as_ref().map(|v| self.eval(v)?.int()).transpose();
                let (start, stop, step) = (part(a)?, part(b)?, part(c)?);
                self.slice_args(start, stop, step);
                Ok(Slice(start, stop, step))
            }
            E::Collect(k, items) => {
                let mut v = vec![];
                for x in items {
                    v.push(self.eval(x)?)
                }
                if *k == 's' {
                    self.build_set(v, sets::folded(items))
                } else {
                    self.collect(*k, v)
                }
            }
            E::Generator(body) => {
                let Stmt::For(_, first, _, _) = &body[0] else {
                    unreachable!()
                };
                let outer = self.eval(first)?;
                let iter = self.iter_values(&outer)?;
                self.charge(256)?;
                let scope = self.scopes.len();
                self.scopes.push(Scope {
                    parent: Some(self.at),
                    frame_charge: 256,
                    ..Scope::default()
                });
                self.generator(scope, body.clone(), Some(iter))
            }
            E::Comp(k, item, clauses) => {
                self.charge(256)?;
                // Evaluate the outermost iterable in the caller. All remaining
                // clauses run in one local scope with the earlier targets bound.
                let a = self.eval(&clauses[0].iterable)?;
                let it = self.iter_values(&a)?;
                let mut out = vec![];
                let old = self.at;
                self.at = self.scopes.len();
                self.scopes.push(Scope {
                    parent: Some(old),
                    ..Scope::default()
                });
                let result = (|| -> R<V> {
                    let mut stack = vec![it];
                    'advance: while let Some(i) = stack.len().checked_sub(1) {
                        let clause = &clauses[i];
                        if !stack[i].advance_into(self, &clause.target)? {
                            stack.pop();
                            continue;
                        }
                        for cond in &clause.filters {
                            let ok = self.eval(cond)?;
                            if !self.branch("filter", self.truth(&ok)) {
                                continue 'advance;
                            }
                        }
                        if let Some(next) = clauses.get(i + 1) {
                            let values = self.eval(&next.iterable)?;
                            stack.push(self.iter_values(&values)?);
                            continue;
                        }
                        limited(out.len() + if *k == '{' { 2 } else { 1 }, ITEMS)?;
                        let value = self.eval(item)?;
                        if *k == '{' {
                            out.extend(self.items(&value)?)
                        } else {
                            out.push(value)
                        }
                    }
                    self.collect(*k, out)
                })();
                self.leave_local(old);
                result
            }
            E::Lambda(params, e) => {
                let mut args = vec![];
                for (k, e) in params {
                    args.push((k.clone(), e.as_ref().map(|e| self.eval(e)).transpose()?))
                }
                self.alloc(Function(Func {
                    decl: Rc::new(syntax::Declaration {
                        name: "<lambda>".into(),
                        ..Default::default()
                    }),
                    args,
                    parent: self.at,
                    body: vec![Stmt::Return(e.clone())].into(),
                    async_: false,
                }))
            }
            E::Call(func, args) => {
                let f = self.eval(func)?;
                let mut values = Vec::with_capacity(args.len());
                let mut kwargs = Kw::new();
                for (k, x) in args {
                    let v = self.eval(x)?;
                    match k.as_str() {
                        "" => values.push(v),
                        "*" => values.extend(self.consume(&v)?),
                        "**" => {
                            for (key, v) in self.pairs(&v)? {
                                kwargs.insert(key.string()?.into(), v);
                            }
                        }
                        _ => {
                            if kwargs.insert(k.clone(), v).is_some() {
                                return Err("TypeError: duplicate keyword".into());
                            }
                        }
                    }
                    limited(values.len(), ITEMS)?;
                }
                self.call(f, values, kwargs)
            }
        }
    }
    pub fn call(&mut self, f: V, args: Vec<V>, kw: Kw) -> R<V> {
        if self.audit.is_none() {
            return self.dispatch_call(f, args, kw);
        }
        let frame = self.enter_call(&f, &args, &kw);
        let result = self.dispatch_call(f, args, kw);
        self.leave_call(frame, &result);
        result
    }
    fn dispatch_call(&mut self, f: V, args: Vec<V>, mut kw: Kw) -> R<V> {
        self.tick()?;
        match f {
            Builtin(n) => self.builtin(&n, args, kw),
            Bound(id, f) => {
                let mut args = args;
                args.insert(0, Obj(id));
                self.call(Obj(f), args, kw)
            }
            Obj(id) if matches!(self.arena[id], Class(..)) => self.instance(id, args, kw),
            Method(obj, n) => self.method(*obj, &n, args, kw),
            Obj(i) if matches!(self.arena[i], Function(_)) => {
                let Function(fun) = &self.arena[i] else {
                    unreachable!()
                };
                let fun = fun.clone();

                let mut scope = Scope {
                    parent: Some(fun.parent),
                    ..Scope::default()
                };
                let mut it = args.into_iter();
                for (k, d) in fun.args {
                    if let Some(n) = k.strip_prefix("**") {
                        let pairs = core::mem::take(&mut kw)
                            .into_iter()
                            .map(|(n, v)| (V::text(n), v))
                            .collect();
                        scope.vars.insert(n.into(), self.map(pairs)?);
                        continue;
                    }
                    if let Some(n) = k.strip_prefix('*') {
                        scope
                            .vars
                            .insert(n.into(), self.alloc(Seq('(', it.by_ref().collect()))?);
                        continue;
                    }
                    let v = it
                        .next()
                        .or_else(|| kw.remove(&k))
                        .or(d)
                        .ok_or_else(|| format!("TypeError: missing argument {k}"))?;
                    scope.vars.insert(k, v);
                }
                if it.next().is_some() || !kw.is_empty() {
                    return Err("TypeError: unexpected argument".into());
                }
                scope.frame_charge = 128 + scope.vars.len() * 128;
                self.charge(scope.frame_charge)?;
                let old = self.at;
                self.at = self.scopes.len();
                self.scopes.push(scope);
                if fun.decl.generator {
                    let scope = self.at;
                    self.at = old;
                    return self.generator(scope, fun.body, None);
                }
                if fun.async_ {
                    let scope = self.at;
                    self.at = old;
                    return self.alloc(Async(tasks::Awaitable::Coro(Some((scope, fun.body)))));
                }
                let res = self
                    .region(&fun.body, false)
                    .unwrap_or_else(|| self.run(&fun.body));
                self.leave_local(old);
                match res? {
                    Next => Ok(Nil),
                    Return(v) => Ok(v),
                    _ => Err("SyntaxError: loop control".into()),
                }
            }
            _ => Err("TypeError: object is not callable".into()),
        }
    }
}
pub(super) fn source(b: &[u8]) -> R<&str> {
    core::str::from_utf8(b)
        .map(|s| s.trim_start_matches('\u{feff}'))
        .map_err(|_| "SyntaxError: source encoding".into())
}
use crate::builtins::builtin;

impl Vm<'_> {
    /// A synchronous child gets its own globals and descriptors, but not
    /// another copy of the workspace, a fresh deadline or a replenished
    /// instruction budget. Restore the parent even on abnormal exit.
    pub(crate) fn child_python(
        &mut self,
        command: Command<'_>,
        input: Option<Vec<u8>>,
    ) -> R<(i32, Vec<u8>, Vec<u8>)> {
        if self.nesting >= 4 {
            return Err("RecursionError: nested command limit".into());
        }
        // Reject unbounded synchronous recursion even when each child calls
        // run from deep inside a user function.
        if self.depth + self.stack_base >= 44 {
            return Err("RecursionError: nested interpreter depth".into());
        }
        let mut fs = core::mem::take(&mut self.fs);
        let stdout = core::mem::take(&mut fs.out);
        let stderr = core::mem::take(&mut fs.err);
        let stdin = input.map(|data| core::mem::replace(&mut fs.input, data));
        let cwd = fs.cwd.clone();
        let env = fs.env.clone();
        let mut child = Box::new(Self::new(fs, self.cancelled));
        child.nesting = self.nesting + 1;
        child.stack_base = self.stack_base + self.depth;
        child.left = self.left;
        child.budget = self.budget;
        child.timer = self.timer;
        child.deadline = self.deadline;
        child.next_yield = self.next_yield;
        child.paths = self.paths;
        let result = child.checkpoint().and_then(|_| child.main(command));
        let (result, _) = child.exit(result, false);
        child.finish_workers();
        self.left = child.left;
        self.next_yield = child.next_yield;
        let fatal = self.left == 0 || child.budget == 0;
        let interrupted = child.interrupted;
        self.fs = core::mem::take(&mut child.fs);
        self.fs.cwd = cwd;
        self.fs.env = env;
        if let Some(data) = stdin {
            self.fs.input = data;
        }
        let result = if fatal || interrupted {
            result
        } else {
            Ok(self.fs.exit_status(result))
        };
        let out = core::mem::replace(&mut self.fs.out, stdout);
        let err = core::mem::replace(&mut self.fs.err, stderr);
        if interrupted {
            return Err(self.interrupt());
        }
        Ok((result?, out, err))
    }
}
