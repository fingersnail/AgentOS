//! UTF-8 pattern operations. Backtracking, compiled size and output counts
//! are bounded separately. Unsupported flags are explicit errors.
use super::*;
use crate::builtins::arg;
use Object::{Groups, Pattern, Seq};
use V::*;
use fancy_regex::{Regex, RegexBuilder};

impl Vm<'_> {
    pub fn re_call(&mut self, n: &str, a: Vec<V>, mut kw: Kw) -> R<V> {
        let cmd = n.strip_prefix("re.").ok_or("AttributeError: re")?;
        let count = if cmd == "compile" { 1 } else { 2 };
        let pat = arg(&a, 0)?;
        let f = kw.remove("flags");
        if !kw.is_empty() || a.len() > count + 1 || a.len() > count && f.is_some() {
            return Err("TypeError: regex arguments".into());
        }
        let flags = a
            .get(count)
            .or(f.as_ref())
            .map(V::int)
            .transpose()?
            .unwrap_or(0);
        if flags & !(2 | 8 | 16 | 32 | 64) != 0 {
            return Err("NotImplementedError: re flags".into());
        }
        let regex = if let Obj(i) = pat
            && let Pattern(p) = &self.arena[*i]
        {
            if flags != 0 {
                return Err("ValueError: flags with compiled regex".into());
            }
            p.clone()
        } else {
            let expr = pat.string()?;
            limited(expr.len(), 4096)?;
            let mut source = String::new();
            for (mask, mode) in [(2, "(?i)"), (8, "(?m)"), (16, "(?s)"), (64, "(?x)")] {
                if mask & flags != 0 {
                    source.push_str(mode)
                }
            }
            source.push_str(expr);
            if let Some(p) = self.patterns.get(&source) {
                p.clone()
            } else {
                self.charge(256 * 1024)?;
                let r = RegexBuilder::new(&source)
                    .backtrack_limit(200000)
                    .delegate_size_limit(MAX)
                    .delegate_dfa_size_limit(MAX / 4)
                    .build()
                    .map_err(|_| "error: invalid or unsupported regular expression")?;
                limited(r.captures_len(), 128)?;
                let r = Rc::new(r);
                // Bound retained compiled automata per interpreter and include flags in the key.
                if self.patterns.len() == 8 {
                    self.patterns.pop_first();
                }
                self.patterns.insert(source, r.clone());
                r
            }
        };
        if cmd == "compile" {
            return self.alloc(Pattern(regex));
        }
        self.matches(&regex, cmd, arg(&a, 1)?.string()?)
    }
    pub fn matches(&mut self, r: &Regex, cmd: &str, s: &str) -> R<V> {
        if !matches!(cmd, "search" | "match" | "fullmatch" | "findall") {
            return Err(format!("NotImplementedError: re.{cmd}").into());
        }
        let mut out = Vec::new();
        for group in r.captures_iter(s) {
            self.tick()?;
            let group = group.map_err(|_| "RuntimeError: regex matching limit")?;
            let whole = group.get(0).ok_or("RuntimeError: regex capture")?;
            if cmd == "match" && whole.start() != 0 {
                return Ok(Nil);
            }
            if cmd == "fullmatch" && (whole.start() != 0 || whole.end() != s.len()) {
                return Err("NotImplementedError: partial match in fullmatch".into());
            }
            let mut vals = vec![];
            let skip = usize::from(cmd == "findall" && r.captures_len() > 1);
            for i in skip..r.captures_len() {
                let v = if let Some(m) = group.get(i) {
                    self.charge(m.as_str().len() + 64)?;
                    V::text(m.as_str())
                } else if cmd == "findall" {
                    V::text("")
                } else {
                    Nil
                };
                vals.push(v)
            }
            if cmd != "findall" {
                return self.alloc(Groups(vals));
            }
            limited(out.len() + 1, ITEMS)?;
            out.push(if vals.len() == 1 {
                vals.remove(0)
            } else {
                self.alloc(Seq('(', vals))?
            })
        }
        if cmd == "findall" {
            self.list(out)
        } else {
            Ok(Nil)
        }
    }
}
