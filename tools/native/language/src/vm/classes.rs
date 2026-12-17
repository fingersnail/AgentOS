//! A class suite executes in its own namespace. Methods close over the
//! enclosing function or module, and bind an instance only on attribute read.
use super::*;

impl Vm<'_> {
    pub(super) fn class_body(&mut self, name: &str, body: &Block) -> R<()> {
        self.charge(256 + name.len())?;
        let caller = self.at;
        let index = self.scopes.len();
        self.scopes.push(Scope {
            parent: Some(self.lexical_parent()),
            class: true,
            ..Scope::default()
        });
        self.at = index;
        let res = self.run(body);
        self.at = caller;
        if !matches!(res?, Next) {
            return Err("SyntaxError: invalid class control flow".into());
        }
        self.charge(self.scopes[index].vars.len() * 128)?;
        let v = self.alloc(Class(name.into(), index))?;
        self.define(name, v);
        Ok(())
    }

    pub(super) fn lexical_parent(&self) -> usize {
        let scope = &self.scopes[self.at];
        if scope.class {
            scope.parent.unwrap()
        } else {
            self.at
        }
    }

    pub(super) fn instance(&mut self, class: usize, args: Vec<V>, kw: Kw) -> R<V> {
        let value = self.alloc(Instance(class, Kw::new()))?;
        if let Some(f) = self.special(&value, "__init__") {
            if self.call(f, args, kw)? != Nil {
                return Err("TypeError: __init__ must return None".into());
            }
        } else if !args.is_empty() || !kw.is_empty() {
            return Err("TypeError: class takes no arguments".into());
        }
        Ok(value)
    }

    fn member(&self, class: usize, name: &str) -> Option<V> {
        let Class(label, scope) = &self.arena[class] else {
            return None;
        };
        if name == "__name__" {
            return Some(V::text(label));
        }
        self.scopes[*scope].vars.get(name).cloned()
    }

    pub(crate) fn special(&self, v: &V, name: &str) -> Option<V> {
        let Obj(id) = v else { return None };
        let Instance(class, _) = &self.arena[*id] else {
            return None;
        };
        let item = self.member(*class, name)?;
        if let Obj(f) = item
            && matches!(self.arena[f], Function(_))
        {
            return Some(Bound(*id, f));
        }
        Some(item)
    }

    pub(crate) fn class_attr(&self, id: usize, name: &str) -> R<V> {
        match &self.arena[id] {
            Class(..) => self.member(id, name),
            Instance(class, _) if name == "__class__" => Some(Obj(*class)),
            Instance(_, bindings) => bindings
                .get(name)
                .cloned()
                .or_else(|| self.special(&Obj(id), name)),
            _ => None,
        }
        .ok_or_else(|| format!("AttributeError: {name}").into())
    }

    pub(super) fn assign_attr(&mut self, id: usize, name: &str, value: V) -> R<()> {
        if matches!(name, "__class__" | "__dict__" | "__name__") {
            return Err("NotImplementedError: class metadata assignment".into());
        }
        let fresh = match &self.arena[id] {
            Class(_, scope) => !self.scopes[*scope].vars.contains_key(name),
            Instance(_, vars) => !vars.contains_key(name),
            _ => return Err("AttributeError: object is read only".into()),
        };
        if fresh {
            self.charge(128 + name.len())?;
        }
        let attrs = match &mut self.arena[id] {
            Class(_, scope) => &mut self.scopes[*scope].vars,
            Instance(_, vars) => vars,
            _ => unreachable!(),
        };
        attrs.insert(name.into(), value);
        Ok(())
    }

    pub(crate) fn str_value(&mut self, v: &V, repr: bool) -> R<String> {
        if let Some(f) = (!repr)
            .then(|| self.special(v, "__str__"))
            .flatten()
            .or_else(|| self.special(v, "__repr__"))
        {
            return Ok(self.call(f, vec![], Kw::new())?.string()?.to_string());
        }
        self.show(v, repr)
    }
}
