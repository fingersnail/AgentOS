//! Flat Parquet. Compact Thrift metadata, V1 data pages, optional definition
//! levels, plain and dictionary values, raw Snappy blocks. Lengths from the
//! wire are validated before allocation. Unsupported physical types fail.
use super::*;
use crate::builtins::arg;
use crate::data::Frame;
use V::*;
const BAD: &str = "ValueError: invalid Parquet";
const UNSUPPORTED: &str = "NotImplementedError: unsupported Parquet feature";
type Fields = Vec<(u16, Field)>;
enum Field {
    N(i64),
    Blob(Vec<u8>),
    List(Vec<Field>),
    Struct(Fields),
    Other,
}
impl Field {
    fn get(&self, id: u16) -> R<&Self> {
        if let Self::Struct(f) = self {
            if let Some((_, v)) = f.iter().find(|(i, _)| *i == id) {
                return Ok(v);
            }
        }
        Err(BAD.into())
    }
    fn num(&self, id: u16) -> R<usize> {
        if let Self::N(n) = self.get(id)? {
            usize::try_from(*n).map_err(|_| BAD.into())
        } else {
            Err(BAD.into())
        }
    }
    fn list(&self, id: u16) -> R<&[Field]> {
        if let Self::List(v) = self.get(id)? {
            Ok(v)
        } else {
            Err(BAD.into())
        }
    }
    fn text(&self) -> R<&str> {
        if let Self::Blob(v) = self {
            core::str::from_utf8(v).map_err(|_| BAD.into())
        } else {
            Err(BAD.into())
        }
    }
}
struct Input<'a> {
    s: &'a [u8],
    fuel: usize,
}
impl<'a> Input<'a> {
    fn new(s: &'a [u8]) -> Self {
        Self { s, fuel: ITEMS }
    }
    fn bytes(&mut self, n: usize) -> R<&'a [u8]> {
        let (a, b) = self.s.split_at_checked(n).ok_or(BAD)?;
        self.s = b;
        Ok(a)
    }
    fn byte(&mut self) -> R<u8> {
        Ok(self.bytes(1)?[0])
    }
    fn le(&mut self, n: usize) -> R<usize> {
        if n > 8 {
            return Err(BAD.into());
        }
        let mut v = [0u8; 8];
        v[..n].copy_from_slice(self.bytes(n)?);
        Ok(u64::from_le_bytes(v) as usize)
    }
    fn var(&mut self) -> R<usize> {
        let mut n = 0;
        for shift in (0..64).step_by(7) {
            let b = self.byte()?;
            if shift == 63 && b > 1 {
                return Err(BAD.into());
            }
            n |= ((b & 127) as usize) << shift;
            if b < 128 {
                return Ok(n);
            }
        }
        Err(BAD.into())
    }
    fn signed(&mut self) -> R<i64> {
        let n = self.var()? as u64;
        Ok(((n >> 1) as i64) ^ -((n & 1) as i64))
    }
    fn field(&mut self, k: u8, depth: usize) -> R<Field> {
        limited(depth, 16)?;
        self.fuel = self.fuel.checked_sub(1).ok_or(BAD)?;
        Ok(match k {
            1 | 2 => Field::Other,
            3 => {
                self.byte()?;
                Field::Other
            }
            4..=6 => Field::N(self.signed()?),
            7 => {
                self.bytes(8)?;
                Field::Other
            }
            8 => {
                let n = self.var()?;
                Field::Blob(self.bytes(n)?.to_vec())
            }
            9 | 10 => {
                let h = self.byte()?;
                let n = if h >= 240 {
                    self.var()?
                } else {
                    (h >> 4) as usize
                };
                limited(n, self.fuel)?;
                let mut v = vec![];
                for _ in 0..n {
                    v.push(self.field(h & 15, depth + 1)?)
                }
                Field::List(v)
            }
            12 => {
                let mut v = vec![];
                let mut id = 0u16;
                loop {
                    let b = self.byte()?;
                    if b == 0 {
                        break;
                    }
                    id = if b < 16 {
                        self.signed()?.try_into().map_err(|_| BAD)?
                    } else {
                        id.checked_add((b >> 4) as u16).ok_or(BAD)?
                    };
                    v.push((id, self.field(b & 15, depth + 1)?))
                }
                Field::Struct(v)
            }
            _ => return Err(UNSUPPORTED.into()),
        })
    }
}
fn snappy(input: &[u8], expected: usize) -> R<Vec<u8>> {
    limited(expected, MAX)?;
    let mut r = Input::new(input);
    if r.var()? != expected {
        return Err(BAD.into());
    }
    let mut out = Vec::with_capacity(expected);
    while !r.s.is_empty() {
        let tag = r.byte()? as usize;
        let k = tag & 3;
        let l = tag >> 2;
        if k == 0 {
            let n = if l < 60 { l } else { r.le(l - 59)? } + 1;
            if n > expected - out.len() {
                return Err(BAD.into());
            }
            out.extend_from_slice(r.bytes(n)?)
        } else {
            let (n, d) = if k == 1 {
                (4 + (l & 7), ((tag & 224) << 3) + r.le(1)?)
            } else {
                (l + 1, r.le(if k == 2 { 2 } else { 4 })?)
            };
            if d == 0 || d > out.len() || n > expected - out.len() {
                return Err(BAD.into());
            }
            for _ in 0..n {
                out.push(out[out.len() - d])
            }
        }
    }
    if out.len() != expected {
        return Err(BAD.into());
    }
    Ok(out)
}
fn runs(input: &[u8], width: usize, n: usize) -> R<Vec<usize>> {
    if width > 32 {
        return Err(BAD.into());
    }
    let mut r = Input::new(input);
    let mut v = vec![];
    while v.len() < n {
        let h = r.var()?;
        if h < 2 || h > ITEMS * 2 + 16 {
            return Err(BAD.into());
        }
        if h & 1 == 0 {
            let value = r.le(width.div_ceil(8))?;
            if h / 2 > n - v.len() {
                return Err(BAD.into());
            }
            v.resize(v.len() + h / 2, value)
        } else {
            let count = (h / 2) * 8;
            if count > n - v.len() + 7 {
                return Err(BAD.into());
            }
            let bits = r.bytes(count * width / 8)?;
            for i in 0..count.min(n - v.len()) {
                let mut x = 0;
                for j in 0..width {
                    let bit = i * width + j;
                    x |= (((bits[bit / 8] >> (bit % 8)) & 1) as usize) << j
                }
                v.push(x)
            }
        }
    }
    if !r.s.is_empty() {
        return Err(BAD.into());
    }
    Ok(v)
}
fn plain(buf: &[u8], ty: usize, n: usize) -> R<Vec<V>> {
    limited(n, ITEMS)?;
    let mut r = Input::new(buf);
    let mut out = vec![];
    if ty == 0 {
        if buf.len() != n.div_ceil(8) {
            return Err(BAD.into());
        }
        return Ok((0..n)
            .map(|i| B(buf[i / 8] & (1 << (i % 8)) != 0))
            .collect());
    }
    for _ in 0..n {
        out.push(match ty {
            1 => I(r.le(4)? as i32 as i64),
            2 => I(r.le(8)? as i64),
            5 => F(f64::from_bits(r.le(8)? as u64)),
            6 => {
                let len = r.le(4)?;
                V::text(core::str::from_utf8(r.bytes(len)?).map_err(|_| BAD)?)
            }
            _ => return Err(UNSUPPORTED.into()),
        })
    }
    if !r.s.is_empty() {
        return Err(BAD.into());
    }
    Ok(out)
}
fn column(file: &[u8], meta: &Field, field: &Field, n: usize) -> R<Vec<V>> {
    let ty = field.num(1)?;
    let optional = field.num(3)?;
    if optional > 1
        || meta.num(1)? != ty
        || meta.num(5)? != n
        || meta.list(3)?.len() != 1
        || meta.list(3)?[0].text()? != field.get(4)?.text()?
    {
        return Err(BAD.into());
    }
    let data = meta.num(9)?;
    let start = meta.num(11).unwrap_or(data);
    let mut r = Input::new(
        file.get(start..)
            .and_then(|b| b.get(..meta.num(7).ok()?))
            .ok_or(BAD)?,
    );
    let mut out = vec![];
    let mut dict = vec![];
    let mut total = 0;
    while out.len() < n {
        let h = r.field(12, 0)?;
        let size = h.num(2)?;
        limited(size, MAX)?;
        total += size;
        limited(total, MAX)?;
        let raw = r.bytes(h.num(3)?)?;
        let decoded;
        let bytes = match meta.num(4)? {
            0 if raw.len() == size => raw,
            1 => {
                decoded = snappy(raw, size)?;
                &decoded
            }
            _ => return Err(UNSUPPORTED.into()),
        };
        match h.num(1)? {
            2 => {
                let dh = h.get(7)?;
                if dh.num(2)? != 0 || !dict.is_empty() {
                    return Err(UNSUPPORTED.into());
                }
                dict = plain(bytes, ty, dh.num(1)?)?
            }
            0 => {
                let page = h.get(5)?;
                let count = page.num(1)?;
                if count == 0 || count > n - out.len() {
                    return Err(BAD.into());
                }
                let mut b = Input::new(bytes);
                let levels = if optional == 0 {
                    vec![1; count]
                } else {
                    if page.num(3)? != 3 {
                        return Err(UNSUPPORTED.into());
                    }
                    let len = b.le(4)?;
                    runs(b.bytes(len)?, 1, count)?
                };
                let nonnull = levels.iter().filter(|&&x| x == 1).count();
                let mut values = match page.num(2)? {
                    0 => plain(b.s, ty, nonnull)?,
                    2 | 8 => {
                        let w = b.byte()?;
                        runs(b.s, w as usize, nonnull)?
                            .into_iter()
                            .map(|idx| dict.get(idx).cloned().ok_or_else(|| BAD.into()))
                            .collect::<R<_>>()?
                    }
                    _ => return Err(UNSUPPORTED.into()),
                }
                .into_iter();
                for l in levels {
                    out.push(match l {
                        0 => Nil,
                        1 => values.next().ok_or(BAD)?,
                        _ => return Err(BAD.into()),
                    })
                }
            }
            _ => return Err(UNSUPPORTED.into()),
        }
    }
    Ok(out)
}
/// Field ids and a group's physical name are file metadata, not Arrow types.
/// Keep both representations so empty and all-null columns preserve their types.
#[derive(Clone)]
pub struct Layout {
    pub fields: Schema,
    group: String,
    id: i32,
    ids: Vec<i32>,
}
fn field_id(field: &Field) -> R<i32> {
    match field.get(9) {
        Err(_) => Ok(-1),
        Ok(Field::N(id)) => i32::try_from(*id).map_err(|_| BAD.into()),
        _ => Err(BAD.into()),
    }
}
fn field_type(f: &Field) -> R<usize> {
    let ty = f.num(1)?;
    // Only annotate a byte array as text with the UTF8 converted type or
    // STRING logical type. Don't report a physical integer as a timestamp.
    match ty {
        0 | 1 | 2 | 5 if f.get(6).is_err() && f.get(10).is_err() => Ok(ty),
        6 if (f.get(6).is_ok() || f.get(10).is_ok())
            && (f.get(6).is_err() || f.num(6)? == 0)
            && (f.get(10).is_err() || f.get(10)?.get(1).is_ok()) =>
        {
            Ok(ty)
        }
        _ => Err(UNSUPPORTED.into()),
    }
}
impl Layout {
    fn parse(root: &Field, cols: &[Field]) -> R<Self> {
        let mut fields = vec![];
        let mut ids = vec![];
        for field in cols {
            let name = field.get(4)?.text()?.to_string();
            let optional = field.num(3)?;
            if optional > 1 || field.get(5).is_ok() {
                return Err(UNSUPPORTED.into());
            }
            fields.push((name, field_type(field)?, optional != 0));
            ids.push(field_id(field)?);
        }
        Ok(Self {
            fields,
            group: root.get(4)?.text()?.into(),
            id: field_id(root)?,
            ids,
        })
    }

