//! Free-form Fortran subset. Parse into a typed, relocatable program, resolve
//! module interfaces, link, then interpret the linked instructions separately.
use super::*;
#[path = "machine.rs"]
mod machine;
const OBJ: &[u8] = b"AgentOS.F90.object\x01";
const MOD: &[u8] = b"AgentOS.F90.module\x01";
pub(super) const EXE: &[u8] = b"AgentOS.F90.program\x01";
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
enum Ty {
    Integer,
    Real,
    Char(usize),
}
use Ty::*;
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
enum Expr {
    Int(i32),
    Float(f32),
    Text(String),
    Name(String),
    At(String, Box<Expr>),
    Op(char, Box<Expr>, Box<Expr>),
}
use Expr::*;
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
enum Shape {
    Scalar,
    Dynamic,
    Array(Expr),
}
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
struct Decl {
    ty: Ty,
    shape: Shape,
    intent: String,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
struct Loop {
    index: String,
    start: Expr,
    end: Expr,
    step: Expr,
    body: Vec<Insn>,
    reduction: Option<String>,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
enum Insn {
    SetVar(Expr, Expr),
    Alloc(String, Expr),
    Free(String),
    Repeat(Loop),
    Call(String, Vec<Expr>),
    Read(Vec<String>),
    Write(i32, String, Vec<Expr>),
    Open(i32, Expr, String),
    Close(i32),
}
use Insn::*;
#[derive(Default, Serialize, Deserialize, Clone, Debug)]
struct Code {
    name: String,
    args: Vec<String>,
    vars: Map<String, Decl>,
    body: Vec<Insn>,
    imports: Vec<String>,
}
type Api = Map<String, Vec<Decl>>;
#[derive(Serialize, Deserialize, Clone, Debug)]
struct Unit {
    module: Option<String>,
    functions: Vec<Code>,
    uses: Map<String, Api>,
}
struct Line {
    tokens: Vec<String>,
    pos: usize,
}
impl Line {
    fn new(s: &str) -> R<Self> {
        let mut tokens = Vec::new();
        let mut i = 0;
        let b = s.as_bytes();
        check(s.is_ascii() && s.len() < 4096, "line too long or not ASCII")?;
        while i < b.len() {
            let c = b[i];
            i += 1;
            if c == b'!' {
                break;
            }
            if c.is_ascii_whitespace() {
                continue;
            }
            let start = i - 1;
            if c == b'\'' || c == b'"' {
                let mut t = String::from("'");
                loop {
                    let d = *b.get(i).ok_or("unterminated literal")?;
                    i += 1;
                    if c == d {
                        if b.get(i) == Some(&c) { i += 1 } else { break }
                    }
                    t.push(d as char);
                }
                tokens.push(t);
                continue;
            }
            if c.is_ascii_alphabetic() {
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1
                }
            } else if c.is_ascii_digit() || c == b'.' {
                while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
                    i += 1
                }
                if b.get(i).is_some_and(|c| b"eEdD".contains(c)) {
                    i += 1;
                    if b.get(i).is_some_and(|c| b"+-".contains(c)) {
                        i += 1
                    }
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1
                    }
                }
            } else if c == b':' && b.get(i) == Some(&b':') {
                i += 1
            }
            tokens.push(s[start..i].to_ascii_lowercase());
        }
        check(tokens.len() <= 256, "token limit")?;
        Ok(Self { tokens, pos: 0 })
    }
    fn peek(&self) -> &str {
        self.tokens.get(self.pos).map(String::as_str).unwrap_or("")
    }
    fn eat(&mut self, t: &str) -> bool {
        if self.peek() == t {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn end(&self) -> R<()> {
        check(
            self.pos == self.tokens.len(),
            &format!("unexpected token {}", self.peek()),
        )
    }
    fn word(&mut self) -> R<String> {
        let s = self
            .tokens
            .get(self.pos)
            .ok_or("unexpected end of statement")?
            .clone();
        self.pos += 1;
        Ok(s)
    }
    fn ident(&mut self) -> R<String> {
        let s = self.word()?;
        check(
            s.as_bytes()[0].is_ascii_alphabetic() && s.len() <= 63,
            "expected identifier",
        )?;
        Ok(s)
    }
    fn want(&mut self, t: &str) -> R<()> {
        check(self.eat(t), &format!("expected {t}"))
    }
    fn string(&mut self) -> R<String> {
        self.word()?
            .strip_prefix('\'')
            .map(String::from)
            .ok_or("expected string".into())
    }
    fn unit(&mut self) -> R<i32> {
        if self.eat("*") {
            return Ok(6);
        }
        self.word()?.parse().map_err(|_| "expected unit".into())
    }
    fn expr(&mut self, min: u8, d: usize) -> R<Expr> {
        check(d <= 24, "expression nesting")?;
        let mut left = if self.eat("(") {
            let x = self.expr(0, d + 1)?;
            self.want(")")?;
            x
        } else if self.eat("-") {
            Op('-', Box::new(Int(0)), Box::new(self.expr(3, d + 1)?))
        } else if self.peek().starts_with('\'') {
            Text(self.string()?)
        } else if self.peek().starts_with(|c: char| c.is_ascii_alphabetic()) {
            let a = self.ident()?;
            if self.eat("(") {
                let b = self.expr(0, d + 1)?;
                self.want(")")?;
                At(a, Box::new(b))
            } else {
                Name(a)
            }
        } else {
            let a = self.word()?;
            if a.contains(['.', 'e', 'd']) {
                Float(a.replace('d', "e").parse().map_err(|_| "invalid real")?)
            } else {
                Int(a.parse().map_err(|_| "invalid integer")?)
            }
        };
        for _ in 0..24 {
            let level = match self.peek() {
                "+" | "-" => 1,
                "*" | "/" => 2,
                _ => break,
            };
            if level < min {
                break;
            }
            let op = self.word()?.as_bytes()[0] as char;
            left = Op(op, Box::new(left), Box::new(self.expr(level + 1, d + 1)?))
        }
        Ok(left)
    }
    fn list(&mut self) -> R<Vec<Expr>> {
        let mut xs = vec![self.expr(0, 0)?];
        while self.eat(",") {
            xs.push(self.expr(0, 0)?)
        }
        Ok(xs)
    }
    fn names(&mut self) -> R<Vec<String>> {
        let mut xs = vec![self.ident()?];
        while self.eat(",") {
            xs.push(self.ident()?)
        }
        Ok(xs)
    }
    fn declare(&mut self, code: &mut Code) -> R<()> {
        let ty = match self.word()?.as_str() {
            "integer" => Integer,
            "real" => Real,
            "character" => {
                let len = if self.eat("(") {
                    if self.eat("len") {
                        self.want("=")?
                    }
                    let k = self.word()?.parse().map_err(|_| "character length")?;
                    self.want(")")?;
                    k
                } else {
                    1
                };
                check(len <= 4096, "character length limit")?;
                Char(len)
            }
            _ => return Err("unknown type".into()),
        };
        let mut dynamic = false;
        let mut intent = String::new();
        while self.eat(",") {
            if self.eat("allocatable") {
                dynamic = true
            } else {
                self.want("intent")?;
                self.want("(")?;
                intent = self.ident()?;
                check(
                    matches!(intent.as_str(), "in" | "out" | "inout"),
                    "bad intent",
                )?;
                self.want(")")?
            }
        }
        if dynamic || !intent.is_empty() {
            self.want("::")?;
        } else {
            self.eat("::");
        }
        loop {
            let n = self.ident()?;
            check(
                intent.is_empty() || code.args.contains(&n),
                "intent on non-dummy",
            )?;
            let shape = if self.eat("(") {
                let sh = if self.eat(":") {
                    check(dynamic, "expected allocatable")?;
                    Shape::Dynamic
                } else {
                    Shape::Array(self.expr(0, 0)?)
                };
                self.want(")")?;
                sh
            } else {
                check(!dynamic, "allocatable scalar unsupported")?;
                Shape::Scalar
            };
            check(
                code.vars
                    .insert(
                        n,
                        Decl {
                            ty,
                            shape,
                            intent: intent.clone(),
                        },
                    )
                    .is_none(),
                "duplicate declaration",
            )?;
            if !self.eat(",") {
                break;
            }
        }
        self.end()
    }
    fn instr(&mut self) -> R<Insn> {
        let op = match self.peek() {
            "allocate" | "deallocate" => {
                let alloc = self.word()? == "allocate";
                self.want("(")?;
                let n = self.ident()?;
                let ins = if alloc {
                    self.want("(")?;
                    let len = self.expr(0, 0)?;
                    self.want(")")?;
                    Alloc(n, len)
                } else {
                    Free(n)
                };
                self.want(")")?;
                ins
            }
            "call" => {
                self.word()?;
                let n = self.ident()?;
                self.want("(")?;
                let args = if self.eat(")") {
                    vec![]
                } else {
                    let a = self.list()?;
                    self.want(")")?;
                    a
                };
                Call(n, args)
            }
            "read" => {
                self.word()?;
                self.want("(")?;
                self.want("*")?;
                self.want(",")?;
                self.want("*")?;
                self.want(")")?;
                Read(self.names()?)
            }
            "open" => {
                self.word()?;
                self.want("(")?;
                let mut unit = None;
                let mut file = None;
                let mut status = String::from("unknown");
                loop {
                    if self.eat("file") {
                        self.want("=")?;
                        file = Some(self.expr(0, 0)?)
                    } else if self.eat("action") {
                        self.want("=")?;
                        check(
                            self.string()?.eq_ignore_ascii_case("write"),
                            "only ACTION=WRITE",
                        )?
                    } else if self.eat("status") {
                        self.want("=")?;
                        status = self.string()?.to_ascii_lowercase();
                        check(
                            matches!(status.as_str(), "replace" | "new" | "unknown"),
                            "unsupported open status",
                        )?
                    } else {
                        if self.eat("unit") {
                            self.want("=")?
                        }
                        unit = Some(self.unit()?)
                    }
                    if !self.eat(",") {
                        break;
                    }
                }
                self.want(")")?;
                Open(
                    unit.ok_or("missing unit")?,
                    file.ok_or("missing file")?,
                    status,
                )
            }
            "close" => {
                self.word()?;
                self.want("(")?;
                if self.eat("unit") {
                    self.want("=")?
                }
                let n = self.unit()?;
                self.want(")")?;
                Close(n)
            }
            "print" | "write" => {
                let print = self.word()? == "print";
                let mut u = 6;
                if !print {
                    self.want("(")?;
                    if self.eat("unit") {
                        self.want("=")?
                    }
                    u = self.unit()?;
                    self.want(",")?;
                    if self.eat("fmt") {
                        self.want("=")?
                    }
                }
                let fmt = if self.eat("*") {
                    String::from("*")
                } else {
                    self.string()?
                };
                self.want(if print { "," } else { ")" })?;
                Write(u, fmt, self.list()?)
            }
            _ => {
                let e = self.expr(0, 0)?;
                self.want("=")?;
                SetVar(e, self.expr(0, 0)?)
            }
        };
        self.end()?;
        Ok(op)
    }
}
fn finish(l: &mut Line, kind: &str, name: &str) -> R<()> {
    l.want("end")?;
    if l.eat(kind) && !l.peek().is_empty() {
        l.want(name)?
    }
    l.end()
}
fn body(lines: &mut core::slice::IterMut<'_, Line>, depth: usize) -> R<Vec<Insn>> {
    check(depth <= 10, "loop depth")?;
    let mut out = Vec::new();
    loop {
        let l = lines.next().ok_or("unterminated block")?;
        if depth > 0 && (l.eat("end") || l.peek() == "enddo") {
            if !l.eat("enddo") {
                l.want("do")?
            }
            l.end()?;
            return Ok(out);
        }
        let mut reduction = None;
        let l = if l.eat("omp") {
            for x in ["parallel", "do", "reduction", "(", "+", ":"] {
                l.want(x)?
            }
            reduction = Some(l.ident()?);
            l.want(")")?;
            if l.eat("schedule") {
                l.want("(")?;
                l.want("static")?;
                l.want(")")?
            }
            l.end()?;
            lines.next().ok_or("expected DO")?
        } else {
            l
        };
        if l.eat("do") {
            let index = l.ident()?;
            l.want("=")?;
            let start = l.expr(0, 0)?;
            l.want(",")?;
            let end = l.expr(0, 0)?;
            let step = if l.eat(",") { l.expr(0, 0)? } else { Int(1) };
            l.end()?;
            let inner = body(lines, depth + 1)?;
            if reduction.is_some() {
                if let Some(next) = lines.as_slice().first()
                    && next.peek() == "omp"
                    && next.tokens.get(1).is_some_and(|t| t == "end")
                {
                    let end = lines.next().unwrap();
                    for x in ["omp", "end", "parallel", "do"] {
                        end.want(x)?
                    }
                    end.end()?
                }
            }
            out.push(Repeat(Loop {
                index,
                start,
                end,
                step,
                body: inner,
                reduction,
            }));
        } else {
            check(reduction.is_none(), "expected DO")?;
            out.push(l.instr()?)
        }
        if depth == 0
            && lines
                .as_slice()
                .first()
                .is_none_or(|l| l.peek() == "end" && l.tokens.get(1).is_none_or(|s| s != "do"))
        {
            return Ok(out);
        }
    }
}
fn parse(source: &str, omp: bool) -> R<Unit> {
    check(source.len() <= 65536, "source limit")?;
    let mut lines = Vec::new();
    for line in source.lines() {
        let line = line.trim();
        let l = if omp
            && line
                .get(..5)
                .is_some_and(|s| s.eq_ignore_ascii_case("!$omp"))
        {
            Line::new(&line[2..])?
        } else {
            Line::new(line)?
        };
        if !l.tokens.is_empty() {
            lines.push(l)
        }
    }
    check(lines.len() <= 512, "statement limit")?;
    let mut lines = lines.iter_mut();
    let mut unit = Unit {
        module: None,
        functions: Vec::new(),
        uses: Map::new(),
    };
    if lines
        .as_slice()
        .first()
        .is_some_and(|l| l.peek() == "module")
    {
        let l = lines.next().unwrap();
        l.want("module")?;
        unit.module = Some(l.ident()?);
        l.end()?;
        if lines
            .as_slice()
            .first()
            .is_some_and(|l| l.peek() == "implicit")
        {
            let l = lines.next().unwrap();
            l.want("implicit")?;
            l.want("none")?;
            l.end()?
        }
        let l = lines.next().ok_or("missing CONTAINS")?;
        l.want("contains")?;
        l.end()?;
    }
    let kind = if unit.module.is_some() {
        "subroutine"
    } else {
        "program"
    };
    loop {
        let h = lines.next().ok_or("missing program unit")?;
        if let Some(name) = &unit.module
            && h.peek() == "end"
        {
            finish(h, "module", name)?;
            break;
        }
        h.want(kind)?;
        let mut code = Code {
            name: h.ident()?,
            ..Code::default()
        };
        if unit.module.is_some() {
            h.want("(")?;
            if !h.eat(")") {
                code.args = h.names()?;
                h.want(")")?
            }
        }
        h.end()?;
        while let Some(l) = lines.as_slice().first() {
            match l.peek() {
                "use" => {
                    let l = lines.next().unwrap();
                    l.want("use")?;
                    code.imports.push(l.ident()?);
                    l.end()?
                }
                "implicit" => {
                    let l = lines.next().unwrap();
                    l.want("implicit")?;
                    l.want("none")?;
                    l.end()?
                }
                "integer" | "real" | "character" => lines.next().unwrap().declare(&mut code)?,
                _ => break,
            }
        }
        if lines.as_slice().first().is_some_and(|l| l.peek() != "end") {
            code.body = body(&mut lines, 0)?
        }
        finish(lines.next().ok_or("missing END")?, kind, &code.name)?;
        unit.functions.push(code);
        if unit.module.is_none() {
            break;
        }
    }
    check(
        lines.len() == 0 && !unit.functions.is_empty(),
        "unexpected program unit",
    )?;
    Ok(unit)
}
fn numeric(t: Ty) -> bool {
    matches!(t, Integer | Real)
}
impl Code {
    fn decl(&self, n: &str) -> R<&Decl> {
        self.vars
            .get(n)
            .ok_or_else(|| format!("undeclared variable {n}"))
    }
    fn typeof_(&self, e: &Expr) -> R<Ty> {
        Ok(match e {
            Int(_) => Integer,
            Float(f) => {
                check(f.is_finite(), "invalid real")?;
                Real
            }
            Text(t) => Char(t.len()),
            Name(n) => {
                let d = self.decl(n)?;
                check(d.shape == Shape::Scalar, "expected scalar")?;
                d.ty
            }
            At(n, arg) if n == "real" || n == "int" => {
                check(numeric(self.typeof_(arg)?), "expected number")?;
                if n == "int" { Integer } else { Real }
            }
            At(n, idx) => {
                let v = self.decl(n)?;
                check(
                    v.shape != Shape::Scalar && self.typeof_(idx)? == Integer,
                    "invalid subscript",
                )?;
                v.ty
            }
            Op(op, x, y) => {
                let a = self.typeof_(x)?;
                let b = self.typeof_(y)?;
                check(
                    "+-*/".contains(*op) && numeric(a) && numeric(b),
                    "invalid operation",
                )?;
                if a == Real || b == Real {
                    Real
                } else {
                    Integer
                }
            }
        })
    }
    fn writable(&self, n: &str) -> R<()> {
        check(self.decl(n)?.intent != "in", "cannot assign INTENT(IN)")
    }
    fn verify(&self, code: &[Insn], api: &Api) -> R<()> {
        for ins in code {
            match ins {
                Alloc(n, len) => {
                    self.writable(n)?;
                    check(
                        self.decl(n)?.shape == Shape::Dynamic && self.typeof_(len)? == Integer,
                        "invalid ALLOCATE",
                    )?
                }
                Free(n) => {
                    self.writable(n)?;
                    check(self.decl(n)?.shape == Shape::Dynamic, "invalid DEALLOCATE")?
                }
                SetVar(lhs, rhs) => {
                    match lhs {
                        Name(v) | At(v, _) => self.writable(v)?,
                        _ => return Err("invalid target".into()),
                    }
                    check(
                        numeric(self.typeof_(lhs)?) == numeric(self.typeof_(rhs)?),
                        "incompatible assignment",
                    )?
                }
                Repeat(l) => {
                    self.writable(&l.index)?;
                    check(
                        self.typeof_(&Name(l.index.clone()))? == Integer
                            && self.typeof_(&l.start)? == Integer
                            && self.typeof_(&l.end)? == Integer
                            && self.typeof_(&l.step)? == Integer
                            && l.step != Int(0),
                        "invalid DO",
                    )?;
                    if let Some(v) = &l.reduction {
                        self.writable(v)?;
                        check(
                            numeric(self.typeof_(&Name(v.clone()))?) && *v != l.index,
                            "bad reduction",
                        )?
                    }
                    self.verify(&l.body, api)?
                }
                Call(n, args) => {
                    let params = api
                        .get(n)
                        .ok_or_else(|| format!("undefined procedure {n}"))?;
                    check(args.len() == params.len(), "argument count")?;
                    for (a, d) in args.iter().zip(params) {
                        if d.intent != "in" {
                            let Name(v) = a else {
                                return Err("expected writable variable".into());
                            };
                            self.writable(v)?
                        }
                        if d.shape == Shape::Scalar {
                            check(self.typeof_(a)? == d.ty, "argument type")?
                        } else {
                            let Name(v) = a else {
                                return Err("expected array".into());
                            };
                            let x = self.decl(v)?;
                            check(x.ty == d.ty && x.shape != Shape::Scalar, "array type")?
                        }
                    }
                }
                Open(_, p, _) => check(
                    matches!(self.typeof_(p)?, Char(_)),
                    "file must be character",
                )?,
                Read(names) => {
                    for n in names {
                        self.writable(n)?;
                        self.typeof_(&Name(n.clone()))?;
                    }
                }
                Write(_, fmt, exprs) => {
                    machine::fields(fmt, exprs.len())?;
                    for x in exprs {
                        self.typeof_(x)?;
                    }
                }
                Close(_) => {}
            }
        }
        Ok(())
    }
}
impl Unit {
    fn api(&self) -> R<Api> {
        let mut api = Api::new();
        for f in &self.functions {
            let mut args = Vec::new();
            let mut seen = Set::new();
            for n in &f.args {
                check(seen.insert(n), "duplicate parameter")?;
                args.push(f.decl(n)?.clone())
            }
            check(
                api.insert(f.name.clone(), args).is_none(),
                "duplicate symbol",
            )?
        }
        Ok(api)
    }
    fn verify(&self) -> R<()> {
        if self.module.is_none() {
            check(
                self.functions.len() == 1 && self.functions[0].args.is_empty(),
                "invalid main program",
            )?
        }
        let own = self.api()?;
        for f in &self.functions {
            let mut symbols = if self.module.is_some() {
                own.clone()
            } else {
                Api::new()
            };
            for m in &f.imports {
                for (n, d) in self.uses.get(m).ok_or("missing interface")? {
                    check(
                        symbols.insert(n.clone(), d.clone()).is_none(),
                        "ambiguous symbol",
                    )?
                }
            }
            for d in f.vars.values() {
                if let Shape::Array(e) = &d.shape {
                    check(f.typeof_(e)? == Integer, "non-integer extent")?
                }
            }
            f.verify(&f.body, &symbols)?
        }
        Ok(())
    }
}
fn link(units: &[Unit]) -> R<(&Code, Map<String, &Code>)> {
    let mut modules = Map::new();
    let mut symbols = Map::new();
    let mut main = None;
    for u in units {
        u.verify()?;
        if let Some(n) = &u.module {
            check(modules.insert(n, u.api()?).is_none(), "duplicate module")?;
            for f in &u.functions {
                check(
                    symbols.insert(f.name.clone(), f).is_none(),
                    "duplicate procedure",
                )?
            }
        } else {
            check(
                main.replace(&u.functions[0]).is_none(),
                "duplicate main program",
            )?
        }
    }
    for u in units {
        for (m, api) in &u.uses {
            check(
                modules.get(m) == Some(api),
                "unresolved or incompatible module",
            )?
        }
    }
    Ok((main.ok_or("missing main program")?, symbols))
}
// A discovery pass borrows a sparse snapshot. A later execution may see
// changed recipes or files, so neither paths nor commands are cached across it.
struct Options<'a> {
    only: bool,
    omp: bool,
    opt: bool,
    output: Option<&'a str>,
    search: Vec<&'a str>,
    sources: Vec<&'a str>,
}

