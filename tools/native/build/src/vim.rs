//! Bounded batch Ex and Vimscript. Lists and dictionaries have identity within
//! one invocation; function arguments alias their caller's values.
use super::*;
#[path = "windows.rs"]
mod windows;
use windows::Windows;
#[derive(Clone, Debug, PartialEq)]
enum Value {
    Num(i64),
    Str(String),
    List(usize),
    Dict(usize),
}
use Value::*;
impl Value {
    fn int(&self) -> R<i64> {
        match self {
            Num(n) => Ok(*n),
            Str(s) => s.parse().map_err(|_| "expected number".into()),
            _ => Err("expected number".into()),
        }
    }
    fn string(&self) -> R<String> {
        match self {
            Num(n) => Ok(n.to_string()),
            Str(s) => Ok(s.clone()),
            _ => Err("expected scalar".into()),
        }
    }
    fn plus(self, rhs: Self) -> R<Self> {
        Ok(Num(self
            .int()?
            .checked_add(rhs.int()?)
            .ok_or("overflow")?))
    }
}
#[derive(Default)]
struct Heap {
    lists: Vec<Vec<Value>>,
    dicts: Vec<Map<String, Value>>,
    bytes: usize,
}
impl Heap {
    fn charge(&mut self, n: usize) -> R<()> {
        self.bytes += n;
        check(self.bytes <= 4 * LIMIT, "script memory limit")
    }
    fn list(&mut self, v: Vec<Value>) -> R<Value> {
        self.charge((1 + v.len()) * 32)?;
        self.lists.push(v);
        Ok(List(self.lists.len() - 1))
    }
    fn dict(&mut self, v: Map<String, Value>) -> R<Value> {
        self.charge((1 + v.len()) * 80)?;
        self.dicts.push(v);
        Ok(Dict(self.dicts.len() - 1))
    }
    fn index(&self, v: &Value, key: &Value) -> R<Option<Value>> {
        Ok(match v {
            List(i) => {
                let n = key.int()?;
                let a = &self.lists[*i];
                a.get(if n < 0 {
                    (a.len() as i64 + n) as usize
                } else {
                    n as usize
                })
                .cloned()
            }
            Dict(i) => self.dicts[*i].get(&key.string()?).cloned(),
            Str(s) => s
                .chars()
                .nth(key.int()? as usize)
                .map(|c| Str(c.to_string())),
            _ => return Err("index on number".into()),
        })
    }
    fn show(&self, x: &Value, d: u8, left: &mut usize) -> R<String> {
        check(d < 24, "recursive value")?;
        *left = left.checked_sub(3).ok_or("display limit")?;
        Ok(match x {
            Num(n) => n.to_string(),
            Str(s) => {
                *left = left.checked_sub(s.len()).ok_or("display limit")?;
                quote(s)
            }
            List(i) => format!(
                "[{}]",
                self.lists[*i]
                    .iter()
                    .map(|v| self.show(v, d + 1, left))
                    .collect::<R<Vec<_>>>()?
                    .join(", ")
            ),
            Dict(i) => format!(
                "{{{}}}",
                self.dicts[*i]
                    .iter()
                    .map(|(k, v)| Ok(format!("{}: {}", quote(k), self.show(v, d + 1, left)?)))
                    .collect::<R<Vec<_>>>()?
                    .join(", ")
            ),
        })
    }
}
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}
fn escape(s: &str) -> String {
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if " \t\n*?[{\\%#$'\"|!<".contains(c) || i == 0 && "+>".contains(c) || s == "-" {
            out.push('\\')
        }
        out.push(c)
    }
    out
}
fn unescape(s: &str) -> R<String> {
    let mut it = s.chars();
    let mut out = String::new();
    while let Some(c) = it.next() {
        out.push(if c == '\\' {
            it.next().ok_or("trailing escape")?
        } else {
            c
        })
    }
    Ok(out)
}
struct Cursor<'a>(&'a str);
impl<'a> Cursor<'a> {
    fn trim(&mut self) {
        self.0 = self.0.trim_start()
    }
    fn eat(&mut self, t: &str) -> bool {
        self.trim();
        if let Some(s) = self.0.strip_prefix(t) {
            self.0 = s;
            true
        } else {
            false
        }
    }
    fn want(&mut self, t: &str) -> R<()> {
        check(self.eat(t), &format!("expected {t}"))
    }
    fn name(&mut self) -> R<&'a str> {
        self.trim();
        let n = self
            .0
            .find(|c: char| !c.is_ascii_alphanumeric() && !"_:&".contains(c))
            .unwrap_or(self.0.len());
        check(n > 0 && n <= 256, "expected identifier")?;
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn ch(&mut self) -> R<char> {
        let c = self.0.chars().next().ok_or("incomplete expression")?;
        self.0 = &self.0[c.len_utf8()..];
        Ok(c)
    }
    fn literal(&mut self) -> R<String> {
        let q = self.ch()?;
        let mut s = String::new();
        loop {
            let c = self.ch()?;
            if c == q {
                if q == '\'' && self.0.starts_with('\'') {
                    self.ch()?;
                } else {
                    break;
                }
            }
            if c == '\\' && q == '"' {
                s.push(match self.ch()? {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    x => x,
                })
            } else {
                s.push(c)
            }
        }
        Ok(s)
    }
}
type Vars = Map<String, Value>;
#[derive(Clone)]
struct Function {
    args: Vec<String>,
    body: Vec<String>,
}
struct Editor<'a, 'b> {
    fs: &'a mut Fs<'b>,
    heap: Heap,
    windows: Windows,
    vars: Vars,
    locals: Vec<Vars>,
    funcs: Map<String, Function>,
    commands: Map<String, String>,
    depth: usize,
    quit: bool,
    failure: Option<String>,
    alt: String,
    cursor: Map<i64, (usize, usize)>,
    redirect: Option<(String, Vec<u8>)>,
}
impl Editor<'_, '_> {
    fn get(&self, n: &str) -> Option<Value> {
        if (n.starts_with("l:") || n.starts_with("a:") || !n.contains(':') && !n.starts_with('&'))
            && let Some(locals) = self.locals.last()
        {
            return locals.get(n).cloned();
        }
        self.vars.get(n).cloned()
    }
    fn put(&mut self, n: &str, v: Value) -> R<()> {
        check(
            !n.starts_with("l:") || !self.locals.is_empty(),
            "illegal local variable outside function",
        )?;
        check(!n.starts_with("a:"), "read-only argument")?;
        if (n.starts_with("l:") || !n.contains(':') && !n.starts_with('&'))
            && let Some(locals) = self.locals.last_mut()
        {
            locals.insert(n.into(), v);
        } else {
            self.vars.insert(n.into(), v);
        }
        Ok(())
    }
    fn elements(&mut self, c: &mut Cursor, end: &str, d: usize) -> R<Vec<Value>> {
        let mut v = Vec::new();
        while !c.eat(end) {
            v.push(self.expr(c, 0, d + 1)?);
            check(v.len() <= 256, "list limit")?;
            if !c.eat(",") {
                c.want(end)?;
                break;
            }
        }
        Ok(v)
    }
    fn expr(&mut self, c: &mut Cursor, min: usize, d: usize) -> R<Value> {
        self.fs.step()?;
        check(d < 32, "expression nesting")?;
        c.trim();
        let mut x = if c.0.starts_with(['\'', '"']) {
            Str(c.literal()?)
        } else if c.eat("[") {
            let items = self.elements(c, "]", d)?;
            self.heap.list(items)?
        } else if c.eat("{") {
            c.want("}")?;
            self.heap.dict(Map::new())?
        } else if c.eat("(") {
            let val = self.expr(c, 0, d + 1)?;
            c.want(")")?;
            val
        } else if c.eat("!") {
            Num(i64::from(self.expr(c, 4, d + 1)?.int()? == 0))
        } else if c.eat("-") {
            Num(self
                .expr(c, 4, d + 1)?
                .int()?
                .checked_neg()
                .ok_or("overflow")?)
        } else if c.0.starts_with(|x: char| x.is_ascii_digit()) {
            let end = c.0.find(|x: char| !x.is_ascii_digit()).unwrap_or(c.0.len());
            let n = c.0[..end].parse().map_err(|_| "bad integer")?;
            c.0 = &c.0[end..];
            Num(n)
        } else {
            let name = c.name()?;
            if c.0.starts_with('(') {
                c.want("(")?;
                let args = self.elements(c, ")", d)?;
                self.call(name, args)?
            } else {
                self.get(name)
                    .ok_or_else(|| format!("undefined variable {name}"))?
            }
        };
        loop {
            if c.0.starts_with('[') {
                c.want("[")?;
                let key = self.expr(c, 0, d + 1)?;
                if c.eat(":") {
                    let List(i) = x else {
                        return Err("list required".into());
                    };
                    let a = &self.heap.lists[i];
                    let start = key.int()? as usize;
                    let copy = a.get(start..).unwrap_or_default().to_vec();
                    x = self.heap.list(copy)?
                } else {
                    x = self.heap.index(&x, &key)?.ok_or("missing index")?
                }
                c.want("]")?;
                continue;
            }
            if matches!(x, Dict(_))
                && c.0.starts_with('.')
                && c.0[1..].starts_with(|v: char| v.is_ascii_alphabetic())
            {
                c.ch()?;
                x = self
                    .heap
                    .index(&x, &Str(c.name()?.into()))?
                    .ok_or("unknown field")?;
                continue;
            }
            c.trim();
            let Some(op) = ["==#", "==", "!=", "<=", ">=", "<", ">", ".", "+", "-"]
                .into_iter()
                .find(|t| c.0.starts_with(t))
            else {
                break;
            };
            let prec = if matches!(op, "." | "+" | "-") { 2 } else { 1 };
            if prec < min {
                break;
            }
            c.want(op)?;
            let y = self.expr(c, prec + 1, d + 1)?;
            if prec == 1 && matches!(x, List(_)) != matches!(y, List(_)) {
                self.failure = Some("can only compare List with List".into());
                x = Num(0);
                continue;
            }
            x = match op {
                "." => {
                    let mut a = x.string()?;
                    a.push_str(&y.string()?);
                    self.heap.charge(a.len())?;
                    Str(a)
                }
                "+" => {
                    if let (List(i), List(j)) = (&x, &y) {
                        let a = &self.heap.lists[*i];
                        let b = &self.heap.lists[*j];
                        check(a.len() + b.len() <= 4096, "list limit")?;
                        self.heap.list(a.iter().chain(b).cloned().collect())?
                    } else {
                        x.plus(y)?
                    }
                }
                "-" => Num(x.int()?.checked_sub(y.int()?).ok_or("overflow")?),
                _ => Num(i64::from(match op {
                    "==" | "==#" => x == y,
                    "!=" => x != y,
                    "<" => x.int()? < y.int()?,
                    ">" => x.int()? > y.int()?,
                    "<=" => x.int()? <= y.int()?,
                    _ => x.int()? >= y.int()?,
                })),
            };
        }
        Ok(x)
    }
    fn value(&mut self, s: &str) -> R<Value> {
        let mut c = Cursor(s);
        let x = self.expr(&mut c, 0, 0)?;
        check(c.0.trim().is_empty(), "trailing expression")?;
        Ok(x)
    }
    fn call(&mut self, name: &str, args: Vec<Value>) -> R<Value> {
        let arg = |i: usize| {
            args.get(i)
                .ok_or_else(|| format!("{name}: missing argument"))
        };
        match name {
            "line" | "col" => {
                check(arg(0)?.string()? == ".", "expected current position")?;
                let id = self.windows.call(&mut self.heap, "win_getid", &[])?.int()?;
                let (row, col) = self.cursor.get(&id).copied().unwrap_or((1, 1));
                Ok(Num(if name == "line" { row } else { col } as i64))
            }
            "string" => Ok(Str(self.heap.show(arg(0)?, 0, &mut 65536)?)),
            "exists" => Ok(Num(i64::from(self.get(&arg(0)?.string()?).is_some()))),
            "len" | "empty" => {
                let len = match arg(0)? {
                    Str(s) => s.len(),
                    List(i) => self.heap.lists[*i].len(),
                    Dict(i) => self.heap.dicts[*i].len(),
                    Num(n) => usize::from(*n != 0),
                };
                Ok(Num(if name == "len" {
                    len as i64
                } else {
                    i64::from(len == 0)
                }))
            }
            "get" => Ok(self
                .heap
                .index(arg(0)?, arg(1)?)?
                .unwrap_or(arg(2)?.clone())),
            "add" => {
                let List(i) = arg(0)? else {
                    return Err("list required".into());
                };
                self.heap.charge(32)?;
                let a = &mut self.heap.lists[*i];
                check(a.len() < 4096, "list size")?;
                a.push(arg(1)?.clone());
                Ok(List(*i))
            }
            "repeat" => {
                let List(i) = arg(0)? else {
                    return Err("list required".into());
                };
                let n = arg(1)?.int()?;
                check(
                    (0..=4096).contains(&n) && self.heap.lists[*i].len() * n as usize <= 4096,
                    "repeat limit",
                )?;
                let mut vs = vec![];
                for _ in 0..n {
                    vs.extend_from_slice(&self.heap.lists[*i])
                }
                self.heap.list(vs)
            }
            "fnameescape" => Ok(Str(escape(&arg(0)?.string()?))),
            "expand" => {
                let s = arg(0)?.string()?;
                Ok(Str(match s.as_str() {
                    "%:t" => base(self.windows.name()).into(),
                    "%" => self.windows.name().into(),
                    _ if s.starts_with("~/") => format!(
                        "{}/{}",
                        self.fs.env.get("HOME").map_or("", String::as_str),
                        &s[2..]
                    ),
                    _ => s,
                }))
            }
            "writefile" => {
                let List(i) = arg(0)? else {
                    return Err("writefile requires list".into());
                };
                let p = arg(1)?.string()?;
                let flags = args
                    .get(2)
                    .map(Value::string)
                    .transpose()?
                    .unwrap_or_default();
                check(flags.chars().all(|c| "ab".contains(c)), "bad write flags")?;
                let mut bytes =
                    if flags.contains('a') && self.fs.files.contains_key(&self.fs.path(&p)?) {
                        self.fs.read(&p)?.to_vec()
                    } else {
                        Vec::new()
                    };
                let vs = &self.heap.lists[*i];
                for (j, v) in vs.iter().enumerate() {
                    bytes.extend(v.string()?.replace('\n', "\0").bytes());
                    if j + 1 < vs.len() || !flags.contains('b') {
                        bytes.push(b'\n')
                    }
                    check(bytes.len() <= LIMIT, "file size")?
                }
                self.fs.write(&p, bytes, 0o644)?;
                Ok(Num(0))
            }
            _ if self.funcs.contains_key(name) => {
                let f = self.funcs[name].clone();
                check(
                    self.locals.len() < 24 && f.args.len() == args.len(),
                    "function arity or depth",
                )?;
                let locals = f
                    .args
                    .iter()
                    .zip(args)
                    .map(|(k, v)| (format!("a:{k}"), v))
                    .collect();
                self.locals.push(locals);
                let value = self.block(&f.body);
                self.locals.pop();
                Ok(value?.unwrap_or(Num(0)))
            }
            _ => self.windows.call(&mut self.heap, name, &args),
        }
    }
    fn assign(&mut self, line: &str) -> R<()> {
        let mut c = Cursor(line);
        let name = c.name()?;
        let key = if c.eat("[") {
            let k = self.expr(&mut c, 0, 0)?;
            c.want("]")?;
            Some(k)
        } else {
            None
        };
        let sum = c.eat("+=");
        if !sum {
            c.want("=")?
        }
        let rhs = self.value(c.0)?;
        if let Some(key) = key {
            check(!sum, "unsupported compound assignment")?;
            match self.get(name) {
                Some(List(i)) => {
                    *self.heap.lists[i]
                        .get_mut(key.int()? as usize)
                        .ok_or("list bounds")? = rhs
                }
                Some(Dict(i)) => {
                    self.heap.dicts[i].insert(key.string()?, rhs);
                }
                _ => return Err("expected collection".into()),
            }
            Ok(())
        } else {
            let v = if sum {
                self.get(name).ok_or("unbound lhs")?.plus(rhs)?
            } else {
                rhs
            };
            self.put(name, v)
        }
    }
    fn block(&mut self, lines: &[String]) -> R<Option<Value>> {
        check(self.depth < 40, "Ex call limit")?;
        self.depth += 1;
        let r = self.exec(lines);
        self.depth -= 1;
        r
    }
    // Sourced Ex files can still run independent commands on later
    // lines. Preserve the failure for the eventual editor exit.
    fn ex_error(&mut self, message: String) -> R<()> {
        if self.locals.is_empty() && self.depth > 1 {
            self.failure = Some(message);
            Ok(())
        } else {
            Err(message)
        }
    }
    fn exec(&mut self, lines: &[String]) -> R<Option<Value>> {
        let mut pc = 0;
        while pc < lines.len() && !self.quit {
            self.fs.step()?;
            let s = &lines[pc];
            pc += 1;
            // An Ex abbreviation can touch its argument, as in :buf3
            // or :b.log. Match the full alphabetic token so :bnext and
            // user-defined commands never turn into buffer selectors.
            if s.starts_with('b') {
                let n = s.bytes().take_while(u8::is_ascii_alphabetic).count();
                if "buffer".starts_with(&s[..n]) {
                    let old = self.windows.name().to_string();
                    let arg = unescape(s[n..].trim_start())?;
                    if let Err(message) = self.windows.select(&arg, &self.alt) {
                        self.ex_error(message)?;
                    } else if old != self.windows.name() {
                        self.alt = old;
                    }
                    continue;
                }
            }
            let (op, arg) = split(s);
            match op {
                "if" | "while" | "for" | "function!" | "function" => {
                    let mut nest = 1;
                    let mut end = pc;
                    let mut alt = None;
                    while end < lines.len() {
                        match split(&lines[end]).0 {
                            "if" | "while" | "for" | "function!" | "function" => nest += 1,
                            "endwhile" | "endif" | "endfor" | "endfunction" => {
                                nest -= 1;
                                if nest == 0 {
                                    break;
                                }
                            }
                            "else" if nest == 1 => alt = Some(end),
                            _ => {}
                        }
                        end += 1
                    }
                    check(
                        end < lines.len()
                            && split(&lines[end]).0 == format!("end{}", op.trim_end_matches('!')),
                        "mismatched block",
                    )?;
                    let body = &lines[pc..end];
                    match op {
                        "if" => {
                            let which = if self.value(arg)?.int()? != 0 {
                                &lines[pc..alt.unwrap_or(end)]
                            } else {
                                &lines[alt.map_or(end, |a| a + 1)..end]
                            };
                            if let Some(v) = self.block(which)? {
                                return Ok(Some(v));
                            }
                        }
                        "while" => {
                            while !self.quit && self.value(arg)?.int()? != 0 {
                                if let Some(v) = self.block(body)? {
                                    return Ok(Some(v));
                                }
                            }
                        }
                        "for" => {
                            let (var, expr) = arg.split_once(" in ").ok_or("bad for loop")?;
                            let List(i) = self.value(expr)? else {
                                return Err("expected list".into());
                            };
                            for v in self.heap.lists[i].clone() {
                                self.put(var, v)?;
                                if let Some(v) = self.block(body)? {
                                    return Ok(Some(v));
                                }
                            }
                        }
                        _ => {
                            let (name, tail) =
                                arg.split_once('(').ok_or("missing argument list")?;
                            let params = tail.split_once(')').ok_or("missing )")?.0.trim();
                            let args = if params.is_empty() {
                                vec![]
                            } else {
                                params.split(',').map(|s| s.trim().into()).collect()
                            };
                            self.funcs.insert(
                                name.into(),
                                Function {
                                    args,
                                    body: body.to_vec(),
                                },
                            );
                        }
                    }
                    pc = end + 1;
                }
                "return" => {
                    return Ok(Some(if arg.is_empty() {
                        Num(0)
                    } else {
                        self.value(arg)?
                    }));
                }
                "finish" => break,
                "let" => self.assign(arg)?,
                "call" => {
                    self.value(arg)?;
                }
                "echo" => {
                    let mut c = Cursor(arg);
                    while !c.0.is_empty() {
                        self.expr(&mut c, 0, 0)?;
                    }
                }
                "execute" | "exe" => {
                    let cmd = self.value(arg)?.string()?;
                    self.script(&cmd)?;
                }
                "command!" | "command" => {
                    let mut tail = arg;
                    while tail.starts_with('-') {
                        tail = split(tail).1
                    }
                    let (name, cmd) = split(tail);
                    if cmd.is_empty() {
                        check(self.commands.contains_key(name), "command not found")?
                    } else {
                        self.commands.insert(name.into(), cmd.into());
                    }
                }
                "redir!" | "redir" => {
                    if arg == "END" {
                        let (p, b) = self.redirect.take().ok_or("no active redirection")?;
                        self.fs.write(&p, b, 0o644)?
                    } else {
                        let p = arg.strip_prefix('>').ok_or("expected > file")?.trim();
                        let path = self.fs.path(p)?;
                        check(
                            op == "redir!" || !self.fs.files.contains_key(&path),
                            "file exists",
                        )?;
                        self.redirect = Some((path, vec![]))
                    }
                }
                "help" => {
                    let topic = arg.trim_end_matches("()");
                    check(topic == "winlayout", "unknown help topic")?;
                    if let Some((_, out)) = &mut self.redirect {
                        check(out.len() < 65536, "redirect limit")?;
                        out.extend(b"winlayout([tabnr])\nReturns ['leaf', id], ['row', children] or ['col', children] for a tab.\n");
                    }
                }
                "source" | "so" => self.source(&unescape(arg)?)?,
                "cd" => {
                    let dest = self.fs.path(&unescape(arg)?)?;
                    self.fs.dir(&dest, 0o100)?;
                    self.fs.cwd = dest;
                }
                "normal!" => {
                    let (row, col) = arg
                        .strip_suffix('|')
                        .and_then(|s| s.split_once('G'))
                        .ok_or("only lineGcolumn| supported")?;
                    let row: usize = row.parse().map_err(|_| "bad row")?;
                    let col: usize = col.parse().map_err(|_| "bad column")?;
                    let id = self.windows.call(&mut self.heap, "win_getid", &[])?.int()?;
                    let name = self.windows.name();
                    let text =
                        if !name.is_empty() && self.fs.files.contains_key(&self.fs.path(name)?) {
                            self.fs.text(name)?
                        } else {
                            ""
                        };
                    let row = row.clamp(1, text.lines().count().max(1));
                    let col = col.clamp(1, text.lines().nth(row - 1).map_or(1, |s| s.len().max(1)));
                    self.cursor.insert(id, (row, col));
                }
                "windo" => {
                    for id in self.windows.ids() {
                        self.windows.go(id);
                        self.script(arg)?;
                    }
                }
                "set" => {
                    for option in arg.split_whitespace() {
                        if let Some(dir) = option.strip_prefix("rtp+=") {
                            let mut paths =
                                self.get("&rtp").unwrap_or(Str(String::new())).string()?;
                            if !paths.is_empty() {
                                paths.push(',')
                            }
                            paths.push_str(dir);
                            self.put("&rtp", Str(paths))?;
                            continue;
                        }
                        if let Some(v) = option.strip_prefix("verbosefile=") {
                            self.put("&verbosefile", Str(v.into()))?;
                            continue;
                        }
                        if let Some(v) = option.strip_prefix("verbose=") {
                            self.put("&verbose", Num(v.parse().map_err(|_| "bad verbosity")?))?;
                            continue;
                        }
                        let key = option.strip_prefix("no").unwrap_or(option);
                        check(
                            matches!(key, "splitright" | "splitbelow" | "compatible"),
                            "unsupported option",
                        )?;
                        self.put(&format!("&{key}"), Num(i64::from(key == option)))?
                    }
                }
                "tabnew" | "vsplit" | "vs" | "split" | "sp" => {
                    // The new split starts with the previous buffer as its
                    // alternate. A following edit can expand # to that name.
                    self.alt = self.windows.name().to_string();
                    let vertical = op.starts_with('v');
                    let flag = if vertical {
                        "&splitright"
                    } else {
                        "&splitbelow"
                    };
                    self.windows
                        .split(vertical, self.get(flag) == Some(Num(1)), op == "tabnew")?;
                    if !arg.is_empty() {
                        self.windows.edit(self.fs, &unescape(arg)?)?
                    }
                }
                "tabnext" | "tabn" => self.windows.next(arg)?,
                "wincmd" => self.windows.move_win(arg)?,
                "edit" | "e" | "enew" => {
                    let old = self.windows.name().to_string();
                    let mut it = arg.chars();
                    let mut path = String::new();
                    while let Some(c) = it.next() {
                        match c {
                            '\\' => path.push(it.next().ok_or("trailing escape")?),
                            '#' => {
                                check(!self.alt.is_empty(), "no alternate file")?;
                                path.push_str(&self.alt)
                            }
                            '%' => path.push_str(&old),
                            _ => path.push(c),
                        }
                    }
                    if path != old {
                        self.alt = old
                    }
                    self.windows.edit(self.fs, &path)?
                }
                "silent" | "silent!" => {
                    if op == "silent!" {
                        let previous = self.failure.take();
                        let _ = self.script(arg);
                        self.failure = previous;
                    } else {
                        self.script(arg)?;
                    }
                }
                "qa!" | "qall!" | "q!" | "quit!" | "qa" | "qall" | "q" => self.quit = true,
                "w" | "write" | "wq" => {
                    let current = self.windows.name().to_string();
                    let data = if let Some(x) = self.windows.values.get(&self.windows.buffer()) {
                        x.clone()
                    } else {
                        self.fs.read(&current)?.to_vec()
                    };
                    self.fs
                        .write(if arg.is_empty() { &current } else { arg }, data, 0o644)?;
                    if arg.is_empty() || arg == current {
                        self.windows.values.remove(&self.windows.buffer());
                    }
                    self.quit = op == "wq"
                }
                _ if s.starts_with("%s/") => {
                    let mut parts = s[3..].split('/');
                    let from = parts.next().unwrap_or("");
                    let to = parts.next().ok_or("substitute")?;
                    let flags = parts.next().ok_or("missing delimiter")?;
                    check(
                        !from.is_empty()
                            && matches!(flags, "" | "g")
                            && !from.contains(['.', '*', '[', '^', '$', '\\'])
                            && !to.contains(['&', '\\'])
                            && parts.next().is_none(),
                        "only literal substitutions",
                    )?;
                    let id = self.windows.buffer();
                    let text = if let Some(bytes) = self.windows.values.get(&id) {
                        core::str::from_utf8(bytes).map_err(|_| "binary buffer")?
                    } else {
                        self.fs.text(self.windows.name())?
                    };
                    check(text.contains(from), "pattern not found")?;
                    check(
                        text.matches(from).count() * to.len() + text.len() <= LIMIT,
                        "substitution limit",
                    )?;
                    let out = if flags == "g" {
                        text.replace(from, to)
                    } else {
                        text.split_inclusive('\n')
                            .map(|s| s.replacen(from, to, 1))
                            .collect()
                    };
                    self.windows.values.insert(id, out.into_bytes());
                }
                _ => {
                    let Some(template) = self.commands.get(op) else {
                        self.ex_error(format!("unsupported Ex command {op}"))?;
                        continue;
                    };
                    check(
                        !arg.is_empty()
                            && template.len() + arg.len() * template.matches("<q-args>").count()
                                <= 65536,
                        "command arguments",
                    )?;
                    let escaped =
                        serde_json::to_string(arg).map_err(|_| "invalid command argument")?;
                    let line = template.replace("<q-args>", &escaped);
                    self.script(&line)?;
                }
            }
        }
        Ok(None)
    }
    fn source(&mut self, path: &str) -> R<()> {
        let src = self.fs.text(path)?.to_string();
        if let Some(Str(log)) = self.get("&verbosefile")
            && self
                .get("&verbose")
                .is_some_and(|n| n.int().is_ok_and(|k| k > 0))
        {
            let mut b = if self.fs.files.contains_key(&self.fs.path(&log)?) {
                self.fs.read(&log)?.to_vec()
            } else {
                vec![]
            };
            b.extend(format!("sourcing {path}\n").bytes());
            self.fs.write(&log, b, 0o644)?;
        }
        self.script(&src)
    }
    fn script(&mut self, s: &str) -> R<()> {
        check(s.len() <= 65536, "script length")?;
        self.heap.charge(s.len())?;
        let mut lines = Vec::<String>::new();
        for line in s.lines() {
            let line = line.trim().trim_start_matches(':').trim_start();
            if line.is_empty() || line.starts_with('"') {
                continue;
            }
            if self.get("&compatible") == Some(Num(0))
                && let Some(rest) = line.strip_prefix('\\')
            {
                lines
                    .last_mut()
                    .ok_or("unexpected continuation")?
                    .push_str(rest);
                continue;
            }
            commands(line, |cmd| lines.push(cmd.into()));
        }
        self.block(&lines)?;
        Ok(())
    }
}
fn commands(line: &str, mut emit: impl FnMut(&str)) {
    if line.starts_with("normal! ") {
        emit(line);
        return;
    }
    let mut quote = None;
    let mut start = 0;
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if quote == Some(c) {
            quote = None
        } else if quote.is_none() {
            if c == '\'' || c == '"' {
                quote = Some(c)
            } else if c == '|' {
                emit(line[start..i].trim());
                start = i + 1
            }
        }
    }
    emit(line[start..].trim());
}
fn split(s: &str) -> (&str, &str) {
    s.split_once(char::is_whitespace)
        .map_or((s, ""), |(a, b)| (a, b.trim_start()))
}
enum Startup<'a> {
    Source(&'a str),
    Ex(&'a str),
}
struct Batch<'a> {
    file: Option<&'a str>,
    log: Option<(&'a str, i64)>,
    compatible: bool,
    commands: Vec<Startup<'a>>,
}

fn batch(args: &[String]) -> R<Batch<'_>> {
    let mut log = None;
    let mut vimrc_none = false;
    let mut nocompatible = false;
    let mut file = None;
    let mut commands = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-Nu" | "-u" | "-i" => {
                check(
                    it.next().map(String::as_str) == Some("NONE"),
                    "expected NONE",
                )?;
                vimrc_none |= arg == "-u";
                nocompatible |= arg == "-Nu";
            }
            "-N" => nocompatible = true,
            "-n" | "-es" | "-Es" | "-e" | "-s" => {}
            s if s.starts_with("-V") => {
                let value = &s[2..];
                let path = value.trim_start_matches(|c: char| c.is_ascii_digit());
                let level = value[..value.len() - path.len()]
                    .parse::<i64>()
                    .map_err(|_| "verbosity")?;
                check(!path.is_empty(), "missing verbose log path")?;
                log = Some((path, level));
            }
            "-S" => commands.push(Startup::Source(it.next().ok_or("missing script")?)),
            "-c" => commands.push(Startup::Ex(it.next().ok_or("missing command")?)),
            _ => {
                check(
                    !arg.starts_with('-') && file.is_none(),
                    "unsupported option or second file",
                )?;
                file = Some(arg.as_str())
            }
        }
    }
    check(!commands.is_empty(), "expected batch commands")?;
    check(commands.len() <= 10, "too many +command or -c arguments")?;
    Ok(Batch {
        file,
        log,
        compatible: vimrc_none && !nocompatible,
        commands,
    })
}

