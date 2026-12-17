//! Bounded AWK pattern/action interpreter. No subprocess or redirection.
use super::*;
use alloc::boxed::Box;
use regex::{Regex, RegexBuilder};

// Input fields have AWK's "numeric string" semantics. A quoted literal
// retains string comparison even if its contents would parse as a number.
#[derive(Clone, Default)]
enum Val {
    #[default]
    Empty,
    Num(f64),
    Str(String),
    Input(String),
}
fn numeric(s: &str) -> Option<f64> {
    s.trim().parse::<f64>().ok().filter(|x| x.is_finite())
}
fn prefix(s: &str) -> (&str, &str) {
    let t = s.as_bytes();
    let mut i = usize::from(matches!(t.first(), Some(b'-' | b'+')));
    while t.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1
    }
    if t.get(i) == Some(&b'.') {
        i += 1;
        while t.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1
        }
    }
    if matches!(t.get(i), Some(b'e' | b'E')) {
        let mut j = i + 1;
        if matches!(t.get(j), Some(b'+' | b'-')) {
            j += 1
        }
        if t.get(j).is_some_and(u8::is_ascii_digit) {
            while t.get(j).is_some_and(u8::is_ascii_digit) {
                j += 1
            }
            i = j
        }
    }
    s.split_at(i)
}
fn number(n: f64) -> String {
    if n == 0.0 {
        return "0".into();
    }
    if n as i64 as f64 == n {
        return (n as i64).to_string();
    }
    let sci = format!("{n:.5e}");
    if let Some((m, e)) = sci.split_once('e')
        && let Ok(e) = e.parse::<i32>()
    {
        if !(-4..6).contains(&e) {
            return format!("{}e{e:+03}", m.trim_end_matches('0').trim_end_matches('.'));
        }
        let p = (5 - e) as usize;
        let t = format!("{n:.p$}");
        return if p == 0 {
            t
        } else {
            t.trim_end_matches('0').trim_end_matches('.').into()
        };
    }
    sci
}
impl Val {
    fn text(&self) -> String {
        match self {
            Self::Empty => String::new(),
            Self::Num(n) => number(*n),
            Self::Input(s) | Self::Str(s) => s.clone(),
        }
    }
    fn numeric(&self) -> Option<f64> {
        match self {
            Self::Empty => Some(0.),
            Self::Num(n) => Some(*n),
            Self::Input(s) => numeric(s),
            _ => None,
        }
    }
    fn num(&self) -> f64 {
        self.numeric()
            .unwrap_or_else(|| numeric(prefix(self.text().trim_start()).0).unwrap_or(0.))
    }
    fn truth(&self) -> bool {
        self.numeric()
            .map_or_else(|| !self.text().is_empty(), |n| n != 0.)
    }
    fn flag(b: bool) -> Self {
        Self::Num(u8::from(b) as f64)
    }
}

