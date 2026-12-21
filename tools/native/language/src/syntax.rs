//! Lexer with indentation and logical lines, followed by a precedence parser.
//! Token and tree depth limits apply even to code that never gets executed.
use super::*;

pub type Ex = Rc<E>;
pub type Block = Rc<[Stmt]>;
#[derive(Debug)]
pub struct Clause {
    pub target: Ex,
    pub iterable: Ex,
    pub filters: Vec<Ex>,
}
// Arithmetic instructions can read a binding directly or carry a literal.
// Compound arguments still run in source order, including any side effects.
#[derive(Debug)]
pub enum Operand {
    Name(String),
    Integer(i64),
    Float(f64),
    Expr(Ex),
}
impl From<Ex> for Operand {
    fn from(expr: Ex) -> Self {
        if let E::Atom(s) = &*expr {
            if name(s) && !matches!(s.as_str(), "True" | "False" | "None") {
                return Self::Name(s.clone());
            }
            if let Ok(n) = s.parse() {
                return Self::Integer(n);
            }
            if s.contains(['.', 'E', 'e'])
                && let Ok(x) = s.parse()
            {
                return Self::Float(x);
            }
        }
        // Keep unrecognized literals on the normal path, where errors are
        // raised only if this instruction is reached.
        Self::Expr(expr)
    }
}

