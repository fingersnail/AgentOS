//! Conversion is bounded separately from the JSON wire request. Preserve key
//! order when serializing records and reject recursive containers.
use super::*;
use crate::builtins::arg;
use Object::*;
use V::*;
pub fn csv_rows(text: &str, sep: char) -> R<Vec<Vec<String>>> {
    let mut rows = vec![];
    let mut row = vec![];
    let mut field = String::new();
    let mut quoted = false;
    let mut it = text.trim_start_matches('\u{feff}').chars().peekable();
    let mut count = 0;
    while let Some(c) = it.next() {
        if quoted {
            if c == '"' {
                if it.peek() == Some(&'"') {
                    it.next();
                    field.push('"')
                } else {
                    quoted = false
                }
            } else {
                field.push(c)
            }
        } else if c == '"' && field.is_empty() {
            quoted = true
        } else if c == sep || c == '\n' || c == '\r' {
            count += 1;
            limited(count, ITEMS)?;
            row.push(core::mem::take(&mut field));
            if c != sep {
                if c == '\r' && it.peek() == Some(&'\n') {
                    it.next();
                }
                rows.push(core::mem::take(&mut row))
            }
        } else {
            field.push(c)
        }
    }
    if quoted {
        return Err("ValueError: unterminated CSV field".into());
    }
    if !row.is_empty() || !field.is_empty() {
        row.push(field);
        rows.push(row)
    }
    Ok(rows)
}
fn quoted(s: &str, ascii: bool) -> R<String> {
    let mut r = serde_json::to_string(s).map_err(|_| "ValueError: invalid string")?;
    if ascii && (!r.is_ascii() || r.contains('\x7f')) {
        let mut buf = String::new();
        for c in r.encode_utf16() {
            if c >= 127 {
                buf += &format!("\\u{c:04x}")
            } else {
                buf.push(c as u8 as char)
            }
        }
        r = buf
    }
    limited(r.len(), MAX)?;
    Ok(r)
}
impl Vm<'_> {
    fn dump_json(&self, v: &V, kw: &Kw, depth: usize, s: &mut String) -> R<()> {
        limited(depth, 32)?;
        limited(s.len(), MAX)?;
        let ascii = kw.get("ensure_ascii").is_none_or(|v| self.truth(v));
        match v {
            Nil => s.push_str("null"),
            B(x) => s.push_str(if *x { "true" } else { "false" }),
            S(x) => s.push_str(&quoted(x, ascii)?),
            I(_) | F(_) => s.push_str(&self.show(v, false)?),
            Obj(i) => {
                let indent = kw
                    .get("indent")
                    .filter(|v| **v != Nil)
                    .map(V::int)
                    .transpose()?
                    .map(|v| v.max(0) as usize);
                limited(indent.unwrap_or(0), 64)?;
                let (comma, colon) = if let Some(seps) = kw.get("separators") {
                    let Seq('(' | '[', values) = &self.arena[seps.id()?] else {
                        return Err("TypeError: separators".into());
                    };
                    let [comma, colon] = values.as_slice() else {
                        return Err("ValueError: separators".into());
                    };
                    (comma.string()?, colon.string()?)
                } else {
                    (if indent.is_some() { "," } else { ", " }, ": ")
                };
                let (l, r, mut values) = match &self.arena[*i] {
                    Seq('[' | '(', a) => {
                        ('[', ']', a.iter().map(|v| (None, v)).collect::<Vec<_>>())
                    }
                    Map(a) => ('{', '}', a.iter().map(|(k, v)| (Some(k), v)).collect()),
                    _ => return Err("TypeError: object is not JSON serializable".into()),
                };
                if kw.get("sort_keys").is_some_and(|v| self.truth(v)) {
                    values.sort_by_key(|(k, _)| {
                        k.and_then(|x| x.string().ok()).unwrap_or("").to_string()
                    })
                }
                s.push(l);
                for (j, (k, val)) in values.iter().enumerate() {
                    if j != 0 {
                        s.push_str(comma)
                    }
                    if let Some(n) = indent {
                        s.push('\n');
                        s.push_str(&" ".repeat(n * (depth + 1)))
                    }
                    if let Some(key) = k {
                        s.push_str(&quoted(&self.show(key, false)?, ascii)?);
                        s.push_str(colon)
                    }
                    self.dump_json(val, kw, depth + 1, s)?;
                }
                if !values.is_empty()
                    && let Some(n) = indent
                {
                    s.push('\n');
                    s.push_str(&" ".repeat(n * depth))
                }
                s.push(r)
            }
            _ => match kw.get("default") {
                Some(Builtin(n)) if n == "float" => s.push_str(&self.show(&F(v.num()?), false)?),
                Some(Builtin(n)) if n == "str" => {
                    s.push_str(&quoted(&self.show(v, false)?, ascii)?)
                }
                _ => return Err("TypeError: not JSON serializable".into()),
            },
        }
        limited(s.len(), MAX)
    }
    pub fn csv_row(&mut self, file: V, sep: char, row: &V) -> R<V> {
        let mut out = String::new();
        let items = self.items(row)?;
        for (i, v) in items.iter().enumerate() {
            if i != 0 {
                out.push(sep)
            }
            let s = if *v == Nil {
                String::new()
            } else {
                self.show(v, false)?
            };
            if s.contains([sep, '"', '\r', '\n']) || s.is_empty() && items.len() == 1 {
                out.push('"');
                out += &s.replace('"', "\"\"");
                out.push('"')
            } else {
                out += &s
            }
            limited(out.len(), MAX)?
        }
        out.push_str("\r\n");
        self.method(file, "write", vec![V::text(out)], Kw::new())
    }
    pub fn codec(&mut self, n: &str, a: Vec<V>, kw: Kw) -> R<V> {
        let x = arg(&a, 0)?;
        for key in kw.keys() {
            if !matches!(
                (n, key.as_str()),
                (
                    "json.dump" | "json.dumps",
                    "indent" | "ensure_ascii" | "sort_keys" | "separators" | "default"
                ) | ("csv.writer" | "csv.reader" | "csv.DictReader", "delimiter")
            ) {
                return Err(format!("NotImplementedError: {n} {key}"));
            }
        }
        match n {
            "json.loads" | "json.load" => {
                let value = if n == "json.load" {
                    self.method(x.clone(), "read", vec![], Kw::new())?
                } else {
                    x.clone()
                };
                let b = if let Bytes(b) = &value {
                    &b[..]
                } else {
                    value.string()?.as_bytes()
                };
                limited(b.len(), MAX / 2)?;
                json::loads(self, b)
            }
            "json.dump" | "json.dumps" => {
                if let Some(v) = kw.get("default")
                    && !matches!(v,Builtin(n) if n=="float"||n=="str")
                {
                    return Err("NotImplementedError: JSON fallback callable".into());
                }
                let mut out = String::new();
                self.dump_json(x, &kw, 0, &mut out)?;
                if n == "json.dump" {
                    self.method(arg(&a, 1)?.clone(), "write", vec![V::text(out)], Kw::new())?;
                    Ok(Nil)
                } else {
                    Ok(V::text(out))
                }
            }
            "base64.b64encode" => {
                let Bytes(b) = x else {
                    return Err("TypeError: bytes required".into());
                };
                limited(b.len() * 4 / 3, MAX)?;
                Ok(Bytes(B64.encode(b).into_bytes().into()))
            }
            "base64.b64decode" => {
                let input = if let Bytes(b) = x {
                    &b[..]
                } else {
                    x.string()?.as_bytes()
                };
                Ok(Bytes(
                    B64.decode(input)
                        .map_err(|_| "Error: invalid base64")?
                        .into(),
                ))
            }
            "csv.writer" | "csv.reader" | "csv.DictReader" => {
                let sep = kw
                    .get("delimiter")
                    .map(V::string)
                    .transpose()?
                    .unwrap_or(",");
                if sep.chars().count() != 1 {
                    return Err("TypeError: invalid delimiter".into());
                }
                if n == "csv.writer" {
                    return self.alloc(CsvWriter(x.clone(), sep.chars().next().unwrap()));
                }
                let text = self.method(x.clone(), "read", vec![], Kw::new())?;
                let mut rows = csv_rows(text.string()?, sep.chars().next().unwrap())?.into_iter();
                let header = if n == "csv.DictReader" {
                    Some(rows.next().unwrap_or_default())
                } else {
                    None
                };
                let mut values = vec![];
                for row in rows {
                    if let Some(head) = &header {
                        if head.len() != row.len() {
                            return Err("ValueError: CSV columns".into());
                        }
                        values.push(
                            self.alloc(Map(head
                                .iter()
                                .zip(row)
                                .map(|(k, v)| (V::text(k), V::text(v)))
                                .collect()))?,
                        )
                    } else {
                        values.push(self.list(row.iter().map(V::text).collect())?)
                    }
                }
                self.list(values)
            }
            _ => Err(format!("NotImplementedError: {n}")),
        }
    }
}
