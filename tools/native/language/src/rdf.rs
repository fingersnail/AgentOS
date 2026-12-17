//! Turtle triples and basic SPARQL graph patterns. Bind variables by RDF
//! term, not by display text. Queries run only over the graph in this VM.
use super::*;
use Object::{Graph, TermValue};
use V::*;
const UNSUPPORTED: &str = "NotImplementedError: RDF syntax or query feature";
const INVALID: &str = "ValueError: invalid RDF input";
const TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const LIMIT: usize = 8192;
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Term {
    Iri(Rc<str>),
    Literal(Rc<str>, Option<Rc<str>>, Option<Rc<str>>),
}
impl Term {
    pub fn value(&self) -> &str {
        match self {
            Self::Iri(s) | Self::Literal(s, ..) => s,
        }
    }
    pub fn name(&self) -> &str {
        match self {
            Self::Iri(_) => "URIRef",
            _ => "Literal",
        }
    }
    pub fn show(&self, vm: &Vm<'_>, repr: bool) -> R<String> {
        if !repr {
            return Ok(self.value().into());
        }
        let quote = |s: &str| vm.show(&V::text(s), true);
        let mut opts = String::new();
        if let Self::Literal(_, lang, ty) = self {
            if let Some(s) = lang {
                opts += &format!(", lang={}", quote(s)?)
            }
            if let Some(s) = ty {
                opts += &format!(", datatype=rdflib.term.URIRef({})", quote(s)?)
            }
        }
        Ok(format!(
            "rdflib.term.{}({}{opts})",
            self.name(),
            quote(self.value())?
        ))
    }
}
type Triple = [Term; 3];
#[derive(Default)]
pub struct Store {
    triples: Vec<Triple>,
    prefixes: BTreeMap<String, String>,
}
#[derive(Clone)]
enum Slot {
    Var(usize),
    Constant(Term),
}
type Pattern = [Slot; 3];
struct Parser<'a> {
    s: &'a str,
    prefixes: BTreeMap<String, String>,
    names: Vec<String>,
}
impl<'a> Parser<'a> {
    fn token(&mut self) -> R<&'a str> {
        loop {
            self.s = self.s.trim_start();
            if self.s.starts_with('#') {
                self.s = self.s.split_once('\n').map_or("", |x| x.1)
            } else {
                break;
            }
        }
        let input = self.s;
        let Some(c) = input.chars().next() else {
            return Ok("");
        };
        let n = match c {
            '<' => input.find('>').ok_or(INVALID)? + 1,
            '"' | '\'' => {
                let mut escape = false;
                let mut end = None;
                for (i, ch) in input.char_indices().skip(1) {
                    if !escape && ch == c {
                        end = Some(i + 1);
                        break;
                    }
                    escape = !escape && ch == '\\';
                }
                end.ok_or(INVALID)?
            }
            '^' if input.starts_with("^^") => 2,
            ';' | '.' | ',' | '{' | '}' | '(' | ')' => 1,
            _ => input
                .find(|x: char| x.is_whitespace() || "<>{}();,.#^\"'".contains(x))
                .unwrap_or(input.len()),
        };
        if n == 0 {
            return Err(INVALID.into());
        }
        self.s = &input[n..];
        Ok(&input[..n])
    }
    fn eat(&mut self, key: &str) -> R<bool> {
        let saved = self.s;
        if self.token()?.eq_ignore_ascii_case(key) {
            Ok(true)
        } else {
            self.s = saved;
            Ok(false)
        }
    }
    fn expect(&mut self, key: &str) -> R<()> {
        if self.eat(key)? {
            Ok(())
        } else {
            Err(UNSUPPORTED.into())
        }
    }
    fn headers(&mut self) -> R<()> {
        loop {
            let turtle = self.eat("@prefix")?;
            if !turtle && !self.eat("prefix")? {
                break;
            }
            let name = self.token()?.strip_suffix(':').ok_or(INVALID)?;
            let iri = self.token()?;
            let url = iri
                .strip_prefix('<')
                .and_then(|s| s.strip_suffix('>'))
                .ok_or(INVALID)?;
            limited(url.len(), 2048)?;
            self.prefixes.insert(name.into(), url.into());
            if turtle {
                self.expect(".")?
            }
        }
        Ok(())
    }
    fn iri(&self, w: &str) -> R<Rc<str>> {
        if let Some(uri) = w.strip_prefix('<').and_then(|s| s.strip_suffix('>')) {
            if !uri.contains(':') {
                return Err(UNSUPPORTED.into());
            }
            return Ok(uri.into());
        }
        let (prefix, name) = w.split_once(':').ok_or(UNSUPPORTED)?;
        let ns = self
            .prefixes
            .get(prefix)
            .ok_or("ValueError: undefined RDF prefix")?;
        limited(ns.len() + name.len(), 4096)?;
        Ok(format!("{ns}{name}").into())
    }
    fn variable(&mut self, word: &str) -> R<usize> {
        let name = word.strip_prefix('?').ok_or(UNSUPPORTED)?;
        if name.is_empty() || !name.chars().all(|c| c == '_' || c.is_alphanumeric()) {
            return Err(INVALID.into());
        }
        if let Some(i) = self.names.iter().position(|s| s == name) {
            return Ok(i);
        }
        limited(self.names.len() + 1, 32)?;
        self.names.push(name.into());
        Ok(self.names.len() - 1)
    }
    fn slot(&mut self, query: bool, pos: usize) -> R<Slot> {
        let w = self.token()?;
        if query && w.starts_with('?') {
            return self.variable(w).map(Slot::Var);
        }
        Ok(Slot::Constant(if pos == 1 && w == "a" {
            Term::Iri(TYPE.into())
        } else if pos == 2 && w.starts_with(['"', '\'']) {
            let mut value = String::new();
            let mut chars = w[1..w.len() - 1].chars();
            while let Some(ch) = chars.next() {
                value.push(if ch == '\\' {
                    match chars.next().ok_or(INVALID)? {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        c @ ('\\' | '"' | '\'') => c,
                        _ => return Err(UNSUPPORTED.into()),
                    }
                } else {
                    ch
                })
            }
            let mut lang = None;
            let mut ty = None;
            if self.eat("^^")? {
                let token = self.token()?;
                ty = Some(self.iri(token)?);
            } else if self.s.starts_with('@') {
                lang = Some(self.token()?[1..].to_ascii_lowercase().into())
            }
            Term::Literal(value.into(), lang, ty)
        } else {
            Term::Iri(self.iri(w)?)
        }))
    }
    fn patterns(&mut self, query: bool, out: &mut Vec<Pattern>) -> R<()> {
        let s = self.slot(query, 0)?;
        loop {
            let p = self.slot(query, 1)?;
            loop {
                limited(out.len() + 1, if query { 64 } else { LIMIT })?;
                out.push([s.clone(), p.clone(), self.slot(query, 2)?]);
                if !self.eat(",")? {
                    break;
                }
            }
            if !self.eat(";")? {
                break;
            }
            if self.eat(".")? {
                return Ok(());
            }
        }
        if !self.eat(".")? && !(query && self.s.trim_start().starts_with('}')) {
            return Err(INVALID.into());
        }
        Ok(())
    }
}
impl Store {
    fn parse(&mut self, src: &str, mut tick: impl FnMut() -> R<()>) -> R<()> {
        limited(src.len(), 256 * 1024)?;
        let mut p = Parser {
            s: src,
            prefixes: self.prefixes.clone(),
            names: vec![],
        };
        p.headers()?;
        let mut rows = vec![];
        while !p.eat("")? {
            tick()?;
            p.patterns(false, &mut rows)?
        }
        let mut unique = self.triples.iter().cloned().collect::<BTreeSet<_>>();
        let mut added = vec![];
        for [a, b, c] in rows {
            let [Slot::Constant(x), Slot::Constant(y), Slot::Constant(z)] = [a, b, c] else {
                return Err(INVALID.into());
            };
            let triple = [x, y, z];
            if unique.insert(triple.clone()) {
                added.push(triple)
            }
            limited(unique.len(), LIMIT)?;
        }
        self.prefixes = p.prefixes;
        self.triples.extend(added);
        Ok(())
    }
    fn select(&self, query: &str, mut tick: impl FnMut() -> R<()>) -> R<Vec<Vec<Term>>> {
        limited(query.len(), 65536)?;
        let mut p = Parser {
            s: query,
            prefixes: self.prefixes.clone(),
            names: vec![],
        };
        p.headers()?;
        p.expect("select")?;
        let distinct = p.eat("distinct")?;
        let mut select = vec![];
        while !p.eat("where")? {
            let w = p.token()?;
            select.push(p.variable(w)?);
            limited(select.len(), 32)?
        }
        if select.is_empty() {
            return Err(INVALID.into());
        }
        p.expect("{")?;
        let mut patterns = vec![];
        let mut filters = vec![];
        while !p.eat("}")? {
            if p.eat("filter")? {
                for t in ["(", "contains", "(", "str", "("] {
                    p.expect(t)?
                }
                let var = p.token()?;
                let i = p.variable(var)?;
                p.expect(")")?;
                p.expect(",")?;
                let Slot::Constant(Term::Literal(pattern, None, None)) = p.slot(false, 2)? else {
                    return Err(UNSUPPORTED.into());
                };
                p.expect(")")?;
                p.expect(")")?;
                p.eat(".")?;
                filters.push((i, pattern));
                limited(filters.len(), 32)?;
            } else {
                p.patterns(true, &mut patterns)?
            }
        }
        p.expect("")?;
        let mut rows = vec![vec![None; p.names.len()]];
        for pattern in patterns {
            let mut next = vec![];
            for binding in rows {
                'triple: for (j, triple) in self.triples.iter().enumerate() {
                    if j % 64 == 0 {
                        tick()?
                    }
                    for (i, slot) in pattern.iter().enumerate() {
                        match slot {
                            Slot::Constant(t) if *t != triple[i] => continue 'triple,
                            Slot::Var(k)
                                if binding[*k].is_some_and(|v| v != &triple[i])
                                    || (0..i).any(|l| {
                                        matches!(pattern[l],Slot::Var(b)if b==*k)
                                            && triple[l] != triple[i]
                                    }) =>
                            {
                                continue 'triple;
                            }
                            _ => {}
                        }
                    }
                    limited(next.len() + 1, LIMIT)?;
                    let mut b = binding.clone();
                    for (i, slot) in pattern.iter().enumerate() {
                        if let Slot::Var(k) = slot {
                            b[*k] = Some(&triple[i])
                        }
                    }
                    next.push(b);
                }
            }
            rows = next;
        }
        let mut out = vec![];
        let mut seen = BTreeSet::new();
        for row in rows {
            tick()?;
            if filters
                .iter()
                .any(|(i, need)| !row[*i].is_some_and(|t| t.value().contains(need.as_ref())))
            {
                continue;
            }
            let vals = select
                .iter()
                .map(|&i| row[i].cloned().ok_or(UNSUPPORTED))
                .collect::<Result<Vec<_>, _>>()?;
            if !distinct || seen.insert(vals.clone()) {
                out.push(vals)
            }
            limited(out.len() * select.len(), ITEMS)?;
        }
        Ok(out)
    }
}
impl Vm<'_> {
    pub fn graph_call(&mut self, name: &str, a: Vec<V>, kw: Kw) -> R<V> {
        match (name, a.as_slice()) {
            ("rdflib.Graph", []) if kw.is_empty() => self.alloc(Graph(Default::default())),
            _ => Err(UNSUPPORTED.into()),
        }
    }
    pub fn graph_method(&mut self, i: usize, n: &str, a: Vec<V>, kw: Kw) -> R<V> {
        let interrupted = self.cancelled;
        let tick = || {
            if interrupted() {
                Err("KeyboardInterrupt".into())
            } else {
                Ok(())
            }
        };
        if n == "parse"
            && a.len() == 1
            && kw.len() == 1
            && matches!(kw.get("format"),Some(S(v))if matches!(&**v,"turtle"|"ttl"))
        {
            let path = self.fs.path(a[0].filename()?)?;
            let len = self.fs.read(&path)?.len();
            self.charge(len * 8)?;
            let src =
                core::str::from_utf8(self.fs.read(&path)?).map_err(|_| "UnicodeDecodeError")?;
            let Graph(g) = &mut self.arena[i] else {
                return Err(INVALID.into());
            };
            g.parse(src, tick)?;
            return Ok(Obj(i));
        }
        if n == "query" && a.len() == 1 && kw.is_empty() {
            let Graph(g) = &self.arena[i] else {
                return Err(INVALID.into());
            };
            let rows = g.select(a[0].string()?, tick)?;
            let mut result = vec![];
            for row in rows {
                let mut v = vec![];
                for term in row {
                    v.push(self.alloc(TermValue(Box::new(term)))?)
                }
                result.push(self.alloc(Object::Seq('(', v))?);
            }
            return self.list(result);
        }
        Err(UNSUPPORTED.into())
    }
}
