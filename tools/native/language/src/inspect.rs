//! Signature rendering is driven by the same parser and defaults as calls.
//! Never execute an annotation during introspection.
use super::*;
use Object::Function;
use V::*;
use syntax::{E, Ex};

fn render(expr: &Ex, out: &mut String, depth: usize) -> R<()> {
    limited(depth, 40)?;
    match &**expr {
        E::Atom(n) => out.push_str(n),
        E::Dot(x, n) => {
            render(x, out, depth + 1)?;
            out.push('.');
            out.push_str(n)
        }
        E::Index(x, sub) => {
            render(x, out, depth + 1)?;
            out.push('[');
            render(sub, out, depth + 1)?;
            out.push(']');
        }
        E::Collect(kind @ ('[' | '('), args) => {
            if *kind == '[' {
                out.push('[')
            }
            for (i, arg) in args.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ")
                }
                render(arg, out, depth + 1)?;
            }
            if *kind == '[' {
                out.push(']')
            }
        }
        E::Binary(op, l, r) if op == "|" => {
            render(l, out, depth + 1)?;
            out.push_str(" | ");
            render(r, out, depth + 1)?;
        }
        _ => return Err("NotImplementedError: signature annotation".into()),
    }
    limited(out.len(), 65536)
}

impl Vm<'_> {
    fn annotation(&self, expr: &Ex, deferred: bool) -> R<String> {
        let mut text = String::new();
        if let E::Text(s) = &**expr {
            text = self.show(&V::text(s), true)?
        } else {
            render(expr, &mut text, 0)?
        }
        if deferred {
            self.show(&V::text(text), true)
        } else {
            Ok(text)
        }
    }
    pub fn inspect(&mut self, n: &str, args: &[V], kw: &Kw) -> R<V> {
        let [v] = args else {
            return Err("TypeError: one argument required".into());
        };
        if !kw.is_empty() {
            return Err("NotImplementedError: inspect options".into());
        }
        let id = match v {
            Bound(_, f) if n != "inspect.isfunction" => Some(*f),
            _ => v.id().ok(),
        };
        let Some(Function(f)) = id.map(|i| &self.arena[i]) else {
            return match n {
                "inspect.isfunction" | "inspect.iscoroutinefunction" => Ok(B(false)),
                _ => Err("TypeError: expected Python function".into()),
            };
        };
        match n {
            "inspect.isfunction" => return Ok(B(true)),
            "inspect.iscoroutinefunction" => return Ok(B(f.async_)),
            "inspect.getsource" => {
                let (src, span) = f
                    .decl
                    .source
                    .clone()
                    .ok_or("OSError: could not get source code")?;
                self.charge(span.len())?;
                return Ok(V::text(&src[span]));
            }
            "inspect.signature" => {}
            _ => return Err(format!("NotImplementedError: {n}").into()),
        }
        let mut s = String::from("(");
        let decl = &f.decl;
        for (i, (name, default)) in f
            .args
            .iter()
            .skip(usize::from(matches!(v, Bound(..))))
            .enumerate()
        {
            if i > 0 {
                s.push_str(", ")
            }
            s.push_str(name);
            let annotated = decl.types.get(name);
            if let Some(expr) = annotated {
                s.push_str(": ");
                s += &self.annotation(expr, decl.deferred)?;
            }
            if let Some(value) = default {
                s += if annotated.is_some() { " = " } else { "=" };
                s += &self.show(value, true)?;
            }
            limited(s.len(), MAX)?;
        }
        s.push(')');
        if let Some(expr) = decl.types.get("return") {
            s.push_str(" -> ");
            s += &self.annotation(expr, decl.deferred)?;
        }
        self.charge(s.len())?;
        self.alloc(Object::Signature(s))
    }
}