    pub fn render(&self) -> R<String> {
        use core::fmt::Write;
        // A native resource has no Python object address to expose.
        let mut s = format!("required group field_id={} {} {{\n", self.id, self.group);
        for ((name, ty, nullable), id) in self.fields.iter().zip(&self.ids) {
            let kind = if *nullable { "optional" } else { "required" };
            let (physical, annotation) = match ty {
                0 => ("boolean", ""),
                1 => ("int32", ""),
                2 => ("int64", ""),
                5 => ("double", ""),
                6 => ("binary", " (String)"),
                _ => return Err(UNSUPPORTED.into()),
            };
            writeln!(s, "  {kind} {physical} field_id={id} {name}{annotation};").unwrap();
            limited(s.len(), MAX)?;
        }
        Ok(s + "}\n")
    }
}
pub fn arrow_schema(fields: &Schema) -> R<String> {
    let mut s = String::new();
    for (name, ty, nullable) in fields {
        if !s.is_empty() {
            s.push('\n');
        }
        s += name;
        s += match ty {
            0 => ": bool",
            1 => ": int32",
            2 => ": int64",
            5 => ": double",
            6 => ": string",
            _ => return Err(UNSUPPORTED.into()),
        };
        if !nullable {
            s += " not null";
        }
        limited(s.len(), MAX)?;
    }
    Ok(s)
}
pub fn show_table(f: &Frame, fields: &Schema) -> R<String> {
    let mut out = format!("pyarrow.Table\n{}\n----", arrow_schema(fields)?);
    for (j, name) in f.cols.iter().enumerate() {
        out.push('\n');
        out += name;
        out += ": [[";
        let len = f.rows.len();
        let mut i = 0;
        while i < len {
            if i != 0 {
                out.push(',');
            }
            if len > 11 && i == 5 {
                out += "...";
                i = len - 5;
                continue;
            }
            match f.rows[i].get(j).ok_or(BAD)? {
                Nil => out += "null",
                B(b) => out += if *b { "true" } else { "false" },
                I(v) => out += &v.to_string(),
                F(v) => out += &v.to_string(),
                S(v) => {
                    out.push('"');
                    out += v;
                    out.push('"');
                }
                _ => return Err(UNSUPPORTED.into()),
            }
            i += 1;
            limited(out.len(), MAX)?;
        }
        out += "]]";
        limited(out.len(), MAX)?;
    }
    Ok(out)
}
pub(crate) fn read(file: &[u8]) -> R<(Frame, Layout)> {
    if file.len() < 12 || !file.starts_with(b"PAR1") || !file.ends_with(b"PAR1") {
        return Err(BAD.into());
    }
    let end = file.len() - 8;
    let len = Input::new(&file[end..]).le(4)?;
    if len > end - 4 {
        return Err(BAD.into());
    }
    let footer = Input::new(&file[end - len..end]).field(12, 0)?;
    let (root, fields) = footer.list(2)?.split_first().ok_or(BAD)?;
    if root.num(5)? != fields.len() || fields.is_empty() {
        return Err(UNSUPPORTED.into());
    }
    let rows = footer.num(3)?;
    limited(rows.saturating_mul(fields.len()), ITEMS)?;
    let layout = Layout::parse(root, fields)?;
    let mut f = Frame {
        cols: layout
            .fields
            .iter()
            .map(|(name, ..)| name.clone())
            .collect(),
        rows: vec![],
    };
    for rg in footer.list(4)? {
        let n = rg.num(3)?;
        if rg.list(1)?.len() != fields.len() || n > rows - f.rows.len() {
            return Err(BAD.into());
        }
        let first = f.rows.len();
        f.rows.resize(first + n, vec![]);
        for (c, def) in rg.list(1)?.iter().zip(fields) {
            if c.get(1).is_ok() {
                return Err(UNSUPPORTED.into());
            }
            for (row, v) in f.rows[first..]
                .iter_mut()
                .zip(column(file, c.get(3)?, def, n)?)
            {
                row.push(v)
            }
        }
    }
    if f.rows.len() != rows {
        return Err(BAD.into());
    }
    Ok((f, layout))
}