pub(super) fn run(fs: &mut Fs, name: &str, args: &[String]) -> R<()> {
    if args == ["--version"] {
        return fs.emit(
            format!(
                "{name} (AgentOS native Ex subset) {}\n",
                env!("CARGO_PKG_VERSION")
            )
            .as_bytes(),
        );
    }
    let batch = batch(args)?;
    let mut e = Editor {
        fs,
        windows: Windows::new(),
        heap: Heap::default(),
        commands: Map::new(),
        vars: Map::new(),
        locals: vec![],
        funcs: Map::new(),
        quit: false,
        failure: None,
        alt: String::new(),
        cursor: Map::new(),
        redirect: None,
        depth: 0,
    };
    // -u NONE without -N starts in Vi compatibility mode. There the
    // C flag in cpoptions disables backslash continuation in sourced files.
    let compatible = name == "vim" && batch.compatible;
    e.put("&compatible", Num(i64::from(compatible)))?;
    for k in ["&splitright", "&splitbelow"] {
        e.put(k, Num(0))?
    }
    if let Some((path, level)) = batch.log {
        e.put("&verbosefile", Str(path.into()))?;
        e.put("&verbose", Num(level))?;
    }
    if let Some(path) = batch.file {
        e.windows.edit(e.fs, path)?
    }
    for command in batch.commands {
        if e.quit {
            break;
        }
        match command {
            Startup::Source(path) => {
                // -S occupies the same top-level Ex frame as :source, but its
                // operand is already a filename, including any trailing blanks.
                e.fs.step()?;
                e.depth = 1;
                e.source(path)?;
                e.depth = 0;
            }
            Startup::Ex(line) => e.script(line)?,
        }
    }
    if let Some(error) = e.failure {
        return Err(error);
    }
    Ok(())
}

