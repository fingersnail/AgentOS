//! JSON Schema validation over existing Python objects. Only the supported
//! vocabulary is accepted, including in absent and empty branches. As with
//! validate() without a FormatChecker, format is an annotation.
use super::*;
use V::*;
const BAD: &str = "SchemaError: invalid JSON schema";
const FAIL: &str = "ValidationError: JSON value does not match schema";
const NAMES: &[&str] = &[
    "object", "array", "boolean", "integer", "number", "null", "string",
];

struct Check<'a, 'b> {
    vm: &'a Vm<'b>,
    left: usize,
}
impl<'a> Check<'a, '_> {
    fn step(&mut self, depth: usize) -> R<()> {
        if depth > 24 {
            return Err("RecursionError: JSON schema depth".into());
        }
        if !self.vm.interrupted && (self.vm.cancelled)() {
            return Err("KeyboardInterrupt".into());
        }
        self.left = self
            .left
            .checked_sub(1)
            .ok_or("TimeoutError: instruction limit")?;
        Ok(())
    }
    fn map(&self, v: &V) -> Option<&'a [(V, V)]> {
        if let Obj(i) = v
            && let Object::Map(entries) = &self.vm.arena[*i]
        {
            Some(entries)
        } else {
            None
        }
    }
    fn array(&self, v: &V) -> Option<&'a [V]> {
        if let Obj(i) = v
            && let Object::Seq('[', xs) = &self.vm.arena[*i]
        {
            Some(xs)
        } else {
            None
        }
    }
    fn has_type(&self, v: &V, n: &str) -> bool {
        match n {
            "object" => self.map(v).is_some(),
            "array" => self.array(v).is_some(),
            "boolean" => matches!(v, B(_)),
            "string" => matches!(v, S(_)),
            "integer" => matches!(v, I(_)) || matches!(v,F(x) if x.is_finite() && x%1.0==0.0),
            "number" => matches!(v, I(_) | F(_)),
            "null" => matches!(v, Nil),
            _ => false,
        }
    }
    fn schema(&mut self, rule: &V, depth: usize) -> R<()> {
        self.step(depth)?;
        if matches!(rule, B(_)) {
            return Ok(());
        }
        let fields = self.map(rule).ok_or(BAD)?;
        for (k, v) in fields {
            self.step(depth)?;
            match k.string().map_err(|_| BAD)? {
                "type" => {
                    let names = self.array(v).unwrap_or(core::slice::from_ref(v));
                    let mut seen = BTreeSet::new();
                    if names.is_empty()
                        || !names.iter().all(|x| {
                            x.string()
                                .is_ok_and(|n| NAMES.contains(&n) && seen.insert(n))
                        })
                    {
                        return Err(BAD.into());
                    }
                }
                "properties" => {
                    for (key, child) in self.map(v).ok_or(BAD)? {
                        key.string().map_err(|_| BAD)?;
                        self.schema(child, depth + 1)?;
                    }
                }
                "items" | "additionalProperties" => self.schema(v, depth + 1)?,
                "required" => {
                    let mut seen = BTreeSet::new();
                    for item in self.array(v).ok_or(BAD)? {
                        self.step(depth)?;
                        if !seen.insert(item.string().map_err(|_| BAD)?) {
                            return Err(BAD.into());
                        }
                    }
                }
                "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" => {
                    if !matches!(v, I(_) | F(_)) {
                        return Err(BAD.into());
                    }
                }
                "minLength" | "maxLength" | "minItems" | "maxItems" | "minProperties"
                | "maxProperties" => {
                    if !matches!(v,I(n) if *n>=0) {
                        return Err(BAD.into());
                    }
                }
                "enum" => {
                    if self.array(v).is_none_or(|a| a.is_empty()) {
                        return Err(BAD.into());
                    }
                }
                "const" | "default" | "examples" => {}
                "title" | "description" | "$schema" | "$id" | "$comment" | "format" => {
                    v.string().map_err(|_| BAD)?;
                }
                _ => return Err("NotImplementedError: unsupported JSON schema keyword".into()),
            }
        }
        Ok(())
    }
    // JSON booleans are distinct from numbers even inside containers.
    fn same(&mut self, x: &V, y: &V, depth: usize) -> R<bool> {
        self.step(depth)?;
        if let (Some(a), Some(b)) = (self.array(x), self.array(y)) {
            if a.len() != b.len() {
                return Ok(false);
            }
            for (l, r) in a.iter().zip(b) {
                if !self.same(l, r, depth + 1)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        if let (Some(a), Some(b)) = (self.map(x), self.map(y)) {
            if a.len() != b.len() {
                return Ok(false);
            }
            let mut indexed = BTreeMap::new();
            for (k, v) in a {
                indexed.insert(k.string()?, v);
            }
            for (k, v) in b {
                let Some(value) = indexed.get(k.string()?) else {
                    return Ok(false);
                };
                if !self.same(value, v, depth + 1)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        if matches!(x, B(_)) || matches!(y, B(_)) {
            return Ok(x == y);
        }
        self.vm.equal(x, y, 0)
    }
    fn check(&mut self, x: &V, rule: &V, depth: usize) -> R<()> {
        self.step(depth)?;
        if let B(allow) = rule {
            return if *allow { Ok(()) } else { Err(FAIL.into()) };
        }
        let fields = self.map(rule).ok_or(BAD)?;
        let mut extra = None;
        let mut properties = None;
        let mut required = None;
        for (k, v) in fields {
            self.step(depth)?;
            let keyword = k.string()?;
            let ok = match keyword {
                "type" => self
                    .array(v)
                    .unwrap_or(core::slice::from_ref(v))
                    .iter()
                    .any(|n| n.string().is_ok_and(|name| self.has_type(x, name))),
                "const" => self.same(x, v, depth)?,
                "enum" => {
                    let mut matched = false;
                    for item in self.array(v).ok_or(BAD)? {
                        if self.same(x, item, depth)? {
                            matched = true;
                            break;
                        }
                    }
                    matched
                }
                "properties" => {
                    properties = self.map(v);
                    true
                }
                "additionalProperties" => {
                    extra = Some(v);
                    true
                }
                "required" => {
                    required = self.array(v);
                    true
                }
                "items" => {
                    if let Some(xs) = self.array(x) {
                        for item in xs {
                            self.check(item, v, depth + 1)?
                        }
                    }
                    true
                }
                "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum"
                    if matches!(x, I(_) | F(_)) =>
                {
                    let cmp = builtins::cmp(x, v)?;
                    match keyword {
                        "minimum" => !cmp.is_lt(),
                        "maximum" => !cmp.is_gt(),
                        "exclusiveMinimum" => cmp.is_gt(),
                        _ => cmp.is_lt(),
                    }
                }
                "minLength" | "maxLength" | "minItems" | "maxItems" | "minProperties"
                | "maxProperties" => {
                    let len = match keyword {
                        "minLength" | "maxLength" => x.string().ok().map(|s| s.chars().count()),
                        "minItems" | "maxItems" => self.array(x).map(<[_]>::len),
                        _ => self.map(x).map(<[_]>::len),
                    };
                    let bound = v.int()? as usize;
                    len.is_none_or(|n| {
                        if keyword.starts_with("min") {
                            n >= bound
                        } else {
                            n <= bound
                        }
                    })
                }
                _ => true,
            };
            if !ok {
                return Err(FAIL.into());
            }
        }
        if let Some(entries) = self.map(x) {
            let mut needed = BTreeSet::new();
            for name in required.unwrap_or_default() {
                self.step(depth)?;
                needed.insert(name.string()?);
            }
            let mut rules = BTreeMap::new();
            for (name, child) in properties.unwrap_or_default() {
                self.step(depth)?;
                rules.insert(name.string()?, child);
            }
            for (k, val) in entries {
                self.step(depth)?;
                let name = k.string().map_err(|_| FAIL)?;
                needed.remove(name);
                if let Some(child) = rules.get(name).copied().or(extra) {
                    self.check(val, child, depth + 1)?
                }
            }
            if !needed.is_empty() {
                return Err(FAIL.into());
            }
        }
        Ok(())
    }
}

impl Vm<'_> {
    pub(super) fn validate_json(&mut self, n: &str, a: Vec<V>, mut kw: Kw) -> R<V> {
        if n != "jsonschema.validate" {
            return Err("NotImplementedError: JSON schema API".into());
        }
        let mut args = a.into_iter();
        let instance = args
            .next()
            .or_else(|| kw.remove("instance"))
            .ok_or("TypeError: missing instance")?;
        let schema = args
            .next()
            .or_else(|| kw.remove("schema"))
            .ok_or("TypeError: missing schema")?;
        if args.next().is_some() || !kw.is_empty() {
            return Err("TypeError: validate(instance, schema)".into());
        }
        let mut check = Check {
            vm: self,
            left: self.left,
        };
        let result = check
            .schema(&schema, 0)
            .and_then(|()| check.check(&instance, &schema, 0));
        self.left = check.left;
        if matches!(&result,Err(s) if s.kind()=="KeyboardInterrupt") {
            return Err(self.interrupt());
        }
        result?;
        Ok(Nil)
    }
}