fn var(mut n: usize, b: &mut Vec<u8>) {
    while n >= 128 {
        b.push(n as u8 | 128);
        n >>= 7
    }
    b.push(n as u8)
}
fn int(tag: u8, n: usize, b: &mut Vec<u8>) {
    b.push(tag);
    var(n * 2, b)
}
fn bytes(s: &str, b: &mut Vec<u8>) {
    var(s.len(), b);
    b.extend_from_slice(s.as_bytes())
}
fn list(n: usize, b: &mut Vec<u8>) {
    if n < 15 {
        b.push(((n as u8) << 4) | 12)
    } else {
        b.push(252);
        var(n, b)
    }
}
pub type Schema = Vec<(String, usize, bool)>;
pub fn write(frame: &Frame, fields: &Schema) -> R<Vec<u8>> {
    let n = frame.rows.len();
    let m = fields.len();
    limited(n.saturating_mul(m), ITEMS)?;
    if fields.is_empty() || fields.iter().map(|f| &f.0).ne(frame.cols.iter()) {
        return Err("ValueError: schema mismatch".into());
    }
    let mut out = b"PAR1".to_vec();
    let mut footer = vec![];
    let mut chunks = vec![];
    int(0x15, 1, &mut footer);
    footer.push(0x19);
    list(m + 1, &mut footer);
    footer.push(0x48);
    bytes("schema", &mut footer);
    int(0x15, m, &mut footer);
    footer.push(0);
    for (i, (name, ty, opt)) in fields.iter().enumerate() {
        int(0x15, *ty, &mut footer);
        int(0x25, *opt as usize, &mut footer);
        footer.push(0x18);
        bytes(name, &mut footer);
        if *ty == 6 {
            int(0x25, 0, &mut footer)
        }
        footer.push(0);
        let mut body = vec![];
        if *opt && n != 0 {
            let mut levels = vec![];
            var(n.div_ceil(8) * 2 + 1, &mut levels);
            for group in frame.rows.chunks(8) {
                levels.push(
                    group
                        .iter()
                        .enumerate()
                        .fold(0, |mask, (j, r)| mask | ((r[i] != Nil) as u8) << j),
                )
            }
            body.extend_from_slice(&(levels.len() as u32).to_le_bytes());
            body.extend(levels)
        }
        let mut bits = 0;
        let mut pos = 0;
        for row in &frame.rows {
            match (&row[i], ty) {
                (Nil, _) if *opt => continue,
                (I(k), 1) => {
                    body.extend_from_slice(&i32::try_from(*k).map_err(|_| BAD)?.to_le_bytes())
                }
                (I(k), 2) => body.extend_from_slice(&k.to_le_bytes()),
                (F(v), 5) => body.extend_from_slice(&v.to_le_bytes()),
                (B(v), 0) => {
                    bits |= (*v as u8) << pos;
                    pos += 1;
                    if pos == 8 {
                        body.push(bits);
                        bits = 0;
                        pos = 0
                    }
                }
                (S(v), 6) => {
                    body.extend_from_slice(&(v.len() as u32).to_le_bytes());
                    body.extend_from_slice(v.as_bytes())
                }
                _ => return Err("TypeError: invalid column value".into()),
            }
            limited(body.len(), MAX)?;
        }
        if pos > 0 {
            body.push(bits)
        }
        let offset = out.len();
        int(0x15, 0, &mut out);
        int(0x15, body.len(), &mut out);
        int(0x15, body.len(), &mut out);
        out.push(0x2c);
        for v in [n, 0, 3, 3] {
            int(0x15, v, &mut out)
        }
        out.extend_from_slice(&[0, 0]);
        push(&mut out, &body)?;
        let size = out.len() - offset;
        int(0x26, 0, &mut chunks);
        chunks.push(0x1c);
        int(0x15, *ty, &mut chunks);
        chunks.extend_from_slice(&[0x19, 0x25, 0, 6, 0x19, 0x18]);
        bytes(name, &mut chunks);
        int(0x15, 0, &mut chunks);
        for v in [n, size, size] {
            int(0x16, v, &mut chunks)
        }
        int(0x26, offset, &mut chunks);
        chunks.extend_from_slice(&[0, 0]);
    }
    int(0x16, n, &mut footer);
    footer.extend_from_slice(&[0x19, 0x1c, 0x19]);
    list(m, &mut footer);
    footer.extend(chunks);
    int(0x16, out.len() - 4, &mut footer);
    int(0x16, n, &mut footer);
    footer.extend_from_slice(&[0, 0]);
    push(&mut out, &footer)?;
    push(&mut out, &(footer.len() as u32).to_le_bytes())?;
    push(&mut out, b"PAR1")?;
    Ok(out)
}