fn options(args: &[String]) -> R<Options<'_>> {
    let mut only = false;
    let mut omp = false;
    let mut opt = false;
    let mut output = None;
    let mut search = vec!["."];
    let mut sources = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-c" => only = true,
            "-fopenmp" => omp = true,
            "-O0" => opt = false,
            "-O2" => opt = true,
            "-o" => output = Some(it.next().ok_or("missing -o")?.as_str()),
            "-I" => search.push(it.next().ok_or("missing -I")?.as_str()),
            s if s.starts_with("-I") => search.push(&s[2..]),
            s if s.starts_with('-') => return Err(format!("unrecognized option {a}")),
            _ => sources.push(a.as_str()),
        }
    }
    check(
        !sources.is_empty()
            && sources.len() <= 64
            && (!only || sources.len() == 1 || output.is_none()),
        "invalid compiler arguments",
    )?;
    Ok(Options {
        only,
        omp,
        opt,
        output,
        search,
        sources,
    })
}

fn object_name(p: &str, output: Option<&str>) -> String {
    output
        .map(String::from)
        .unwrap_or_else(|| format!("{}.o", &base(p)[..base(p).len() - 4]))
}

pub(super) fn inputs(fs: &NativeRequest, args: &[String], paths: &mut Set<String>) {
    // Report option errors only from execution, including ignored make failures.
    let Ok(opts) = options(args) else { return };
    // Existing destinations affect write permission and size accounting. Never
    // interpret their old contents as source, even if named *.f90.
    if !opts.only
        && let Ok(p) = fs.path(opts.output.unwrap_or("a.out"))
    {
        paths.insert(p);
    }
    for source in opts.sources {
        let Ok(path) = fs.path(source) else { continue };
        paths.insert(path.clone());
        if !source
            .as_bytes()
            .last_chunk::<4>()
            .is_some_and(|s| s.eq_ignore_ascii_case(b".f90"))
        {
            continue;
        }
        if opts.only
            && let Ok(p) = fs.path(&object_name(source, opts.output))
        {
            paths.insert(p);
        }
        let Ok(src) = fs.text(&path) else { continue };
        for line in src.lines() {
            let mut words = line
                .split('!')
                .next()
                .unwrap_or_default()
                .split_whitespace();
            let (Some(op), Some(name)) = (words.next(), words.next()) else {
                continue;
            };
            if name.len() > 255 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                continue;
            }
            if op.eq_ignore_ascii_case("use") {
                let name = name.to_ascii_lowercase();
                for dir in &opts.search {
                    if paths.len() >= 1024 {
                        return;
                    }
                    if let Ok(p) = fs.path(&format!("{dir}/{name}.mod")) {
                        if fs.files.contains_key(&p) {
                            break;
                        }
                        paths.insert(p);
                    }
                }
            } else if op.eq_ignore_ascii_case("module")
                && let Ok(p) = fs.path(&format!("{}.mod", name.to_ascii_lowercase()))
            {
                paths.insert(p);
            }
        }
    }
}

