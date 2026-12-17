//! A local Turtle graph and SPARQL SELECT over basic graph patterns.
//! Graphs are sets of triples, query solutions retain multiplicity.
use super::*;
use alloc::{boxed::Box, rc::Rc};
use core::cmp::Ordering;

const TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
const LANG: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#langString";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Term {
    Blank(Rc<str>),
    Iri(Rc<str>),
    Literal {
        value: Rc<str>,
        language: Rc<str>,
        datatype: Rc<str>,
    },
}
impl Term {
    pub fn value(&self) -> &str {
        match self {
            Self::Iri(i) | Self::Blank(i) => i,
            Self::Literal { value, .. } => value,
        }
    }
    fn literal(value: &str, language: &str, datatype: &str) -> Self {
        Self::Literal {
            value: value.into(),
            language: language.into(),
            datatype: datatype.into(),
        }
    }
    fn plain(s: &str) -> Self {
        Self::literal(
            s,
            "",
            concat!("http://www.w3.org/2001/XMLSchema#", "string"),
        )
    }
    fn numeric(&self) -> Option<f64> {
        if let Self::Literal {
            value, datatype, ..
        } = self
            && matches!(
                datatype.strip_prefix(XSD),
                Some("integer" | "decimal" | "float" | "double" | "long" | "int")
            )
        {
            return value.parse::<f64>().ok().filter(|v| v.is_finite());
        }
        None
    }
    fn compare(&self, other: &Self) -> Ordering {
        match (self.numeric(), other.numeric()) {
            (Some(x), Some(y)) => x.total_cmp(&y),
            (Some(_), None) if matches!(other, Self::Literal { .. }) => Ordering::Less,
            (None, Some(_)) if matches!(self, Self::Literal { .. }) => Ordering::Greater,
            _ => self.cmp(other),
        }
    }
    pub fn turtle(&self) -> String {
        match self {
            Self::Iri(i) => format!("<{i}>"),
            Self::Blank(i) => format!("_:{i}"),
            Self::Literal {
                value,
                language,
                datatype,
            } => {
                let mut s = String::from("\"");
                for c in value.chars() {
                    match c {
                        '\t' => s.push_str("\\t"),
                        '\n' => s.push_str("\\n"),
                        '\r' => s.push_str("\\r"),
                        '"' => s.push_str("\\\""),
                        '\\' => s.push_str("\\\\"),
                        c if c.is_control() => s.push_str(&format!("\\u{:04X}", c as u32)),
                        c => s.push(c),
                    }
                }
                s.push('"');
                if !language.is_empty() {
                    s.push('@');
                    s.push_str(language)
                } else if datatype.strip_prefix(XSD) != Some("string") {
                    s.push_str(&format!("^^<{datatype}>"))
                }
                s
            }
        }
    }
}