fn project(frame: &Frame, fields: &Schema) -> R<Frame> {
    limited(fields.len().saturating_mul(frame.rows.len().max(1)), ITEMS)?;
    let order = fields
        .iter()
        .map(|(name, ..)| frame.pos(name))
        .collect::<R<Vec<_>>>()?;
    let mut rows = Vec::with_capacity(frame.rows.len());
    for input in &frame.rows {
        let mut row = Vec::with_capacity(order.len());
        for (&pos, (_, ty, optional)) in order.iter().zip(fields) {
            let value = match &input[pos] {
                Nil if *optional => Nil,
                F(v) if v.is_nan() && *optional => Nil,
                S(v) if *ty == 6 => S(v.clone()),
                B(v) if *ty == 0 => B(*v),
                I(v) if *ty == 2 || (*ty == 1 && i32::try_from(*v).is_ok()) => I(*v),
                F(v) if matches!(ty, 1 | 2)
                    && v.is_finite()
                    && libm::trunc(*v) == *v
                    && *v >= i64::MIN as f64
                    && *v < -(i64::MIN as f64)
                    && (*ty == 2 || i32::try_from(*v as i64).is_ok()) =>
                {
                    I(*v as i64)
                }
                I(v) if *ty == 5 && v.unsigned_abs() <= 1 << 53 => F(*v as f64),
                F(v) if *ty == 5 && !v.is_nan() => F(*v),
                _ => return Err("ValueError: incompatible Arrow field".into()),
            };
            row.push(value);
        }
        rows.push(row);
    }
    Ok(Frame {
        cols: fields.iter().map(|(name, ..)| name.clone()).collect(),
        rows,
    })
}