pub(super) fn compile(fs: &mut Fs, args: &[String]) -> R<()> {
    let Options {
        only,
        omp,
        opt,
        output,
        search,
        sources,
    } = options(args)?;
    let mut units = Vec::new();
    if !only {
        let dest = fs.path(output.unwrap_or("a.out"))?;
        for p in &sources {
            check(fs.path(p)? != dest, "output aliases input")?;
        }
    }
    for p in sources {
        fs.step()?;
        if p.ends_with(".o") {
            check(!only, "cannot compile an object")?;
            units.push(unpack::<Unit>(OBJ, fs.read(p)?)?);
            continue;
        }
        check(
            p.to_ascii_lowercase().ends_with(".f90"),
            "expected .f90 or .o",
        )?;
        let mut unit = parse(fs.text(p)?, omp)?;
        for f in &unit.functions {
            for m in &f.imports {
                let mut found = None;
                for dir in &search {
                    let x = format!("{dir}/{m}.mod");
                    if fs.files.contains_key(&fs.path(&x)?) {
                        found = Some(unpack(MOD, fs.read(&x)?)?);
                        break;
                    }
                }
                unit.uses.insert(
                    m.clone(),
                    found.ok_or_else(|| format!("cannot open {m}.mod"))?,
                );
            }
        }
        unit.verify()?;
        if opt {
            for f in &mut unit.functions {
                machine::fold(&mut f.body)?;
            }
        }
        if let Some(n) = &unit.module {
            fs.write(&format!("{n}.mod"), pack(MOD, &unit.api()?)?, 0o644)?
        }
        if only {
            let name = object_name(p, output);
            check(fs.path(&name)? != fs.path(p)?, "output is source")?;
            fs.write(&name, pack(OBJ, &unit)?, 0o644)?
        } else {
            units.push(unit)
        }
    }
    if !only {
        link(&units)?;
        let out = output.unwrap_or("a.out");
        fs.write(out, pack(EXE, &units)?, 0o755)?
    }
    Ok(())
}
pub(super) fn execute(fs: &mut Fs, p: &str) -> R<()> {
    let path = fs.path(p)?;
    check(
        fs.files.get(&path).is_some_and(|x| x.mode & 0o100 != 0),
        "Permission denied",
    )?;
    let units: Vec<Unit> = unpack(EXE, fs.read(p)?)?;
    let (main, functions) = link(&units)?;
    machine::execute(fs, main, functions)
}