fn tokens(mut s: &str) -> Result<Vec<String>> {
    let mut tokens = Vec::<String>::new();
    while !s.is_empty() {
        if tokens.len() >= 4096 {
            return Err("program token limit".into());
        }
        let ch = s.chars().next().unwrap();
        let rest = &s[ch.len_utf8()..];
        let last = tokens.last().map(String::as_str).unwrap_or(";");
        let t = match ch {
            '#' => {
                s = s.find('\n').map_or("", |i| &s[i..]);
                continue;
            }
            '\\' if rest.starts_with('\n') => {
                s = &rest[1..];
                continue;
            }
            '\n' | ';' => {
                s = rest;
                if matches!(last, ";" | "{") || ch == '\n' && matches!(last, "," | "&&" | "||") {
                    continue;
                }
                ";".into()
            }
            x if x.is_whitespace() => {
                s = rest;
                continue;
            }
            '"' | '/'
                if ch == '"'
                    || matches!(
                        last,
                        ";" | "{"
                            | "}"
                            | "~"
                            | "!~"
                            | "("
                            | ","
                            | "="
                            | "!"
                            | "&&"
                            | "||"
                            | "print"
                            | "?"
                            | ":"
                    ) =>
            {
                let mut v = ch.to_string();
                let mut it = rest.chars();
                loop {
                    match it.next().ok_or("unterminated string or regex")? {
                        c if c == ch => break,
                        '\\' => {
                            let c = it.next().ok_or("trailing escape")?;
                            match c {
                                'n' => v.push('\n'),
                                't' => v.push('\t'),
                                'r' => v.push('\r'),
                                c if c == ch || ch == '"' && c == '\\' => v.push(c),
                                _ => {
                                    v.push('\\');
                                    v.push(c)
                                }
                            }
                        }
                        '\n' => return Err("newline in literal".into()),
                        c => v.push(c),
                    }
                }
                s = it.as_str();
                // Distinguish the empty RE from the division token.
                if ch == '/' {
                    v.replace_range(..1, "@")
                }
                v
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let i = s
                    .find(|x: char| !(x.is_ascii_alphanumeric() || x == '_'))
                    .unwrap_or(s.len());
                let t = s[..i].into();
                s = &s[i..];
                t
            }
            c if c.is_ascii_digit()
                || c == '.' && rest.as_bytes().first().is_some_and(u8::is_ascii_digit) =>
            {
                let (n, tail) = prefix(s);
                s = tail;
                n.into()
            }
            c if "+-*/%!=<>~&|".contains(c)
                && matches!(
                    s.get(..2),
                    Some(
                        "++" | "--"
                            | "+="
                            | "-="
                            | "*="
                            | "/="
                            | "%="
                            | "=="
                            | "!="
                            | ">="
                            | "<="
                            | "!~"
                            | "&&"
                            | "||"
                    )
                ) =>
            {
                let t = s[..2].into();
                s = &s[2..];
                t
            }
            c if "(){},[]$?=:+-*/%<>!~".contains(c) => {
                s = rest;
                c.to_string()
            }
            _ => return Err(format!("invalid program token {ch}")),
        };
        tokens.push(t)
    }
    Ok(tokens)
}
fn name(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}
enum Expr {
    Lit(Val),
    Var(String),
    Field(Box<Expr>),
    Item(String, Box<Expr>),
    Re(Regex),
    Unary(String, Box<Expr>),
    Binary(String, Box<Expr>, Box<Expr>),
    Cond(Box<Expr>, Box<Expr>, Box<Expr>),
    Call(String, Vec<Expr>),
}
enum St {
    Print(bool, Vec<Expr>),
    Expr(Expr),
    Next,
    Exit(Option<Expr>),
    If(Expr, Vec<St>, Vec<St>),
    For(String, String, Vec<St>),
}
enum When {
    Begin,
    End,
    Always,
    Test(Expr, Option<Expr>, bool),
}
struct Rule(When, Vec<St>);
struct Parser {
    tokens: Vec<String>,
    i: usize,
}
fn compile(s: &str) -> Result<Regex> {
    RegexBuilder::new(s)
        .size_limit(LIMIT)
        .nest_limit(48)
        .build()
        .map_err(|e| e.to_string())
}
impl Parser {
    fn p(&self) -> &str {
        self.tokens.get(self.i).map(String::as_str).unwrap_or("")
    }
    fn eat(&mut self, s: &str) -> bool {
        if self.p() == s {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn need(&mut self, t: &str) -> Result<()> {
        if self.eat(t) {
            Ok(())
        } else {
            Err(format!("expected {t}"))
        }
    }
    fn take(&mut self) -> Result<String> {
        let t = self
            .tokens
            .get(self.i)
            .ok_or("unexpected end of program")?
            .clone();
        self.i += 1;
        Ok(t)
    }
    fn list(&mut self, d: usize) -> Result<Vec<Expr>> {
        let mut v = vec![self.expr(0, d + 1)?];
        while self.eat(",") {
            v.push(self.expr(0, d + 1)?)
        }
        Ok(v)
    }
    fn expr(&mut self, min: u8, mut d: usize) -> Result<Expr> {
        if d > 40 {
            return Err("expression depth".into());
        }
        let t = self.take()?;
        let mut lhs = match t.as_str() {
            "(" => {
                let e = self.expr(0, d + 1)?;
                self.need(")")?;
                e
            }
            "$" => Expr::Field(Box::new(self.expr(13, d + 1)?)),
            "+" | "-" | "!" | "++" | "--" => Expr::Unary(t, Box::new(self.expr(11, d + 1)?)),
            t if t.starts_with('"') => Expr::Lit(Val::Str(t[1..].into())),
            t if t.starts_with('@') => Expr::Re(compile(&t[1..])?),
            s if name(s) => {
                if self.eat("(") {
                    let args = if self.p() == ")" {
                        vec![]
                    } else {
                        self.list(d + 1)?
                    };
                    self.need(")")?;
                    Expr::Call(t, args)
                } else if self.eat("[") {
                    let e = self.expr(0, d + 1)?;
                    self.need("]")?;
                    Expr::Item(t, Box::new(e))
                } else if s == "length" {
                    Expr::Call(t, vec![])
                } else {
                    Expr::Var(t)
                }
            }
            _ => Expr::Lit(Val::Num(
                numeric(&t).ok_or_else(|| format!("unexpected {t}"))?,
            )),
        };
        loop {
            let op = self.p();
            let prec = match op {
                "=" | "+=" | "-=" | "*=" | "/=" | "%=" => 1,
                "?" => 2,
                "||" => 3,
                "&&" => 4,
                "in" => 5,
                "~" | "!~" => 6,
                "<" | ">" | "<=" | ">=" | "==" | "!=" => 7,
                "+" | "-" => 9,
                "*" | "/" | "%" => 10,
                "++" | "--" => 12,
                "else" | "" => break,
                s if name(s)
                    || s.starts_with([
                        '$', '"', '(', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '.',
                    ]) =>
                {
                    8
                }
                _ => break,
            };
            if prec < min {
                break;
            }
            d += 1;
            if d > 40 {
                return Err("expression depth".into());
            }
            let op = if prec == 8 {
                "cat".into()
            } else {
                self.take()?
            };
            if prec == 12 {
                lhs = Expr::Unary(format!("post{op}"), Box::new(lhs));
                continue;
            }
            if prec == 2 {
                let yes = self.expr(0, d)?;
                self.need(":")?;
                lhs = Expr::Cond(Box::new(lhs), Box::new(yes), Box::new(self.expr(1, d)?));
                continue;
            }
            lhs = Expr::Binary(
                op,
                Box::new(lhs),
                Box::new(self.expr(prec + u8::from(prec != 1), d)?),
            )
        }
        Ok(lhs)
    }
    fn body(&mut self, d: usize) -> Result<Vec<St>> {
        if d > 16 {
            return Err("block depth".into());
        }
        self.eat(";");
        if !self.eat("{") {
            return Ok(vec![self.statement(d)?]);
        }
        let mut body = vec![];
        while !self.eat("}") {
            if self.eat(";") {
                continue;
            }
            body.push(self.statement(d)?);
            if !self.eat(";") && !matches!(self.p(), "}" | "") && self.tokens[self.i - 1] != "}" {
                return Err("expected end of statement".into());
            }
        }
        Ok(body)
    }
    fn statement(&mut self, d: usize) -> Result<St> {
        Ok(match self.p() {
            "print" | "printf" => {
                let fmt = self.take()? == "printf";
                let first = self.i;
                let args = if matches!(self.p(), ";" | "}") {
                    vec![]
                } else {
                    self.list(0)?
                };
                // A top-level > on print is an output redirection. Do not turn
                // it into a numeric comparison that silently discards a file.
                let mut level = 0;
                for token in &self.tokens[first..self.i] {
                    match token.as_str() {
                        "(" | "[" => level += 1,
                        ")" | "]" => level -= 1,
                        ">" if level == 0 => return Err("output redirection unsupported".into()),
                        _ => (),
                    }
                }
                St::Print(fmt, args)
            }
            "next" => {
                self.i += 1;
                St::Next
            }
            "exit" => {
                self.i += 1;
                St::Exit(if matches!(self.p(), ";" | "}") {
                    None
                } else {
                    Some(self.expr(0, 0)?)
                })
            }
            "if" => {
                self.i += 1;
                self.need("(")?;
                let test = self.expr(0, 0)?;
                self.need(")")?;
                let yes = self.body(d + 1)?;
                if self.p() == ";" && self.tokens.get(self.i + 1).is_some_and(|x| x == "else") {
                    self.i += 1
                }
                let no = if self.eat("else") {
                    self.body(d + 1)?
                } else {
                    vec![]
                };
                St::If(test, yes, no)
            }
            "for" => {
                self.i += 1;
                self.need("(")?;
                let k = self.take()?;
                self.need("in")?;
                let a = self.take()?;
                self.need(")")?;
                if !name(&k) || !name(&a) {
                    return Err("expected array iteration".into());
                }
                St::For(k, a, self.body(d + 1)?)
            }
            _ => St::Expr(self.expr(0, 0)?),
        })
    }
    fn parse(mut self) -> Result<Vec<Rule>> {
        let mut rules = vec![];
        while self.p() != "" {
            if self.eat(";") {
                continue;
            }
            let when = if self.eat("BEGIN") {
                When::Begin
            } else if self.eat("END") {
                When::End
            } else if self.p() == "{" {
                When::Always
            } else {
                let a = self.expr(0, 0)?;
                When::Test(
                    a,
                    if self.eat(",") {
                        Some(self.expr(0, 0)?)
                    } else {
                        None
                    },
                    false,
                )
            };
            let body = if self.p() == "{" {
                self.body(0)?
            } else if matches!(when, When::Test(..)) && matches!(self.p(), ";" | "") {
                vec![St::Print(false, vec![])]
            } else {
                return Err("expected rule body".into());
            };
            rules.push(Rule(when, body))
        }
        Ok(rules)
    }
}

#[derive(PartialEq)]
enum Flow {
    Next,
    Exit,
    Continue,
}
enum Target {
    Var(String),
    Field(usize),
    Item(String, String),
}
#[derive(Default)]
struct Machine {
    vars: BTreeMap<String, Val>,
    maps: BTreeMap<String, BTreeMap<String, Val>>,
    fields: Vec<Val>,
    record: String,
    steps: usize,
    status: i32,
    stored: usize,
    regex: BTreeMap<String, Regex>,
}
fn format_args(vals: &[Val]) -> Result<String> {
    let fmt = vals.first().ok_or("missing format")?.text();
    let mut args = vals[1..].iter();
    let mut it = fmt.chars().peekable();
    let mut out = String::new();
    while let Some(ch) = it.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        if it.next_if_eq(&'%').is_some() {
            out.push('%');
            continue;
        }
        let left = it.next_if_eq(&'-').is_some();
        let zero = it.next_if_eq(&'0').is_some();
        let width = digits(&mut it)?;
        let p = if it.next_if_eq(&'.').is_some() {
            Some(digits(&mut it)?)
        } else {
            None
        };
        let v = args.next().ok_or("missing printf argument")?;
        let t = match it.next().ok_or("incomplete format")? {
            's' => {
                if let Some(n) = p {
                    v.text().chars().take(n).collect()
                } else {
                    v.text()
                }
            }
            'd' | 'i' => (v.num() as i64).to_string(),
            'x' => format!("{:x}", v.num() as i64),
            'f' => format!("{:.*}", p.unwrap_or(6), v.num()),
            'g' if p.is_none() => number(v.num()),
            _ => return Err("unsupported format conversion".into()),
        };
        if out.len() + t.len().max(width) > LIMIT {
            return Err("format limit".into());
        }
        if left {
            out.push_str(&format!("{t:<width$}"))
        } else if zero {
            let (sign, rest) = if let Some(s) = t.strip_prefix('-') {
                ("-", s)
            } else {
                ("", t.as_str())
            };
            let w = width.saturating_sub(sign.len());
            out.push_str(&format!("{sign}{rest:0>w$}"))
        } else {
            out.push_str(&format!("{t:>width$}"))
        }
    }
    Ok(out)
}
fn digits(it: &mut core::iter::Peekable<core::str::Chars<'_>>) -> Result<usize> {
    let mut n = 0;
    while let Some(ch) = it.next_if(char::is_ascii_digit) {
        n = n * 10 + (ch as usize - '0' as usize);
        if n > 4096 {
            return Err("format width limit".into());
        }
    }
    Ok(n)
}
impl Machine {
    fn tick(&mut self) -> Result<()> {
        self.steps += 1;
        if self.steps > 8 * LIMIT {
            return Err("operation limit".into());
        }
        Ok(())
    }
    fn get(&self, k: &str) -> Val {
        self.vars.get(k).cloned().unwrap_or_default()
    }
    fn set(&mut self, k: &str, v: Val) {
        self.vars.insert(k.into(), v);
    }
    fn re(&mut self, pat: &str) -> Result<&Regex> {
        if !self.regex.contains_key(pat) {
            if self.regex.len() >= 32 {
                self.regex.clear()
            }
            self.regex.insert(pat.into(), compile(pat)?);
        }
        self.regex.get(pat).ok_or("regex cache error".into())
    }
    fn split(&mut self, s: &str, fs: &str) -> Result<Vec<Val>> {
        let fields: Vec<_> = if s.is_empty() {
            vec![]
        } else if fs == " " {
            s.split_ascii_whitespace()
                .take(65537)
                .map(|s| Val::Input(s.into()))
                .collect()
        } else if fs.is_empty() {
            s.chars()
                .take(65537)
                .map(|c| Val::Input(c.to_string()))
                .collect()
        } else if fs.chars().count() == 1 {
            s.split(fs)
                .take(65537)
                .map(|s| Val::Input(s.into()))
                .collect()
        } else {
            self.re(fs)?
                .split(s)
                .take(65537)
                .map(|s| Val::Input(s.into()))
                .collect()
        };
        if fields.len() > 65536 {
            return Err("field count limit".into());
        }
        Ok(fields)
    }
    fn record(&mut self, s: String) -> Result<()> {
        self.fields = self.split(&s, &self.get("FS").text())?;
        self.set("NF", Val::Num(self.fields.len() as f64));
        self.record = s;
        Ok(())
    }
    fn rebuild(&mut self) -> Result<()> {
        let sep = self.get("OFS").text();
        let mut s = String::new();
        for (i, v) in self.fields.iter().enumerate() {
            if i > 0 {
                s.push_str(&sep)
            }
            s.push_str(&v.text());
            if s.len() > LIMIT {
                return Err("record limit".into());
            }
        }
        self.set("NF", Val::Num(self.fields.len() as f64));
        self.record = s;
        Ok(())
    }
    fn target(&mut self, l: &Expr) -> Result<Target> {
        Ok(match l {
            Expr::Var(k) => Target::Var(k.clone()),
            Expr::Field(i) => {
                let n = self.eval(i)?.num();
                if !(0.0..=65536.0).contains(&n) {
                    return Err("invalid field number".into());
                }
                Target::Field(n as usize)
            }
            Expr::Item(k, i) => Target::Item(k.clone(), self.eval(i)?.text()),
            _ => return Err("expected lvalue".into()),
        })
    }
    fn read(&self, t: &Target) -> Val {
        match t {
            Target::Var(k) => self.get(k),
            Target::Field(0) => Val::Input(self.record.clone()),
            Target::Field(n) => self.fields.get(*n - 1).cloned().unwrap_or_default(),
            Target::Item(k, i) => self
                .maps
                .get(k)
                .and_then(|m| m.get(i))
                .cloned()
                .unwrap_or_default(),
        }
    }
    fn assign(&mut self, t: Target, v: Val) -> Result<()> {
        match t {
            Target::Var(k)
                if matches!(
                    k.as_str(),
                    "RS" | "OFMT" | "CONVFMT" | "IGNORECASE" | "FPAT" | "FIELDWIDTHS"
                ) =>
            {
                return Err(format!("unsupported variable {k}"));
            }
            Target::Var(k) if k == "NF" => {
                let n = v.num();
                if !(0.0..=65536.0).contains(&n) {
                    return Err("invalid NF".into());
                }
                self.fields.resize(n as usize, Val::Empty);
                self.rebuild()?
            }
            Target::Field(0) => self.record(v.text())?,
            Target::Field(n) => {
                if self.fields.len() < n {
                    self.fields.resize(n, Val::Empty)
                }
                self.fields[n - 1] = v;
                self.rebuild()?
            }
            Target::Item(k, i) => {
                let m = self.maps.entry(k).or_default();
                let prev = m.get(&i).map_or(0, |v| i.len() + v.text().len() + 64);
                self.stored = self.stored.saturating_sub(prev) + i.len() + v.text().len() + 64;
                if self.stored > 8 * LIMIT {
                    return Err("array limit".into());
                }
                m.insert(i, v);
            }
            Target::Var(k) => {
                let previous = self.vars.get(&k).map_or(0, |v| v.text().len());
                self.stored = self.stored.saturating_sub(previous) + v.text().len();
                if self.stored > 8 * LIMIT {
                    return Err("variable limit".into());
                }
                self.set(&k, v)
            }
        }
        Ok(())
    }
    fn eval(&mut self, x: &Expr) -> Result<Val> {
        self.tick()?;
        Ok(match x {
            Expr::Lit(v) => v.clone(),
            Expr::Re(re) => Val::flag(re.is_match(&self.record)),
            Expr::Call(k, a) => self.call(k, a)?,
            Expr::Cond(t, y, n) => {
                if self.eval(t)?.truth() {
                    self.eval(y)?
                } else {
                    self.eval(n)?
                }
            }
            Expr::Var(_) | Expr::Field(_) | Expr::Item(_, _) => {
                let t = self.target(x)?;
                self.read(&t)
            }
            Expr::Unary(op, e) => match op.as_str() {
                "!" => Val::flag(!self.eval(e)?.truth()),
                "-" => Val::Num(-self.eval(e)?.num()),
                "+" => Val::Num(self.eval(e)?.num()),
                _ => {
                    let t = self.target(e)?;
                    let old = self.read(&t).num();
                    let n = old + if op.ends_with("++") { 1. } else { -1. };
                    self.assign(t, Val::Num(n))?;
                    Val::Num(if op.starts_with("post") { old } else { n })
                }
            },
            Expr::Binary(op, a, b) => {
                if matches!(op.as_str(), "=" | "+=" | "-=" | "*=" | "/=" | "%=") {
                    let t = self.target(a)?;
                    let v = self.eval(b)?;
                    let v = if op == "=" {
                        v
                    } else {
                        binary(&op[..1], self.read(&t), v)?
                    };
                    self.assign(t, v.clone())?;
                    return Ok(v);
                }
                let l = self.eval(a)?;
                match op.as_str() {
                    "&&" => Val::flag(l.truth() && self.eval(b)?.truth()),
                    "||" => Val::flag(l.truth() || self.eval(b)?.truth()),
                    "in" => {
                        let Expr::Var(k) = b.as_ref() else {
                            return Err("expected array".into());
                        };
                        Val::flag(self.maps.get(k).is_some_and(|m| m.contains_key(&l.text())))
                    }
                    "~" | "!~" => {
                        let s = l.text();
                        let hit = if let Expr::Re(re) = b.as_ref() {
                            re.is_match(&s)
                        } else {
                            let pat = self.eval(b)?.text();
                            self.re(&pat)?.is_match(&s)
                        };
                        Val::flag(hit == (op == "~"))
                    }
                    _ => binary(op, l, self.eval(b)?)?,
                }
            }
        })
    }
    fn vals(&mut self, a: &[Expr]) -> Result<Vec<Val>> {
        let mut v = vec![];
        let mut size = 0;
        for e in a {
            let value = self.eval(e)?;
            size += value.text().len();
            if size > LIMIT {
                return Err("argument size limit".into());
            }
            v.push(value)
        }
        Ok(v)
    }
    fn call(&mut self, k: &str, a: &[Expr]) -> Result<Val> {
        if let ("split", [s, Expr::Var(arr), rest @ ..]) = (k, a) {
            let text = self.eval(s)?.text();
            let fs = match rest {
                [] => self.get("FS").text(),
                [Expr::Re(re)] => re.as_str().into(),
                [e] => self.eval(e)?.text(),
                _ => return Err("split arguments".into()),
            };
            let fields = self.split(&text, &fs)?;
            if let Some(m) = self.maps.remove(arr) {
                self.stored = self.stored.saturating_sub(
                    m.iter()
                        .map(|(k, v)| k.len() + v.text().len() + 64)
                        .sum::<usize>(),
                )
            }
            let n = fields.len();
            for (i, v) in fields.into_iter().enumerate() {
                self.assign(Target::Item(arr.clone(), (i + 1).to_string()), v)?
            }
            return Ok(Val::Num(n as f64));
        }
        if let ("sub" | "gsub" | "match", [pat, arg, tail @ ..]) = (k, a) {
            let pattern = |e: &Expr, m: &mut Self| -> Result<String> {
                if let Expr::Re(re) = e {
                    Ok(re.as_str().into())
                } else {
                    Ok(m.eval(e)?.text())
                }
            };
            if k == "match" && tail.is_empty() {
                let s = self.eval(pat)?.text();
                let p = pattern(arg, self)?;
                let (start, len) = self.re(&p)?.find(&s).map_or((0., -1.), |f| {
                    (
                        (1 + s[..f.start()].chars().count()) as f64,
                        f.as_str().chars().count() as f64,
                    )
                });
                self.set("RSTART", Val::Num(start));
                self.set("RLENGTH", Val::Num(len));
                return Ok(Val::Num(start));
            }
            let p = pattern(pat, self)?;
            let repl = self.eval(arg)?.text();
            let t = match tail {
                [] => Target::Field(0),
                [e] => self.target(e)?,
                _ => return Err("substitution arguments".into()),
            };
            let s = self.read(&t).text();
            let mut out = String::new();
            let mut pos = 0;
            let mut n = 0;
            for f in self.re(&p)?.find_iter(&s) {
                out.push_str(&s[pos..f.start()]);
                let mut chars = repl.chars();
                while let Some(c) = chars.next() {
                    match c {
                        '&' => out.push_str(f.as_str()),
                        '\\' => out.push(chars.next().unwrap_or('\\')),
                        c => out.push(c),
                    }
                    if out.len() > LIMIT {
                        return Err("replacement limit".into());
                    }
                }
                n += 1;
                pos = f.end();
                if k == "sub" {
                    break;
                }
            }
            if n > 0 {
                out.push_str(&s[pos..]);
                if out.len() > LIMIT {
                    return Err("replacement limit".into());
                }
                self.assign(t, Val::Str(out))?
            }
            return Ok(Val::Num(n as f64));
        }
        let vals = self.vals(a)?;
        Ok(match (k, vals.as_slice()) {
            ("length", []) => Val::Num(self.record.chars().count() as f64),
            ("length", [v]) => Val::Num(v.text().chars().count() as f64),
            ("int", [v]) => Val::Num(v.num() as i64 as f64),
            ("tolower", [v]) => Val::Str(v.text().to_lowercase()),
            ("toupper", [v]) => Val::Str(v.text().to_uppercase()),
            ("substr", [v, i] | [v, i, _]) => Val::Str(
                v.text()
                    .chars()
                    .skip((i.num() as usize).saturating_sub(1))
                    .take(vals.get(2).map_or(usize::MAX, |n| n.num() as usize))
                    .collect(),
            ),
            ("index", [v, part]) => {
                let s = v.text();
                Val::Num(
                    s.find(&part.text())
                        .map_or(0, |i| s[..i].chars().count() + 1) as f64,
                )
            }
            ("sprintf", _) => Val::Str(format_args(&vals)?),
            _ => return Err(format!("unsupported function or argument count: {k}")),
        })
    }
    fn block(&mut self, c: &mut Context, body: &[St]) -> Result<Flow> {
        for st in body {
            self.tick()?;
            match st {
                St::Next => return Ok(Flow::Next),
                St::Exit(value) => {
                    if let Some(v) = value {
                        self.status = (self.eval(v)?.num() as i32) & 255
                    }
                    return Ok(Flow::Exit);
                }
                St::Expr(e) => {
                    self.eval(e)?;
                }
                St::Print(fmt, args) => {
                    let values = self.vals(args)?;
                    if *fmt {
                        c.emit(format_args(&values)?.as_bytes())?
                    } else {
                        if args.is_empty() {
                            c.emit(self.record.as_bytes())?
                        }
                        let sep = self.get("OFS").text();
                        for (i, v) in values.iter().enumerate() {
                            if i != 0 {
                                c.emit(sep.as_bytes())?
                            }
                            c.emit(v.text().as_bytes())?
                        }
                        c.emit(self.get("ORS").text().as_bytes())?
                    }
                }
                St::If(e, y, n) => {
                    let body = if self.eval(e)?.truth() { y } else { n };
                    let f = self.block(c, body)?;
                    if f != Flow::Continue {
                        return Ok(f);
                    }
                }
                St::For(k, arr, body) => {
                    let keys: Vec<_> = self
                        .maps
                        .get(arr)
                        .into_iter()
                        .flat_map(|m| m.keys().cloned())
                        .collect();
                    let mut budget = Budget::new(c.cancel);
                    for key in keys {
                        budget.tick()?;
                        self.set(k, Val::Input(key));
                        let f = self.block(c, body)?;
                        if f != Flow::Continue {
                            return Ok(f);
                        }
                    }
                }
            }
        }
        Ok(Flow::Continue)
    }
    fn rules(&mut self, c: &mut Context, rules: &mut [Rule], phase: u8) -> Result<Flow> {
        for Rule(when, body) in rules {
            let yes = match when {
                When::Begin => phase == 0,
                When::End => phase == 2,
                _ if phase != 1 => false,
                When::Always => true,
                When::Test(start, end, active) => {
                    let ok = *active || self.eval(start)?.truth();
                    if let Some(end) = end {
                        *active = ok && !self.eval(end)?.truth()
                    }
                    ok
                }
            };
            if yes {
                let f = self.block(c, body)?;
                if f == Flow::Next && phase != 1 {
                    return Err("next outside input".into());
                }
                if f != Flow::Continue {
                    return Ok(f);
                }
            }
        }
        Ok(Flow::Continue)
    }
}
fn binary(op: &str, a: Val, b: Val) -> Result<Val> {
    if op == "cat" {
        let mut s = a.text();
        s.push_str(&b.text());
        if s.len() > LIMIT {
            return Err("concatenation limit".into());
        }
        return Ok(Val::Str(s));
    }
    if matches!(op, "==" | "!=" | "<" | ">" | "<=" | ">=") {
        let ord = match (a.numeric(), b.numeric()) {
            (Some(x), Some(y)) => x.partial_cmp(&y).ok_or("invalid comparison")?,
            _ => a.text().cmp(&b.text()),
        };
        return Ok(Val::flag(match op {
            "==" => ord.is_eq(),
            "!=" => !ord.is_eq(),
            "<" => ord.is_lt(),
            ">" => ord.is_gt(),
            "<=" => ord.is_le(),
            _ => ord.is_ge(),
        }));
    }
    let (x, y) = (a.num(), b.num());
    let n = match op {
        "+" => x + y,
        "-" => x - y,
        "*" => x * y,
        "/" | "%" if y == 0. => return Err("division by zero".into()),
        "/" => x / y,
        "%" => x % y,
        _ => return Err("invalid operator".into()),
    };
    if !n.is_finite() {
        return Err("numeric overflow".into());
    }
    Ok(Val::Num(n))
}
fn assignment(s: &str) -> Option<(&str, &str)> {
    s.split_once('=').filter(|(k, _)| name(k))
}
fn variable(m: &mut Machine, (k, v): (&str, &str)) -> Result<()> {
    if matches!(k, "RS" | "OFMT" | "CONVFMT") {
        return Err("unsupported record or number format".into());
    }
    m.assign(
        Target::Var(k.into()),
        Val::Input(v.replace("\\t", "\t").replace("\\n", "\n")),
    )
}
enum Operand<'a> {
    Assign(&'a str, &'a str),
    Path(&'a str),
}
pub(super) struct Args<'a> {
    machine: Machine,
    scripts: Vec<Source<'a>>,
    paths: Vec<Operand<'a>>,
}
impl<'a> Args<'a> {
    pub(super) fn parse(args: &[&'a str]) -> Result<Self> {
        let mut m = Machine::default();
        for (k, v) in [("FS", " "), ("OFS", " "), ("ORS", "\n")] {
            m.set(k, Val::Str(v.into()))
        }
        for k in ["NR", "FNR", "NF"] {
            m.set(k, Val::Num(0.))
        }

        let mut scripts = vec![];
        let mut it = args.iter().copied().peekable();
        while let Some(&x) = it.peek() {
            if x == "--" {
                it.next();
                break;
            }
            if !x.starts_with('-') || x == "-" {
                break;
            }
            it.next();
            let (k, v) = x.split_at_checked(2).ok_or("bad option")?;
            let v = if v.is_empty() {
                it.next().ok_or("missing argument")?
            } else {
                v
            };
            match k {
                "-F" => m.set("FS", Val::Str(v.replace("\\t", "\t"))),
                "-v" => variable(&mut m, assignment(v).ok_or("invalid assignment")?)?,
                "-f" => scripts.push(Source::File(v)),
                _ => return Err("unknown option".into()),
            }
        }
        if scripts.is_empty() {
            scripts.push(Source::Inline(it.next().ok_or("missing program")?));
        }
        let mut paths = vec![];
        let mut named = false;
        for arg in it {
            if let Some((k, v)) = assignment(arg) {
                paths.push(Operand::Assign(k, v));
            } else {
                named = true;
                paths.push(Operand::Path(arg));
            }
        }
        if !named {
            paths.push(Operand::Path("-"));
        }
        Ok(Self {
            machine: m,
            scripts,
            paths,
        })
    }
    pub(super) fn inputs(&self) -> Inputs<'a> {
        let mut inputs = Inputs::default();
        for &script in &self.scripts {
            inputs.program(script);
        }
        for path in &self.paths {
            if let Operand::Path(p) = path {
                inputs.program(Source::File(p));
            }
        }
        inputs
    }
    pub(super) fn run(self, c: &mut Context) -> Result<()> {
        let mut m = self.machine;
        let mut src = String::new();
        for script in self.scripts {
            match script {
                Source::Inline(text) => src.push_str(text),
                Source::File(p) => {
                    let b = c.input(p)?;
                    if b.len() + src.len() > 65536 {
                        return Err("program size".into());
                    }
                    src.push_str(core::str::from_utf8(&b).map_err(|_| "bad program encoding")?);
                    src.push('\n');
                }
            }
        }
        let mut rules = Parser {
            tokens: tokens(&src)?,
            i: 0,
        }
        .parse()?;
        if m.rules(c, &mut rules, 0)? != Flow::Exit
            && rules.iter().any(|r| !matches!(r.0, When::Begin))
        {
            'input: for operand in self.paths {
                let path = match operand {
                    Operand::Path(path) => path,
                    Operand::Assign(k, v) => {
                        variable(&mut m, (k, v))?;
                        continue;
                    }
                };
                m.set("FILENAME", Val::Str(path.into()));
                m.set("FNR", Val::Num(0.));
                let b = c.input(path)?;
                let s = core::str::from_utf8(&b).map_err(|_| "invalid UTF-8 input")?;
                let mut budget = Budget::new(c.cancel);
                for row in s.split_terminator('\n') {
                    budget.tick()?;
                    for key in ["NR", "FNR"] {
                        m.set(key, Val::Num(m.get(key).num() + 1.))
                    }
                    m.record(row.into())?;
                    if m.rules(c, &mut rules, 1)? == Flow::Exit {
                        break 'input;
                    }
                }
            }
        }
        m.rules(c, &mut rules, 2)?;
        c.status = m.status;
        Ok(())
    }
}