// Discovery cannot evaluate Vimscript. Only take a complete string literal
// in writefile's second argument. Commas in lists, calls and quoted names are
// data, and the optional third argument is a set of flags.
fn writefile_target(line: &str) -> Option<String> {
    if !line.contains("writefile") {
        return None;
    }
    let mut c = Cursor(line);
    loop {
        if c.0.starts_with(['\'', '"']) {
            c.literal().ok()?;
        } else if c
            .0
            .starts_with(|x: char| x.is_ascii_alphanumeric() || "_:&".contains(x))
        {
            if c.name().ok()? == "writefile" && c.eat("(") {
                break;
            }
        } else {
            c.ch().ok()?;
        }
    }
    let mut depth = 0usize;
    loop {
        if c.0.starts_with(['\'', '"']) {
            c.literal().ok()?;
            continue;
        }
        match c.ch().ok()? {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.checked_sub(1)?,
            ',' if depth == 0 => break,
            _ => {}
        }
    }
    c.trim();
    if !c.0.starts_with(['\'', '"']) {
        return None;
    }
    let path = c.literal().ok()?;
    (c.eat(",") || c.eat(")")).then_some(path)
}

pub(super) fn inputs<'a>(fs: &'a NativeRequest, a: &'a [String], paths: &mut Set<String>) {
    let Ok(batch) = batch(a) else {
        return;
    };
    for name in [batch.file, batch.log.map(|(path, _)| path)]
        .into_iter()
        .flatten()
    {
        if let Ok(p) = fs.path(name) {
            paths.insert(p);
        }
    }
    // Follow only source edges reachable from -S/-c. Script names may have
    // arbitrary extensions. Key by the request's canonical paths to handle
    // cycles and diamonds without copying the script or reading it twice.
    let mut seen = Set::new();
    let mut scripts = Vec::new();
    let mut enqueue = |p: String, paths: &mut Set<String>, scripts: &mut Vec<&'a str>| {
        if let Some((key, f)) = fs.files.get_key_value(&p) {
            if seen.insert(key)
                && f.mode & 0o400 != 0
                && fs.dir(parent(key), 0o100).is_ok()
                && f.data.len() <= 65536
                && let Ok(src) = core::str::from_utf8(&f.data)
            {
                scripts.push(src);
            }
        } else {
            paths.insert(p);
        }
    };
    for command in batch.commands {
        match command {
            Startup::Source(name) => {
                if let Ok(p) = fs.path(name) {
                    enqueue(p, paths, &mut scripts)
                }
            }
            Startup::Ex(line) => scripts.push(line),
        }
    }
    while let Some(script) = scripts.pop() {
        for line in script.lines() {
            let line = line.trim().trim_start_matches(':').trim_start();
            if line.starts_with('"') {
                continue;
            }
            commands(line, |line| {
                let (op, rest) = split(line);
                if matches!(op, "source" | "so" | "edit" | "e")
                    && let Ok(name) = unescape(rest)
                    && let Ok(p) = fs.path(&name)
                {
                    if matches!(op, "source" | "so") {
                        enqueue(p, paths, &mut scripts)
                    } else {
                        paths.insert(p);
                    }
                }
                let target = match op {
                    "w" | "write" | "wq" if !rest.is_empty() => fs.path(rest).ok(),
                    "redir" | "redir!" => {
                        rest.strip_prefix('>').and_then(|p| fs.path(p.trim()).ok())
                    }
                    _ => writefile_target(line).and_then(|p| fs.path(&p).ok()),
                };
                if let Some(p) = target {
                    paths.insert(p);
                }
            });
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn edit(s: &str) -> R<Fs<'static>> {
        let mut fs = Fs::init(
            Input {
                v: 1,
                argv: vec![],
                cwd: "/d".into(),
                env: Map::new(),
                stdin_b64: String::new(),
                dirs: Map::from([("/d".into(), 0o755)]),
                files: Map::new(),
            },
            &|| false,
        )?;
        run(&mut fs, "vim", &["-es".into(), "-c".into(), s.into()])?;
        Ok(fs)
    }
    #[test]
    fn layout() {
        let f=edit("edit file1 | vsplit file2 | split | edit three | wincmd l | tabnew | tabnext 1 | let a = [] | windo call add(a,expand('%:t')) | call add(a,string(winlayout())) | call writefile(a,'out')").unwrap();
        assert_eq!(
            f.text("out").unwrap(),
            "three\nfile2\nfile1\n['row', [['col', [['leaf', 1002], ['leaf', 1001]]], ['leaf', 1000]]]\n"
        );
    }
    #[test]
    fn buffer_selectors() {
        for (selector, expected) in [
            ("b", "notes"),
            ("buffer 1", "alpha.log"),
            ("buf1", "alpha.log"),
            ("b.log", "alpha.log"),
            ("bu alp", "alpha.log"),
            ("b #", "alpha.log"),
            ("b1 | b #", "notes"),
            ("silent! b.missing", "notes"),
        ] {
            let fs = edit(&format!(
                "edit alpha.log | edit notes | {selector} | call writefile([expand('%')], 'out')"
            ))
            .unwrap();
            assert_eq!(fs.text("out").unwrap(), format!("{expected}\n"));
        }
        for (cmd, code) in [
            ("edit left.log | edit right.log | b.log", "E93"),
            ("edit a|b.none", "E94"),
            ("edit alpha | buffer 99", "E86"),
            ("edit beta | buffer 0", "E939"),
            ("bnext", "unsupported Ex command"),
        ] {
            assert!(edit(cmd).err().unwrap().starts_with(code));
        }
    }
    #[test]
    fn failed_buffer_selection_keeps_current_window() {
        let mut fs = edit("").unwrap();
        let source = b"b.unknown\ncall writefile([expand('%')], 'chosen')\n";
        fs.write("src", source.to_vec(), 0o644).unwrap();
        let err = run(
            &mut fs,
            "vim",
            &["-c".into(), "edit a | edit b | source src".into()],
        )
        .unwrap_err();
        assert!(err.starts_with("E94"));
        assert_eq!(fs.text("chosen").unwrap(), "b\n");
    }
    #[test]
    fn compatibility_and_error_state() {
        assert!(edit("let l:bad=1").is_err());
        assert!(edit("let items=[1]\nif items ==# 'x'\nqa!\nendif").is_err());
        let mut fs =
            edit("edit alpha | vsplit | edit #.copy | call writefile([expand('%:t')], 'path')")
                .unwrap();
        assert_eq!(fs.text("path").unwrap(), "alpha.copy\n");
        let script = "let words=[\n\\ 'two',\n\\ ]\ncall writefile(words,'items')";
        let mut argv = vec![
            "-Es".into(),
            "-u".into(),
            "NONE".into(),
            "-c".into(),
            script.into(),
        ];
        assert!(run(&mut fs, "vim", &argv).is_err());
        argv[1] = "-Nu".into();
        run(&mut fs, "vim", &argv).unwrap();
        assert_eq!(fs.text("items").unwrap(), "two\n");
    }
    #[test]
    fn commands() {
        let f=edit("function! Collect(xs,n)\nif a:n > 0\ncall add(a:xs,a:n)\ncall Collect(a:xs,a:n - 1)\nendif\nendfunction\nlet x=[]\ncall Collect(x,3)\ncommand! -nargs=1 Store call writefile(x,<q-args>)\nStore numbers\nqa!").unwrap();
        assert_eq!(f.text("numbers").unwrap(), "3\n2\n1\n");
        for s in [
            "call writefile(['x'],'../oops')",
            "let a=[] | let a[3]=1",
            "while 1 | endwhile",
            "call missing()",
            "source missing.vim",
        ] {
            assert!(edit(s).is_err())
        }
    }
}