#[derive(Debug)]
pub enum E {
    Arithmetic(String, Operand, Operand),
    Atom(String),
    Text(String),
    Fmt(Vec<(Ex, String)>),
    Bytes(Vec<u8>),
    Unary(String, Ex),
    Binary(String, Ex, Ex),
    Choice(Ex, Ex, Ex),
    Dot(Ex, String),
    Index(Ex, Ex),
    Slice(Option<Ex>, Option<Ex>, Option<Ex>),
    Call(Ex, Vec<(String, Ex)>),
    Collect(char, Vec<Ex>),
    Comp(char, Ex, Vec<Clause>),
    Generator(Block),
    Lambda(Vec<(String, Option<Ex>)>, Ex),
}
#[derive(Debug, Default)]
pub struct Declaration {
    // One immutable copy per source file. Bound methods and closures can
    // outlive a module binding without confusing two definitions of a name.
    pub source: Option<(Rc<str>, core::ops::Range<usize>)>,
    pub generator: bool,
    pub name: String,
    pub deferred: bool,
    pub types: BTreeMap<String, Ex>,
}
#[derive(Debug)]
pub enum Stmt {
    Eval(Ex),
    Set(Vec<Ex>, String, Ex),
    If(Ex, Block, Block),
    For(Ex, Ex, Block, Block),
    While(Ex, Block, Block),
    Class(String, Block),
    Fn(Rc<Declaration>, Vec<(String, Option<Ex>)>, Block, bool),
    Return(Ex),
    Yield(Ex),
    Import(String, String, String),
    With(Vec<(Ex, Option<Ex>)>, Block, bool),
    Break,
    Continue,
    Raise(Option<Ex>),
    Assert(Ex, Option<Ex>),
    Try(Block, Vec<(Vec<String>, String, Block)>, Block, Block),
    Scope(String, String),
    Pass,
}
fn atom(x: &str) -> Ex {
    Rc::new(E::Atom(x.into()))
}
/// Optional, invocation-local map from live parser nodes to source
/// coordinates. Nothing is written to bytecode or retained by normal VMs.
#[derive(Default)]
pub(crate) struct Sites {
    // The extra flag identifies the generated suite guard. It is a real
    // VM decision but is not the outcome of the user's if condition.
    pub locations: BTreeMap<usize, ([u32; 3], bool)>,
    pub source: u32,
    pub full: bool,
}
struct Tokens {
    positions: Vec<[u32; 2]>,
    t: Vec<String>,
    // Index of logical newline token, start and end in normalized source.
    lines: Vec<(usize, usize, usize)>,
    source: Option<Rc<str>>,
}
fn lex(s: &str, file: bool) -> R<Tokens> {
    scan(s, false, file, false)?.ok_or_else(|| "SyntaxError: incomplete input".into())
}
// Preserve byte offsets into the normalized source. LF-only scripts can
// be tokenized directly from the supplied workspace bytes.
pub(super) fn lines(s: &str) -> alloc::borrow::Cow<'_, str> {
    if !s.contains('\r') {
        return alloc::borrow::Cow::Borrowed(s);
    }
    let mut text = String::with_capacity(s.len());
    let mut parts = s.split('\r');
    text.push_str(parts.next().unwrap());
    for part in parts {
        text.push('\n');
        text.push_str(part.strip_prefix('\n').unwrap_or(part));
    }
    alloc::borrow::Cow::Owned(text)
}
fn scan(s: &str, partial: bool, file: bool, observed: bool) -> R<Option<Tokens>> {
    let mut positions = Vec::new();
    let (mut line, mut first_byte, mut consumed) = (1, 0, 0);
    let mut lines = Vec::new();
    let mut first = 0;
    let mut has_declarations = false;
    limited(s.len(), MAX / 2)?;
    let mut s = self::lines(s);
    // Source inspection follows the line cache's newline convention.
    if file && !s.ends_with('\n') {
        s.to_mut().push('\n');
    }
    let b = s.as_bytes();
    let mut i = 0;
    let mut nesting = 0;
    let mut indent = vec![0];
    let mut new = true;
    let mut t = Vec::new();
    while i < b.len() {
        limited(t.len(), ITEMS)?;
        if new && nesting == 0 {
            first = i;
            let mut n = 0;
            while matches!(b.get(i), Some(b' ' | b'\t')) {
                n += if b[i] == 9 { 8 - n % 8 } else { 1 };
                i += 1
            }
            if i == b.len() {
                break;
            }
            if !matches!(b[i], b'\n' | b'#') {
                if n > *indent.last().unwrap() {
                    indent.push(n);
                    limited(indent.len(), 40)?;
                    t.push("<indent>".into())
                }
                while n < *indent.last().unwrap() {
                    indent.pop();
                    t.push("<dedent>".into())
                }
                if n != *indent.last().unwrap() {
                    return Err("IndentationError: unindent does not match".into());
                }
            }
        }
        let start = i;
        match b[i] {
            b' ' | b'\t' | 12 => {
                i += 1;
                continue;
            }
            b'#' => {
                while i < b.len() && b[i] != 10 {
                    i += 1
                }
                continue;
            }
            b'\n' => {
                i += 1;
                if !new && nesting == 0 {
                    if file {
                        lines.push((t.len(), first, i));
                    }
                    t.push("\n".into())
                }
                new = true;
                continue;
            }
            b'\\' if b.get(i + 1) == Some(&10) => {
                i += 2;
                if partial && i == b.len() {
                    return Ok(None);
                }
                new = false;
                continue;
            }
            b'(' | b'[' | b'{' => {
                nesting += 1;
                i += 1
            }
            b')' | b']' | b'}' => {
                nesting -= 1;
                if nesting < 0 {
                    return Err("SyntaxError: unmatched delimiter".into());
                }
                i += 1
            }
            b'\'' | b'"' => {
                let q = b[i];
                let triple = b.get(i + 1) == Some(&q) && b.get(i + 2) == Some(&q);
                let w = if triple { 3 } else { 1 };
                i += w;
                loop {
                    if i >= b.len() || (!triple && b[i] == 10) {
                        if partial && triple && i >= b.len() {
                            return Ok(None);
                        }
                        return Err("SyntaxError: unterminated string literal".into());
                    }
                    if b[i] == q && b.get(i..i + w) == b.get(start..start + w) {
                        i += w;
                        break;
                    }
                    if b[i] == 92 {
                        i += 1
                    }
                    i += 1;
                }
            }
            x if x.is_ascii_digit()
                || x == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit) =>
            {
                i += 1;
                while i < b.len()
                    && (b[i].is_ascii_alphanumeric()
                        || matches!(b[i], b'.' | b'_')
                        || matches!(b[i], b'+' | b'-') && matches!(b[i - 1], b'E' | b'e'))
                {
                    i += 1
                }
            }
            x if x.is_ascii_alphabetic() || x == 95 || x >= 128 => {
                i += 1;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == 95 || b[i] >= 128) {
                    i += 1
                }
            }
            _ => {
                i += [
                    "**=", "//=", "==", "!=", "<=", ">=", "+=", "-=", "*=", "/=", "%=", "**", "//",
                    "->", "<<", ">>", "|=", "&=",
                ]
                .iter()
                .find(|op| s[i..].starts_with(**op))
                .map_or(1, |s| s.len())
            }
        }
        new = false;
        if observed {
            for (at, &x) in b[consumed..start].iter().enumerate() {
                if x == b'\n' {
                    line += 1;
                    first_byte = consumed + at + 1;
                }
            }
            consumed = start;
            positions.resize(t.len(), [0, 0]);
            positions.push([line, (start - first_byte) as u32]);
        }
        let token = &s[start..i];
        has_declarations |= token == "def";
        t.push(token.into());
    }
    if nesting != 0 {
        if partial {
            return Ok(None);
        }
        return Err("SyntaxError: unclosed delimiter".into());
    }
    if !new {
        if file {
            lines.push((t.len(), first, i));
        }
        t.push("\n".into())
    }
    for _ in 1..indent.len() {
        t.push("<dedent>".into())
    }
    Ok(Some(Tokens {
        positions,
        t,
        lines,
        // Only declarations retain source for inspect.getsource.
        source: (file && has_declarations).then(|| Rc::from(s.as_ref())),
    }))
}
fn unquote(token: &str, raw: bool) -> R<String> {
    let n = if token.starts_with("\"\"\"") || token.starts_with("'''") {
        3
    } else {
        1
    };
    let s = &token[n..token.len() - n];
    if raw {
        return Ok(s.into());
    }
    let mut out = String::new();
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let d = it.next().ok_or("SyntaxError: trailing escape")?;
        let unescaped = match d {
            'n' => '\n',
            't' => '\t',
            'r' => '\r',
            '0' => '\0',
            'b' => '\x08',
            'f' => '\x0c',
            '\n' => continue,
            '\\' | '\'' | '"' => d,
            'x' | 'u' | 'U' => {
                let mut x = 0;
                for _ in 0..if d == 'x' {
                    2
                } else if d == 'u' {
                    4
                } else {
                    8
                } {
                    x = x * 16
                        + it.next()
                            .and_then(|c| c.to_digit(16))
                            .ok_or("SyntaxError: bad escape")?
                }
                char::from_u32(x).ok_or("invalid character")?
            }
            _ => {
                out.push('\\');
                d
            }
        };
        out.push(unescaped);
    }
    Ok(out)
}
struct P<'a> {
    sites: Option<&'a mut Sites>,
    positions: Vec<[u32; 2]>,
    generator: Option<bool>,
    deferred: bool,
    t: Vec<String>,
    lines: Vec<(usize, usize, usize)>,
    source: Option<Rc<str>>,
    i: usize,
    depth: usize,
}
pub fn parse(s: &str) -> R<Block> {
    parse_tokens(lex(s, false)?, None)
}
pub(super) fn parse_file(s: &str) -> R<Block> {
    parse_tokens(lex(s, true)?, None)
}