pub type Triple = [Term; 3];
#[derive(Default)]
pub struct Graph {
    // Posting lists point into first-seen order. A lookup on a bound
    // term must not reorder a join relative to scanning the Turtle stream.
    triples: Vec<Triple>,
    by_term: [BTreeMap<Term, Vec<usize>>; 3],
}
#[derive(Debug)]
pub struct Selection {
    /// In projection order, without '?'.
    pub variables: Vec<String>,
    pub rows: Vec<Vec<Option<Term>>>,
}
type Row = BTreeMap<String, Term>;
#[derive(Clone)]
enum Slot {
    Value(Term),
    Var(String),
}
impl Slot {
    fn get<'a>(&'a self, row: &'a Row) -> Option<&'a Term> {
        match self {
            Self::Value(t) => Some(t),
            Self::Var(k) => row.get(k),
        }
    }
}
type Pattern = [Slot; 3];
enum Filter {
    Slot(Slot),
    Not(Box<Self>),
    Bin(String, Box<Self>, Box<Self>),
    Call(String, Vec<Self>),
}
struct Query {
    columns: Vec<String>,
    distinct: bool,
    patterns: Vec<Pattern>,
    filters: Vec<Filter>,
    order: Vec<(String, bool)>,
    offset: usize,
    limit: usize,
}
fn unescape(s: &mut &str, iri: bool) -> Result<char> {
    let c = s.chars().next().ok_or("missing escape")?;
    *s = &s[c.len_utf8()..];
    if matches!(c, 'u' | 'U') {
        let n = if c == 'u' { 4 } else { 8 };
        let v = s.get(..n).ok_or("invalid unicode escape")?;
        *s = &s[n..];
        return u32::from_str_radix(v, 16)
            .ok()
            .and_then(char::from_u32)
            .ok_or("invalid unicode scalar".into());
    }
    if iri {
        return Err("invalid IRI escape".into());
    }
    Ok(match c {
        't' => '\t',
        'n' => '\n',
        'r' => '\r',
        'b' => '\x08',
        'f' => '\x0c',
        '\'' | '"' | '\\' => c,
        _ => return Err("unknown escape".into()),
    })
}
fn lex(mut s: &str) -> Result<Vec<String>> {
    if s.len() > LIMIT {
        return Err("input limit".into());
    }
    let mut out = vec![];
    while !s.is_empty() {
        if out.len() >= 65536 {
            return Err("token limit".into());
        }
        s = s.trim_start();
        let Some(ch) = s.chars().next() else { break };
        if ch == '#' {
            s = s.find('\n').map_or("", |i| &s[i..]);
            continue;
        }
        if matches!(s.get(..2), Some("^^" | "!=" | "||" | "&&" | ">=" | "<=")) {
            out.push(s[..2].into());
            s = &s[2..];
            continue;
        }
        let iri = ch == '<'
            && s[1..]
                .find(|c: char| c == '>' || c.is_whitespace() || c == '<')
                .is_some_and(|i| s[i + 1..].starts_with('>'));
        if matches!(ch, '"' | '\'') || iri {
            let delim = if iri {
                ">"
            } else if s.starts_with("\"\"\"") || s.starts_with("'''") {
                &s[..3]
            } else {
                &s[..1]
            };
            s = &s[delim.len()..];
            let mut tok = if iri {
                String::from("<")
            } else {
                String::from("\"")
            };
            while !s.starts_with(delim) {
                let ch = s.chars().next().ok_or("unterminated RDF string or IRI")?;
                s = &s[ch.len_utf8()..];
                let c = if ch == '\\' {
                    unescape(&mut s, iri)?
                } else {
                    ch
                };
                if iri && (c <= ' ' || "<>\"{}|^\\\x60".contains(c))
                    || delim.len() == 1 && matches!(ch, '\n' | '\r')
                {
                    return Err("invalid RDF character".into());
                }
                tok.push(c)
            }
            s = &s[delim.len()..];
            out.push(tok);
            continue;
        }
        if "{}();,.*[]=!<>".contains(ch)
            && !(ch == '.' && s.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
        {
            out.push(ch.to_string());
            s = &s[1..];
            continue;
        }
        let i = s
            .find(|c: char| c.is_whitespace() || "{}();,*[]<>\"'!&|=^#".contains(c))
            .unwrap_or(s.len());
        let word = s[..i].trim_end_matches('.');
        if word.is_empty() {
            return Err(format!("unexpected character {ch}"));
        }
        out.push(word.into());
        s = &s[word.len()..]
    }
    Ok(out)
}
struct Parser {
    input: Vec<String>,
    pos: usize,
    prefix: BTreeMap<String, String>,
    vars: Vec<String>,
    query: bool,
    bytes: usize,
}
fn variable(s: &str) -> Option<&str> {
    s.strip_prefix(['?', '$'])
        .filter(|k| !k.is_empty() && k.chars().all(|c| c == '_' || c.is_alphanumeric()))
}
impl Parser {
    fn new(s: &str, query: bool) -> Result<Self> {
        Ok(Self {
            input: lex(s)?,
            pos: 0,
            prefix: BTreeMap::new(),
            vars: vec![],
            query,
            bytes: 0,
        })
    }
    fn peek(&self) -> &str {
        self.input.get(self.pos).map(String::as_str).unwrap_or("")
    }
    fn eat(&mut self, t: &str) -> bool {
        if self.peek().eq_ignore_ascii_case(t) {
            self.pos += 1;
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
        let v = self
            .input
            .get(self.pos)
            .ok_or("unexpected end of input")?
            .clone();
        self.pos += 1;
        Ok(v)
    }
    fn prefix(&mut self) -> Result<bool> {
        let turtle = !self.query && self.eat("@prefix");
        if !turtle && !self.eat("PREFIX") {
            return Ok(false);
        }
        let name = self.take()?;
        let iri = self.take()?;
        self.prefix.insert(
            name.strip_suffix(':').ok_or("expected prefix:")?.into(),
            iri.strip_prefix('<').ok_or("expected IRI")?.into(),
        );
        if turtle {
            self.need(".")?
        }
        Ok(true)
    }
    fn iri(&mut self, name: &str) -> Result<Term> {
        if let Some(v) = name.strip_prefix('<') {
            return Ok(Term::Iri(v.into()));
        }
        let (prefix, local) = name.split_once(':').ok_or("expected RDF term")?;
        if prefix == "_" && !local.is_empty() {
            return Ok(Term::Blank(local.into()));
        }
        let base = self
            .prefix
            .get(prefix)
            .ok_or_else(|| format!("undeclared prefix {prefix}"))?;
        self.bytes += base.len();
        if self.bytes > 4 * LIMIT {
            return Err("expanded IRI limit".into());
        }
        Ok(Term::Iri(format!("{base}{local}").into()))
    }
    fn slot(&mut self) -> Result<Slot> {
        let word = self.take()?;
        if self.query
            && let Some(k) = variable(&word)
        {
            if !self.vars.iter().any(|v| v == k) {
                self.vars.push(k.into())
            }
            if self.vars.len() > 128 {
                return Err("variable limit".into());
            }
            return Ok(Slot::Var(k.into()));
        }
        let t = if let Some(l) = word.strip_prefix('"') {
            if self.peek().starts_with('@') {
                let lang = self.take()?[1..].to_ascii_lowercase();
                if lang.is_empty() || !lang.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                    return Err("invalid language tag".into());
                }
                Term::literal(l, &lang, LANG)
            } else if self.eat("^^") {
                let dt = self.take()?;
                let Term::Iri(name) = self.iri(&dt)? else {
                    return Err("expected datatype IRI".into());
                };
                Term::literal(l, "", &name)
            } else {
                Term::plain(l)
            }
        } else if matches!(word.as_str(), "true" | "false") {
            Term::literal(&word, "", &format!("{XSD}boolean"))
        } else if word.parse::<f64>().is_ok_and(|v| v.is_finite()) {
            let kind = if word.contains(['e', 'E']) {
                "double"
            } else if word.contains('.') {
                "decimal"
            } else {
                "integer"
            };
            Term::literal(&word, "", &format!("{XSD}{kind}"))
        } else {
            self.iri(&word)?
        };
        Ok(Slot::Value(t))
    }
    fn triples(&mut self, patterns: &mut Vec<Pattern>) -> Result<()> {
        let subj = self.slot()?;
        if matches!(subj, Slot::Value(Term::Literal { .. })) {
            return Err("literal as subject".into());
        }
        loop {
            let p = if self.peek() == "a" {
                self.pos += 1;
                Slot::Value(Term::Iri(TYPE.into()))
            } else {
                self.slot()?
            };
            if matches!(p, Slot::Value(Term::Blank(_) | Term::Literal { .. })) {
                return Err("predicate must be an IRI".into());
            }
            loop {
                if patterns.len() >= if self.query { 128 } else { 32768 } {
                    return Err("triple limit".into());
                }
                patterns.push([subj.clone(), p.clone(), self.slot()?]);
                if !self.eat(",") {
                    break;
                }
            }
            if !self.eat(";") {
                break;
            }
            while self.eat(";") {}
            if matches!(self.peek(), "." | "}") {
                break;
            }
        }
        if !self.query || !(self.peek() == "}" || self.peek().eq_ignore_ascii_case("FILTER")) {
            self.need(".")?
        }
        Ok(())
    }
    fn filter(&mut self, min: u8, mut depth: u8) -> Result<Filter> {
        if depth > 32 {
            return Err("filter depth".into());
        }
        let mut x = if self.eat("!") {
            Filter::Not(Box::new(self.filter(4, depth + 1)?))
        } else if self.eat("(") {
            let x = self.filter(0, depth + 1)?;
            self.need(")")?;
            x
        } else if self.input.get(self.pos + 1).is_some_and(|s| s == "(") {
            let f = self.take()?.to_ascii_uppercase();
            self.need("(")?;
            let mut args = vec![self.filter(0, depth + 1)?];
            while self.eat(",") {
                args.push(self.filter(0, depth + 1)?)
            }
            self.need(")")?;
            match (f.as_str(), args.len()) {
                (
                    "STR" | "LANG" | "DATATYPE" | "BOUND" | "LCASE" | "UCASE" | "ISIRI"
                    | "ISLITERAL",
                    1,
                )
                | ("STRSTARTS" | "STRENDS" | "CONTAINS", 2) => (),
                _ => return Err(format!("unsupported function or arity {f}")),
            }
            Filter::Call(f, args)
        } else {
            Filter::Slot(self.slot()?)
        };
        loop {
            let p = match self.peek() {
                "||" => 1,
                "&&" => 2,
                "=" | "!=" | "<" | ">" | "<=" | ">=" => 3,
                _ => break,
            };
            if p < min {
                break;
            }
            depth += 1;
            let op = self.take()?;
            x = Filter::Bin(op, Box::new(x), Box::new(self.filter(p + 1, depth)?));
        }
        Ok(x)
    }
    fn query(mut self) -> Result<Query> {
        while self.prefix()? {}
        self.need("SELECT")?;
        let distinct = self.eat("DISTINCT");
        let all = self.eat("*");
        let mut columns = vec![];
        if !all {
            while let Some(v) = variable(self.peek()) {
                if columns.iter().any(|n| n == v) {
                    return Err("duplicate projection".into());
                }
                columns.push(v.to_string());
                self.pos += 1
            }
            if columns.is_empty() || columns.len() > 128 {
                return Err("expected SELECT variables".into());
            }
        }
        self.eat("WHERE");
        self.need("{")?;
        let mut patterns = vec![];
        let mut filters = vec![];
        while !self.eat("}") {
            if self.eat("FILTER") {
                filters.push(self.filter(0, 0)?);
                self.eat(".");
            } else {
                self.triples(&mut patterns)?
            }
        }
        if all {
            columns = core::mem::take(&mut self.vars)
        }
        let mut order = vec![];
        if self.eat("ORDER") {
            self.need("BY")?;
            while variable(self.peek()).is_some()
                || self.peek().eq_ignore_ascii_case("ASC")
                || self.peek().eq_ignore_ascii_case("DESC")
            {
                let desc = self.eat("DESC");
                let wrapped = desc || self.eat("ASC");
                if wrapped {
                    self.need("(")?
                }
                let k = self.take()?;
                order.push((variable(&k).ok_or("expected sort variable")?.into(), desc));
                if wrapped {
                    self.need(")")?
                }
            }
            if order.is_empty() {
                return Err("missing order expression".into());
            }
        }
        let (mut limit, mut offset) = (usize::MAX, 0);
        while !self.peek().is_empty() {
            let n = if self.eat("LIMIT") {
                &mut limit
            } else if self.eat("OFFSET") {
                &mut offset
            } else {
                return Err("unsupported solution modifier".into());
            };
            *n = self.take()?.parse().map_err(|_| "invalid result count")?;
        }
        Ok(Query {
            columns,
            distinct,
            patterns,
            filters,
            order,
            offset,
            limit,
        })
    }
}

fn flag(b: bool) -> Term {
    Term::literal(
        if b { "true" } else { "false" },
        "",
        &format!("{XSD}boolean"),
    )
}
fn truth(t: &Term) -> bool {
    match t {
        Term::Literal {
            value, datatype, ..
        } if datatype.strip_prefix(XSD) == Some("boolean") => {
            value.as_ref() == "true" || value.as_ref() == "1"
        }
        Term::Literal { value, .. } => t.numeric().map_or(!value.is_empty(), |v| v != 0.),
        _ => false,
    }
}
impl Filter {
    fn eval(&self, row: &Row) -> Option<Term> {
        Some(match self {
            Self::Slot(v) => v.get(row)?.clone(),
            Self::Not(e) => flag(!truth(&e.eval(row)?)),
            Self::Bin(op, l, r) => {
                let a = l.eval(row)?;
                match op.as_str() {
                    "&&" => flag(truth(&a) && truth(&r.eval(row)?)),
                    "||" => flag(truth(&a) || truth(&r.eval(row)?)),
                    s => {
                        let ord = a.compare(&r.eval(row)?);
                        flag(match s {
                            "=" => ord.is_eq(),
                            "!=" => !ord.is_eq(),
                            "<" => ord.is_lt(),
                            ">" => ord.is_gt(),
                            "<=" => ord.is_le(),
                            _ => ord.is_ge(),
                        })
                    }
                }
            }
            Self::Call(f, args) => {
                let first = args[0].eval(row);
                if f == "BOUND" {
                    return Some(flag(first.is_some()));
                }
                let a = first?;
                match f.as_str() {
                    "STR" => Term::plain(a.value()),
                    "LANG" => {
                        if let Term::Literal { language, .. } = &a {
                            Term::plain(language)
                        } else {
                            return None;
                        }
                    }
                    "DATATYPE" => {
                        if let Term::Literal { datatype, .. } = a {
                            Term::Iri(datatype)
                        } else {
                            return None;
                        }
                    }
                    "LCASE" => Term::plain(&a.value().to_lowercase()),
                    "UCASE" => Term::plain(&a.value().to_uppercase()),
                    "ISIRI" => flag(matches!(a, Term::Iri(_))),
                    "ISLITERAL" => flag(matches!(a, Term::Literal { .. })),
                    op => {
                        let b = args.get(1)?.eval(row)?;
                        flag(match op {
                            "STRSTARTS" => a.value().starts_with(b.value()),
                            "STRENDS" => a.value().ends_with(b.value()),
                            _ => a.value().contains(b.value()),
                        })
                    }
                }
            }
        })
    }
}
fn bind(row: &Row, pattern: &Pattern, triple: &Triple) -> Option<Row> {
    for (slot, t) in pattern.iter().zip(triple) {
        if slot.get(row).is_some_and(|value| value != t) {
            return None;
        }
    }
    let mut result = row.clone();
    for (slot, t) in pattern.iter().zip(triple) {
        if let Slot::Var(k) = slot {
            if let Some(existing) = result.get(k) {
                if existing != t {
                    return None;
                }
            } else {
                result.insert(k.clone(), t.clone());
            }
        }
    }
    Some(result)
}
impl Graph {
    /// Parse Turtle with explicit prefixes and absolute IRIs. No network,
    /// implicit files, inferred triples or external namespace service.
    pub fn parse(s: &str) -> Result<Self> {
        Self::parse_checked(s, &|| false)
    }
    fn parse_checked(s: &str, cancel: Cancel) -> Result<Self> {
        let mut budget = Budget::new(cancel);
        let mut p = Parser::new(s, false)?;
        let mut patterns = vec![];
        while !p.peek().is_empty() {
            budget.tick()?;
            if !p.prefix()? {
                p.triples(&mut patterns)?
            }
        }
        let mut g = Self::default();
        let mut seen = BTreeSet::new();
        for pat in patterns {
            budget.tick()?;
            let [Slot::Value(s), Slot::Value(p), Slot::Value(o)] = pat else {
                return Err("variable in Turtle".into());
            };
            let triple = [s, p, o];
            if seen.insert(triple.clone()) {
                for (index, t) in g.by_term.iter_mut().zip(&triple) {
                    index.entry(t.clone()).or_default().push(g.triples.len());
                }
                g.triples.push(triple);
            }
        }
        Ok(g)
    }
    pub fn triples(&self) -> impl Iterator<Item = &Triple> {
        self.triples.iter()
    }
    /// Join the solution mappings before applying group filters. ORDER BY
    /// may refer to variables not present in the final projection.
    pub fn select(&self, s: &str) -> Result<Selection> {
        self.select_checked(s, &|| false)
    }
    fn select_checked(&self, s: &str, cancel: Cancel) -> Result<Selection> {
        let mut budget = Budget::new(cancel);
        let q = Parser::new(s, true)?.query()?;
        let mut rows = vec![Row::new()];
        let mut work = 0;
        for pattern in &q.patterns {
            let mut next = vec![];
            let mut cells = 0;
            for row in &rows {
                budget.tick()?;
                let candidates = pattern
                    .iter()
                    .zip(&self.by_term)
                    .filter_map(|(slot, index)| {
                        slot.get(row)
                            .map(|key| index.get(key).map_or(&[][..], Vec::as_slice))
                    })
                    .min_by_key(|list| list.len());
                for n in 0..candidates.map_or(self.triples.len(), <[usize]>::len) {
                    let triple = &self.triples[candidates.map_or(n, |idx| idx[n])];
                    budget.tick()?;
                    work += 1;
                    if work > 8 * LIMIT {
                        return Err("join work limit".into());
                    }
                    if let Some(r) = bind(row, pattern, triple) {
                        cells += r.len() + 1;
                        if cells > 65536 {
                            return Err("binding limit".into());
                        }
                        next.push(r)
                    }
                }
            }
            rows = next;
            if rows.is_empty() {
                break;
            }
        }
        if q.filters.len().saturating_mul(rows.len()) > LIMIT {
            return Err("filter work limit".into());
        }
        if !q.filters.is_empty() {
            let mut kept = 0;
            'row: for i in 0..rows.len() {
                for f in &q.filters {
                    budget.tick()?;
                    if !f.eval(&rows[i]).as_ref().is_some_and(truth) {
                        continue 'row;
                    }
                }
                rows.swap(i, kept);
                kept += 1;
            }
            rows.truncate(kept);
        }
        if !q.order.is_empty() {
            rows = graphitesql::util::sorter::try_sqlite_sort_by(
                rows,
                |a, b| {
                    for (k, desc) in &q.order {
                        let cmp = match (a.get(k), b.get(k)) {
                            (Some(x), Some(y)) => x.compare(y),
                            (x, y) => x.cmp(&y),
                        };
                        if !cmp.is_eq() {
                            return if *desc { cmp.reverse() } else { cmp };
                        }
                    }
                    Ordering::Equal
                },
                || budget.tick(),
            )?;
        }
        let mut seen = BTreeSet::new();
        let mut data = vec![];
        let mut skip = q.offset;
        if rows.len().saturating_mul(q.columns.len()) > 131072 {
            return Err("projection limit".into());
        }
        for r in rows {
            budget.tick()?;
            if data.len() >= q.limit {
                break;
            }
            let row: Vec<_> = q.columns.iter().map(|v| r.get(v).cloned()).collect();
            if q.distinct && !seen.insert(row.clone()) {
                continue;
            }
            if skip > 0 {
                skip -= 1;
                continue;
            }
            data.push(row)
        }
        Ok(Selection {
            variables: q.columns,
            rows: data,
        })
    }
}