use crate::data::Data;
use Object::Data as D;
impl Vm<'_> {
    pub fn arrow(&mut self, n: &str, args: Vec<V>, kw: Kw) -> R<V> {
        let x = || arg(&args, 0);
        match n {
            "pyarrow.int64" | "pyarrow.string" | "pyarrow.bool_" | "pyarrow.float64" => {
                Ok(Builtin(n.into()))
            }
            "pyarrow.field" => {
                let name = x()?.string()?;
                let Builtin(ty) = arg(&args, 1)? else {
                    return Err("TypeError: Arrow type".into());
                };
                let ty = match ty.as_str() {
                    "pyarrow.int64" => 2,
                    "pyarrow.string" => 6,
                    "pyarrow.bool_" => 0,
                    "pyarrow.float64" => 5,
                    _ => return Err(UNSUPPORTED.into()),
                };
                self.alloc(D(Data::Schema(vec![(
                    name.into(),
                    ty,
                    kw.get("nullable") != Some(&B(false)),
                )])))
            }
            "pyarrow.schema" => {
                let mut fields = vec![];
                for v in self.items(x()?)? {
                    if let D(Data::Schema(s)) = &self.arena[v.id()?] {
                        limited(fields.len().saturating_add(s.len()), ITEMS)?;
                        if s.len() != 1 {
                            return Err("TypeError: expected field".into());
                        }
                        fields.extend(s.clone())
                    } else {
                        return Err("TypeError: expected fields".into());
                    }
                }
                self.alloc(D(Data::Schema(fields)))
            }
            "pyarrow.Table.from_pandas" => {
                if args.len() != 1
                    || kw.keys().any(|key| {
                        key != "schema" && !(key == "preserve_index" && kw[key] == B(false))
                    })
                {
                    return Err(UNSUPPORTED.into());
                }
                let f = self.frame(x()?)?;
                let schema = kw
                    .get("schema")
                    .ok_or("NotImplementedError: explicit schema required")?;
                let D(Data::Schema(fields)) = &self.arena[schema.id()?] else {
                    return Err("TypeError: schema".into());
                };
                let result = project(f, fields)?;
                self.alloc(D(Data::Arrow(result, fields.clone())))
            }
            "pyarrow.parquet.write_table" => {
                if !kw.is_empty() || args.len() != 2 {
                    return Err(UNSUPPORTED.into());
                }
                let D(Data::Arrow(f, fields)) = &self.arena[x()?.id()?] else {
                    return Err("TypeError: table".into());
                };
                let path = self.fs.path(arg(&args, 1)?.string()?)?;
                let data = write(f, fields)?;
                self.fs.write(&path, &data, 0, true)?;
                Ok(Nil)
            }
            "pyarrow.parquet.ParquetFile"
            | "pyarrow.parquet.read_table"
            | "pandas.read_parquet" => {
                if !kw.is_empty() || args.len() != 1 {
                    return Err(UNSUPPORTED.into());
                }
                let (f, layout) = read(self.fs.read(&self.fs.path(x()?.string()?)?)?)?;
                match n {
                    "pandas.read_parquet" => self.table(f),
                    "pyarrow.parquet.ParquetFile" => {
                        let table = self.alloc(D(Data::Arrow(f, layout.fields.clone())))?.id()?;
                        self.alloc(D(Data::ParquetFile(table, Rc::new(layout))))
                    }
                    _ => self.alloc(D(Data::Arrow(f, layout.fields))),
                }
            }
            _ => Err(format!("NotImplementedError: {n}").into()),
        }
    }
}