pub(super) fn located(s: &str, file: bool, sites: &mut Sites) -> R<Block> {
    let tokens = scan(s, false, file, true)?.ok_or("SyntaxError: incomplete input")?;
    parse_tokens(tokens, Some(sites))
}
pub(super) fn interactive(
    s: &str,
    eof: bool,
    suite: &mut bool,
    sites: Option<&mut Sites>,
) -> R<Option<Block>> {
    let Some(tokens) = scan(s, !eof, false, sites.is_some())? else {
        return Ok(None);
    };
    // An empty physical line terminates an interactive compound statement.
    // Quoted strings, comments and open brackets are handled by the lexer.
    if !eof
        && !*suite
        && matches!(
            tokens.t.first().map(String::as_str),
            Some("if" | "while" | "for" | "try" | "class" | "def" | "with" | "async")
        )
    {
        *suite = true;
        return Ok(None);
    }
    parse_tokens(tokens, sites).map(Some)
}

// Validate source before it can produce any side effect. An externally
// supplied instruction file crosses a separate trust boundary on load.
fn target(expr: &E, unpack: bool) -> R<()> {
    match expr {
        E::Atom(n)
            if !matches!(n.as_str(), "True" | "False" | "None" | "__debug__")
                && n.starts_with(|c: char| c == '_' || c.is_alphabetic()) =>
        {
            Ok(())
        }
        E::Dot(..) | E::Index(..) => Ok(()),
        E::Collect('(' | '[', parts) if unpack => {
            for part in parts {
                target(part, true)?
            }
            Ok(())
        }
        _ => Err("SyntaxError: invalid assignment target".into()),
    }
}
pub(super) fn control(body: &Block, function: bool, in_loop: bool) -> R<()> {
    use Stmt::*;
    for stmt in body.iter() {
        match stmt {
            Set(vars, op, _) => {
                for expr in vars {
                    target(expr, op == "=")?
                }
            }
            Scope(s, _) if s == "nonlocal" && !function => {
                return Err("SyntaxError: nonlocal outside function".into());
            }
            Return(_) | Yield(_) if !function => return Err("SyntaxError: outside function".into()),
            Break | Continue if !in_loop => return Err("SyntaxError: outside loop".into()),
            Class(_, b) => control(b, false, false)?,
            Fn(_, args, b, _) => {
                let mut params = BTreeSet::new();
                for (name, _) in args {
                    if !params.insert(name) {
                        return Err("SyntaxError: duplicate argument".into());
                    }
                }
                control(b, true, false)?
            }
            For(_, _, b, e) | While(_, b, e) => {
                if let For(v, ..) = stmt {
                    target(v, true)?
                }
                control(b, function, true)?;
                control(e, function, in_loop)?
            }
            If(_, b, e) => {
                control(b, function, in_loop)?;
                control(e, function, in_loop)?
            }
            Try(b, h, e, f) => {
                control(b, function, in_loop)?;
                for (_, _, c) in h {
                    control(c, function, in_loop)?
                }
                control(e, function, in_loop)?;
                control(f, function, in_loop)?;
            }
            With(_, b, _) => control(b, function, in_loop)?,
            _ => {}
        }
    }
    Ok(())
}
fn parse_tokens(
    Tokens {
        t,
        lines,
        source,
        positions,
    }: Tokens,
    sites: Option<&mut Sites>,
) -> R<Block> {
    let block = P {
        sites,
        positions,
        generator: None,
        deferred: false,
        lines,
        source,
        t,
        i: 0,
        depth: 0,
    }
    .block(false)?;
    control(&block, false, false)?;
    Ok(block)
}
impl P<'_> {
    fn mark<T>(&mut self, x: &T, start: usize, guard: bool) {
        let Some(sites) = &mut self.sites else { return };
        let Some(&[line, col]) = self.positions.get(start) else {
            sites.full = true;
            return;
        };
        if sites.locations.len() >= 32768 {
            sites.full = true;
            return;
        }
        sites.locations.insert(
            core::ptr::from_ref(x).addr(),
            ([sites.source, line, col], guard),
        );
    }
    fn finish_block(&mut self, out: Vec<Stmt>, heads: Vec<(usize, usize)>) -> Block {
        let body: Block = out.into();
        if self.sites.is_some() {
            for (start, head) in heads {
                if let Some(st) = body.get(start) {
                    self.mark(st, head, matches!(st, Stmt::If(..)))
                }
            }
        }
        body
    }
    fn at(&self, n: usize) -> &str {
        self.t.get(self.i + n).map_or("", String::as_str)
    }
    fn cur(&self) -> &str {
        self.at(0)
    }
    fn take(&mut self, x: &str) -> bool {
        if self.cur() == x {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn need(&mut self, x: &str) -> R<()> {
        if self.take(x) {
            Ok(())
        } else {
            Err(format!("SyntaxError: expected {x} at token {}", self.i).into())
        }
    }
    fn next(&mut self) -> R<String> {
        if self.cur().is_empty() {
            return Err("SyntaxError: unexpected EOF".into());
        }
        self.i += 1;
        Ok(self.t[self.i - 1].clone())
    }
    fn id(&mut self) -> R<String> {
        let s = self.next()?;
        if !name(&s) {
            return Err("SyntaxError: expected identifier".into());
        }
        Ok(s)
    }
    fn dotted(&mut self) -> R<String> {
        let mut s = self.id()?;
        while self.take(".") {
            s.push('.');
            s += &self.id()?
        }
        Ok(s)
    }
    fn end(&self) -> bool {
        matches!(self.cur(), "" | "\n" | ";")
    }
    fn comma(&mut self, min: u8) -> R<Ex> {
        let a = self.expr(min)?;
        if !self.take(",") {
            return Ok(a);
        }
        let mut v = vec![a];
        while !self.end() && !matches!(self.cur(), ")" | "]" | "=" | "in") {
            v.push(self.expr(min)?);
            if !self.take(",") {
                break;
            }
        }
        Ok(Rc::new(E::Collect('(', v)))
    }
    fn expr(&mut self, min: u8) -> R<Ex> {
        self.depth += 1;
        limited(self.depth, 44)?;
        let head = self.i;
        let mut a = self.primary()?;
        let mut chain = 0;
        loop {
            if self.sites.is_some()
                && matches!(
                    &*a,
                    E::Call(..)
                        | E::Dot(..)
                        | E::Index(..)
                        | E::Collect(..)
                        | E::Comp(..)
                        | E::Binary(..)
                        | E::Choice(..)
                )
            {
                self.mark(a.as_ref(), head, false);
            }
            chain += 1;
            limited(chain, 50)?;
            if self.take(".") {
                a = Rc::new(E::Dot(a, self.id()?));
                continue;
            }
            if self.take("[") {
                let mut indices = vec![];
                loop {
                    let lo = if self.cur() == ":" {
                        None
                    } else {
                        Some(self.expr(0)?)
                    };
                    indices.push(if self.take(":") {
                        let hi = if matches!(self.cur(), ":" | "]" | ",") {
                            None
                        } else {
                            Some(self.expr(0)?)
                        };
                        let step = if self.take(":") && !matches!(self.cur(), "]" | ",") {
                            Some(self.expr(0)?)
                        } else {
                            None
                        };
                        Rc::new(E::Slice(lo, hi, step))
                    } else {
                        lo.ok_or("SyntaxError: invalid slice")?
                    });
                    if !self.take(",") || self.cur() == "]" {
                        break;
                    }
                }
                self.need("]")?;
                let idx = if indices.len() == 1 {
                    indices.remove(0)
                } else {
                    Rc::new(E::Collect('(', indices))
                };
                a = Rc::new(E::Index(a, idx));
                continue;
            }
            if self.take("(") {
                let mut args = vec![];
                while !self.take(")") {
                    let key = if self.at(1) == "=" {
                        let k = self.id()?;
                        self.need("=")?;
                        k
                    } else if self.take("*") {
                        "*".into()
                    } else if self.take("**") {
                        "**".into()
                    } else {
                        String::new()
                    };
                    let mut v = self.expr(0)?;
                    if self.take("for") {
                        v = self.comp('g', v)?
                    }
                    args.push((key, v));
                    if !self.take(",") {
                        self.need(")")?;
                        break;
                    }
                }
                a = Rc::new(E::Call(a, args));
                continue;
            }
            if min == 0 && self.take("if") {
                let c = self.expr(1)?;
                self.need("else")?;
                a = Rc::new(E::Choice(c, a, self.expr(0)?));
                self.mark(a.as_ref(), head, false);
                break;
            }
            let prec = match self.cur() {
                "or" => 1,
                "and" => 2,
                "<" | ">" | "<=" | ">=" | "==" | "!=" | "in" | "is" | "not" => 4,
                "|" => 5,
                "^" => 6,
                "&" => 7,
                ">>" | "<<" => 8,
                "+" | "-" => 9,
                "*" | "/" | "//" | "%" | "@" => 10,
                "**" => 12,
                _ => break,
            };
            if prec < min {
                break;
            }
            let mut op = self.next()?;
            if op == "not" {
                self.need("in")?;
                op += " in"
            } else if op == "is" && self.take("not") {
                op += " not"
            }
            let b = self.expr(if prec == 12 { prec } else { prec + 1 })?;
            a = Rc::new(if matches!(op.as_str(), "+" | "-" | "*" | "/") {
                E::Arithmetic(op, a.into(), b.into())
            } else {
                E::Binary(op, a, b)
            })
        }
        self.depth -= 1;
        Ok(a)
    }
    fn primary(&mut self) -> R<Ex> {
        let s = self.next()?;
        Ok(Rc::new(match s.as_str() {
            "+" | "-" | "~" | "not" | "await" => {
                E::Unary(s.clone(), self.expr(if s == "not" { 3 } else { 11 })?)
            }
            "lambda" => {
                let mut args = vec![];
                while self.cur() != ":" {
                    let name = self.id()?;
                    let default = if self.take("=") {
                        Some(self.expr(0)?)
                    } else {
                        None
                    };
                    args.push((name, default));
                    if !self.take(",") {
                        break;
                    }
                }
                self.need(":")?;
                E::Lambda(args, self.expr(0)?)
            }
            "(" | "[" | "{" => {
                let mut mode = s.chars().next().unwrap();
                let close = match mode {
                    '(' => ")",
                    '[' => "]",
                    _ => "}",
                };
                let mut v = vec![];
                let mut comma = false;
                while !self.take(close) {
                    let x = self.expr(0)?;
                    if mode == '{' && self.take(":") {
                        v.push(x);
                        v.push(self.expr(0)?)
                    } else {
                        if mode == '{' {
                            mode = 's'
                        }
                        v.push(x)
                    }
                    if self.take("for") {
                        let item = if mode == '{' {
                            Rc::new(E::Collect('(', v))
                        } else {
                            v.pop().unwrap()
                        };
                        let c = self.comp(if mode == '(' { 'g' } else { mode }, item)?;
                        self.need(close)?;
                        return Ok(c);
                    }
                    if !self.take(",") {
                        self.need(close)?;
                        break;
                    }
                    comma = true
                }
                if mode == '(' && !comma && v.len() == 1 {
                    return Ok(v.remove(0));
                }
                E::Collect(mode, v)
            }
            x if quoted(x)
                || matches!(x, "f" | "r" | "b" | "u" | "fr" | "rf" | "F" | "R")
                    && quoted(self.cur()) =>
            {
                let (pre, raw) = if quoted(x) {
                    ("", s.clone())
                } else {
                    (x, self.next()?)
                };
                let origin = self.positions.get(self.i - 1).copied();
                let mut text = unquote(&raw, pre.contains(['r', 'R']))?;
                while quoted(self.cur()) {
                    text += &unquote(&self.next()?, false)?
                }
                if pre.contains(['f', 'F']) {
                    let origin = origin.and_then(|[line, col]| {
                        let quotes = raw.len().checked_sub(text.len())? / 2;
                        (matches!(quotes, 1 | 3)
                            && raw.get(quotes..raw.len() - quotes) == Some(text.as_str()))
                        .then_some([line, col + quotes as u32])
                    });
                    self.format(&text, origin)?
                } else if pre == "b" {
                    E::Bytes(
                        text.chars()
                            .map(|x| {
                                u8::try_from(x as u32).map_err(|_| "SyntaxError: byte literal")
                            })
                            .collect::<Result<_, _>>()?,
                    )
                } else {
                    E::Text(text)
                }
            }
            x if name(x) || x.as_bytes()[0].is_ascii_digit() || x.starts_with('.') => E::Atom(s),
            _ => return Err(format!("SyntaxError: invalid syntax at token {}", self.i).into()),
        }))
    }
    fn format(&mut self, s: &str, origin: Option<[u32; 2]>) -> R<E> {
        let mut pieces = vec![];
        let mut it = s.char_indices().peekable();
        let mut lit = String::new();
        while let Some((offset, c)) = it.next() {
            if matches!(c, '{' | '}') && it.peek().is_some_and(|&(_, next)| next == c) {
                it.next();
                lit.push(c);
                continue;
            }
            if c == '}' {
                return Err("SyntaxError: unmatched }".into());
            }
            if c != '{' {
                lit.push(c);
                continue;
            }
            if !lit.is_empty() {
                pieces.push((Rc::new(E::Text(core::mem::take(&mut lit))), String::new()))
            }
            let mut code = String::new();
            loop {
                let (_, d) = it.next().ok_or("SyntaxError: unmatched {")?;
                if d == '}' {
                    break;
                }
                code.push(d)
            }
            let (src, fmt) = code.split_once(':').unwrap_or((&code, ""));
            let expr = src.trim().trim_end_matches("!r");
            let mut tokens = scan(expr, false, false, self.sites.is_some())?
                .ok_or("SyntaxError: incomplete input")?;
            if let Some(sites) = &mut self.sites {
                if let Some([line, col]) = origin {
                    let prefix = &s[..offset + 1 + src.len() - src.trim_start().len()];
                    let line_delta = prefix.bytes().filter(|b| *b == b'\n').count() as u32;
                    let start = prefix
                        .rsplit_once('\n')
                        .map_or(col + prefix.len() as u32, |(_, x)| x.len() as u32);
                    for [l, c] in &mut tokens.positions {
                        if *l == 1 {
                            *c += start
                        }
                        *l += line + line_delta - 1;
                    }
                } else {
                    // Escapes and concatenation may change byte offsets.
                    sites.full = true
                }
            }
            let mut p = P {
                sites: self.sites.as_deref_mut(),
                positions: tokens.positions,
                generator: None,
                deferred: self.deferred,
                t: tokens.t,
                lines: Vec::new(),
                source: None,
                i: 0,
                depth: self.depth,
            };
            let e = p.expr(0)?;
            p.need("\n")?;
            pieces.push((
                e,
                if src.ends_with("!r") {
                    "!r".into()
                } else {
                    fmt.into()
                },
            ));
        }
        if !lit.is_empty() {
            pieces.push((Rc::new(E::Text(lit)), String::new()))
        }
        Ok(E::Fmt(pieces))
    }
    fn comp(&mut self, mode: char, item: Ex) -> R<Ex> {
        let mut clauses = vec![];
        loop {
            limited(clauses.len() + 1, 16)?;
            let target = self.comma(5)?;
            self.need("in")?;
            let iterable = self.expr(1)?;
            let mut filters = vec![];
            while self.take("if") {
                filters.push(self.expr(1)?)
            }
            clauses.push(Clause {
                target,
                iterable,
                filters,
            });
            if !self.take("for") {
                break;
            }
        }
        if mode == 'g' {
            // Lower once into the same suspended loops as a function with yield.
            // The caller binds only the outermost iterator at construction.
            let mut body: Block = vec![Stmt::Yield(item)].into();
            let empty: Block = Rc::from([]);
            for clause in clauses.into_iter().rev() {
                for filter in clause.filters.into_iter().rev() {
                    body = vec![Stmt::If(filter, body, empty.clone())].into();
                }
                body = vec![Stmt::For(
                    clause.target,
                    clause.iterable,
                    body,
                    empty.clone(),
                )]
                .into();
            }
            return Ok(Rc::new(E::Generator(body)));
        }
        Ok(Rc::new(E::Comp(mode, item, clauses)))
    }
    fn suite(&mut self) -> R<Block> {
        self.need(":")?;
        if self.take("\n") {
            self.need("<indent>")?;
            self.depth += 1;
            limited(self.depth, 36)?;
            let body = self.block(true)?;
            self.depth -= 1;
            Ok(body)
        } else {
            let mut out = vec![];
            let head = self.i;
            self.simple(&mut out)?;
            let mut heads = vec![];
            if self.sites.is_some() {
                heads.push((0, head));
            }
            Ok(self.finish_block(out, heads))
        }
    }
    fn otherwise(&mut self) -> R<Block> {
        if self.take("else") {
            self.suite()
        } else {
            Ok(Rc::from([]))
        }
    }
    fn block(&mut self, nested: bool) -> R<Block> {
        let mut heads = vec![];
        let mut out = vec![];
        while !self.cur().is_empty() && self.cur() != "<dedent>" {
            if self.take("\n") {
                continue;
            }
            let head = self.i;
            if self.sites.is_some() {
                heads.push((out.len(), head));
            }
            let async_ = self.take("async");
            let st = if !async_ && self.take("class") {
                let name = self.id()?;
                if self.take("(") && !self.take(")") {
                    return Err("NotImplementedError: class bases and metaclasses".into());
                }
                let outer = self.generator.take();
                let body = self.suite()?;
                self.generator = outer;
                Stmt::Class(name, body)
            } else if self.take("def") {
                let mut decl = Declaration {
                    name: self.id()?,
                    deferred: self.deferred,
                    ..Default::default()
                };
                self.need("(")?;
                let mut args = vec![];
                while !self.take(")") {
                    let prefix = if self.take("*") {
                        "*"
                    } else if self.take("**") {
                        "**"
                    } else {
                        ""
                    };
                    let n = format!("{prefix}{}", self.id()?);
                    if self.take(":") {
                        decl.types.insert(n.clone(), self.expr(0)?);
                    }
                    let default = if self.take("=") {
                        Some(self.expr(0)?)
                    } else {
                        None
                    };
                    args.push((n, default));
                    if !self.take(",") {
                        self.need(")")?;
                        break;
                    }
                }
                if self.take("->") {
                    decl.types.insert("return".into(), self.expr(0)?);
                }
                let outer = self.generator.replace(false);
                let body = self.suite()?;
                if let Some(source) = &self.source {
                    let first = self.lines.partition_point(|l| l.0 < head);
                    let end = self.lines.partition_point(|l| l.0 < self.i);
                    if first < end {
                        decl.source =
                            Some((source.clone(), self.lines[first].1..self.lines[end - 1].2));
                    }
                }
                decl.generator = self.generator == Some(true);
                self.generator = outer;
                if decl.generator && async_ {
                    return Err("NotImplementedError: async generators".into());
                }
                Stmt::Fn(Rc::new(decl), args, body, async_)
            } else if self.take("if") {
                let mut arms = vec![(head, self.expr(0)?, self.suite()?)];
                while self.take("elif") {
                    limited(arms.len(), 20)?;
                    arms.push((self.i - 1, self.expr(0)?, self.suite()?))
                }
                let mut other = self.otherwise()?;
                for (at, e, b) in arms.into_iter().rev() {
                    other = vec![Stmt::If(e, b, other)].into();
                    self.mark(&other[0], at, false);
                }
                out.push(Stmt::If(atom("True"), other, Rc::from([])));
                continue;
            } else if self.take("for") {
                let a = self.comma(5)?;
                self.need("in")?;
                Stmt::For(a, self.comma(0)?, self.suite()?, self.otherwise()?)
            } else if self.take("while") {
                Stmt::While(self.expr(0)?, self.suite()?, self.otherwise()?)
            } else if self.take("with") {
                let mut items = vec![];
                loop {
                    let v = self.expr(0)?;
                    let var = if self.take("as") {
                        Some(self.expr(0)?)
                    } else {
                        None
                    };
                    items.push((v, var));
                    if !self.take(",") {
                        break;
                    }
                }
                Stmt::With(items, self.suite()?, async_)
            } else if self.take("try") {
                let b = self.suite()?;
                let mut catches = vec![];
                while self.take("except") {
                    let mut types = vec![];
                    if self.take("(") {
                        while !self.take(")") {
                            types.push(self.dotted()?);
                            if !self.take(",") {
                                self.need(")")?;
                                break;
                            }
                        }
                    } else if self.cur() != ":" {
                        types.push(self.dotted()?)
                    }
                    let var = if self.take("as") {
                        self.id()?
                    } else {
                        String::new()
                    };
                    catches.push((types, var, self.suite()?));
                }
                let other = self.otherwise()?;
                let fin = if self.take("finally") {
                    self.suite()?
                } else {
                    Rc::from([])
                };
                if catches.is_empty() && fin.is_empty() {
                    return Err("SyntaxError: incomplete try".into());
                }
                Stmt::Try(b, catches, other, fin)
            } else {
                if async_ {
                    return Err("SyntaxError: invalid async".into());
                }
                self.simple(&mut out)?;
                continue;
            };
            out.push(st)
        }
        if nested {
            self.need("<dedent>")?
        }
        Ok(self.finish_block(out, heads))
    }
    fn simple(&mut self, out: &mut Vec<Stmt>) -> R<()> {
        loop {
            let st = match self.cur() {
                "pass" => {
                    self.next()?;
                    Stmt::Pass
                }
                "break" => {
                    self.next()?;
                    Stmt::Break
                }
                "continue" => {
                    self.next()?;
                    Stmt::Continue
                }
                "yield" => {
                    self.next()?;
                    *self
                        .generator
                        .as_mut()
                        .ok_or("SyntaxError: yield outside function")? = true;
                    if self.cur() == "from" {
                        return Err("NotImplementedError: yield from".into());
                    }
                    Stmt::Yield(if self.end() {
                        atom("None")
                    } else {
                        self.comma(0)?
                    })
                }
                "return" => {
                    self.next()?;
                    Stmt::Return(if self.end() {
                        atom("None")
                    } else {
                        self.comma(0)?
                    })
                }
                "raise" => {
                    self.next()?;
                    Stmt::Raise(if self.end() {
                        None
                    } else {
                        Some(self.expr(0)?)
                    })
                }
                "assert" => {
                    self.next()?;
                    Stmt::Assert(
                        self.expr(0)?,
                        if self.take(",") {
                            Some(self.expr(0)?)
                        } else {
                            None
                        },
                    )
                }
                "global" | "nonlocal" => {
                    let k = self.next()?;
                    loop {
                        out.push(Stmt::Scope(k.clone(), self.id()?));
                        if !self.take(",") {
                            break;
                        }
                    }
                    Stmt::Pass
                }
                "import" | "from" => {
                    let from = if self.take("from") {
                        let mut base = String::new();
                        while self.take(".") {
                            base.push('.');
                        }
                        if base.is_empty() || self.cur() != "import" {
                            base.push_str(&self.dotted()?);
                        }
                        base
                    } else {
                        String::new()
                    };
                    self.need("import")?;
                    let par = self.take("(");
                    loop {
                        let m = self.dotted()?;
                        let alias = if self.take("as") {
                            self.id()?
                        } else {
                            String::new()
                        };
                        if from == "__future__" && m == "annotations" {
                            self.deferred = true;
                        }
                        out.push(Stmt::Import(from.clone(), m, alias));
                        if !self.take(",") || self.cur() == ")" {
                            break;
                        }
                    }
                    if par {
                        self.need(")")?
                    }
                    Stmt::Pass
                }
                _ => {
                    let a = self.comma(0)?;
                    let ann = self.take(":");
                    if ann {
                        self.expr(0)?;
                    }
                    if matches!(
                        self.cur(),
                        "=" | "+=" | "-=" | "*=" | "/=" | "//=" | "%=" | "**=" | "&=" | "|="
                    ) {
                        let op = self.next()?;
                        let mut vars = vec![a];
                        let mut val = self.comma(0)?;
                        while op == "=" && self.take("=") {
                            vars.push(val);
                            val = self.comma(0)?
                        }
                        Stmt::Set(vars, op, val)
                    } else if ann {
                        Stmt::Pass
                    } else {
                        Stmt::Eval(a)
                    }
                }
            };
            out.push(st);
            if !self.take(";") || self.end() {
                break;
            }
        }
        self.need("\n")
    }
}
fn quoted(s: &str) -> bool {
    s.starts_with(['\'', '"'])
}
fn name(s: &str) -> bool {
    s.starts_with(|c: char| c == '_' || c.is_alphabetic())
}