pub(super) struct Args<'a> {
    path: Option<&'a str>,
    query: Source<'a>,
    csv: bool,
}
impl<'a> Args<'a> {
    pub(super) fn parse(a: &[&'a str]) -> Result<Self> {
        let (mut path, mut query, mut csv) = (None, None, false);
        let mut args = a.iter().copied();
        while let Some(k) = args.next() {
            match k {
                "--data" | "-d" => path = Some(args.next().ok_or("missing data path")?),
                "--query" | "-q" => {
                    query = Some(Source::File(args.next().ok_or("missing query path")?))
                }
                "--results" => {
                    csv = match args.next() {
                        Some("csv") => true,
                        Some("tsv") => false,
                        _ => return Err("expected csv or tsv".into()),
                    }
                }
                _ if !k.starts_with('-') && query.is_none() => query = Some(Source::Inline(k)),
                _ => return Err(format!("unsupported argument {k}")),
            }
        }
        let query = query.ok_or("missing query")?;
        Ok(Self { path, query, csv })
    }
    pub(super) fn inputs(&self) -> Inputs<'a> {
        let mut inputs = Inputs::data(self.path.as_slice());
        inputs.program(self.query);
        inputs
    }
}
impl Args<'_> {
    pub(super) fn run(self, c: &mut Context) -> Result<()> {
        let Self { path, query, csv } = self;
        let script;
        let query = match query {
            Source::Inline(q) => q,
            Source::File(p) => {
                script = c.input(p)?;
                core::str::from_utf8(&script).map_err(|_| "invalid UTF-8 query")?
            }
        };
        let b = c.input(path.unwrap_or("-"))?;
        let graph = Graph::parse_checked(
            core::str::from_utf8(&b).map_err(|_| "invalid UTF-8 graph")?,
            c.cancel,
        )?;
        let result = graph.select_checked(query, c.cancel)?;
        let sep = if csv { b"," } else { b"\t" };
        let end = if csv { b"\r\n".as_slice() } else { b"\n" };
        for (i, k) in result.variables.iter().enumerate() {
            if i > 0 {
                c.emit(sep)?
            }
            if !csv {
                c.emit(b"?")?
            }
            c.emit(k.as_bytes())?
        }
        c.emit(end)?;
        for row in result.rows {
            for (i, v) in row.into_iter().enumerate() {
                if i > 0 {
                    c.emit(sep)?
                }
                if let Some(t) = v {
                    if csv {
                        let s = t.value();
                        if matches!(t, Term::Blank(_)) {
                            c.emit(b"_:")?
                        }
                        if s.contains([',', '\n', '\r', '"']) {
                            c.emit(b"\"")?;
                            c.emit(s.replace('"', "\"\"").as_bytes())?;
                            c.emit(b"\"")?
                        } else {
                            c.emit(s.as_bytes())?
                        }
                    } else {
                        c.emit(t.turtle().as_bytes())?
                    }
                }
            }
            c.emit(end)?
        }
        Ok(())
    }
}
