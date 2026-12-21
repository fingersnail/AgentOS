//! Capture values without calling repr, invoking Python protocols, holding
//! aliases alive, advancing iterators, or expanding a broadcast expression.
use super::*;
use crate::grid::Tensor;

fn array(dtype: &str, shape: &[usize], encoding: &str, digest: String) -> Json {
    json!(["ndarray", dtype, shape, encoding, digest])
}
fn ints(v: &[i64]) -> String {
    let mut h = Sha256::new();
    for n in v {
        h.update(n.to_le_bytes())
    }
    format!("{:x}", h.finalize())
}
fn tensor(vm: &Vm, g: &Tensor) -> Option<Json> {
    use Tensor::*;
    let mut hash = Sha256::new();
    let shape = g.shape().ok()?;
    Some(match g {
        Pixels(p) => array("uint8", &shape, "C", sha(&p.data)),
        Row(bytes) => array("uint8", &shape, "C", sha(bytes)),
        ByteRows(bytes, _) => array("uint8", &shape, "C", sha(bytes)),
        Channel(p, c) => {
            let mut buffer = [0; 512];
            for chunk in p.data.chunks(512 * p.mode.len()) {
                let n = chunk.len() / p.mode.len();
                for (dst, src) in buffer.iter_mut().zip(chunk.chunks_exact(p.mode.len())) {
                    *dst = src[*c]
                }
                hash.update(&buffer[..n]);
            }
            array("uint8", &shape, "C", format!("{:x}", hash.finalize()))
        }
        Axis(v, _) => array("int64", &shape, "le", ints(v)),
        Outer(a, b) => json!(["ndarray", "int64", shape, "outer-add-le", ints(a), ints(b)]),
        Mask(_, _, words) => {
            // Same C-order octets as the public array, without allocating a
            // byte per element or hashing padding past the final element.
            let mut left = shape.iter().product::<usize>();
            for word in words.iter() {
                let k = left.min(64);
                let bytes: [u8; 64] = core::array::from_fn(|i| ((word >> i) & 1) as u8);
                hash.update(&bytes[..k]);
                left -= k;
            }
            if left != 0 {
                return None;
            }
            array("bool", &shape, "C", format!("{:x}", hash.finalize()))
        }
        Selected(x, m) => {
            for (bits, mask) in x.iter().zip(m.iter()) {
                let mut pending = *mask;
                while pending != 0 {
                    hash.update([((bits >> pending.trailing_zeros()) & 1) as u8]);
                    pending &= pending - 1;
                }
            }
            array("bool", &shape, "C", format!("{:x}", hash.finalize()))
        }
        Vector(v) if matches!(v.first(), Some(Obj(_))) => {
            let mut width = None;
            for item in v {
                let Some(Row(bytes)) = vm.tensor(item) else {
                    return None;
                };
                if width.get_or_insert(bytes.len()) != &bytes.len() {
                    return None;
                }
                hash.update(bytes)
            }
            array(
                "uint8",
                &[v.len(), width?],
                "C",
                format!("{:x}", hash.finalize()),
            )
        }
        Vector(v) => {
            for item in v {
                let I(n) = item else { return None };
                hash.update(n.to_le_bytes());
            }
            array("int64", &shape, "le", format!("{:x}", hash.finalize()))
        }
    })
}

impl Audit<'_> {
    pub(super) fn value(&mut self, vm: &Vm, x: &V) -> Json {
        if self.failed.is_some() {
            return Json::Null;
        }
        match self.typed(vm, x, 0) {
            Some(v) => v,
            None => {
                self.fail("value");
                Json::Null
            }
        }
    }
    fn typed(&mut self, vm: &Vm, x: &V, depth: usize) -> Option<Json> {
        if depth > 12 || self.nodes >= 2048 {
            return None;
        }
        self.nodes += 1;
        Some(match x {
            Nil => json!(["NoneType"]),
            B(v) => json!(["bool", v]),
            I(v) => json!(["int", v]),
            OGrid => json!(["OGridClass"]),
            Dtype(k) => json!(["dtype", k.name()]),
            Npi(n) => json!(["scalar", "int64", [], "le", sha(&n.to_le_bytes())]),
            Npf(n) => json!(["scalar", "float64", [], "le", sha(&n.to_le_bytes())]),
            F(v) => json!(["float64", format!("{:016x}", v.to_bits())]),
            S(v) => json!(["str", v.len(), sha(v.as_bytes())]),
            Path(v) => json!(["path", v.len(), sha(v.as_bytes())]),
            Bytes(v) => json!(["bytes", v.len(), sha(v)]),
            Range(v) => json!(["range", v.start, v.stop, v.step]),
            Slice(a, b, c) => json!(["slice", a, b, c]),
            Module(name) => json!(["module", label(name)?]),
            Builtin(name) => json!(["builtin", label(name)?]),
            Bound(obj, fun) => json!(["bound", self.id(*obj), self.id(*fun)]),
            Method(obj, name) => json!(["method", label(name)?, self.typed(vm, obj, depth + 1)?]),
            Exc(e) => exception(e),
            Numeric(buf) => {
                let mut hash = Sha256::new();
                buf.chunk_bytes(|p| hash.update(p));
                array(
                    buf.kind().name(),
                    &buf.shape(),
                    "le",
                    format!("{:x}", hash.finalize()),
                )
            }
            Obj(i) => {
                let id = self.id(*i);
                match vm.arena.get(*i)? {
                    Grid(g) => {
                        let value =
                            if let Some((_, x)) = self.grids.iter().find(|(key, _)| *key == id) {
                                x.clone()
                            } else {
                                let x = tensor(vm, g)?;
                                if self.grids.len() == 8 {
                                    self.grids.remove(0);
                                }
                                self.grids.push((id, x.clone()));
                                x
                            };
                        json!(["object", id, value])
                    }
                    Picture(p) => json!([
                        "image",
                        id,
                        p.mode,
                        "uint8",
                        p.height,
                        p.width,
                        sha(&p.data)
                    ]),
                    Seq(k, v) => self.series(
                        vm,
                        if *k == '(' { "tuple" } else { "list" },
                        id,
                        v.len(),
                        v.iter(),
                        depth,
                    )?,
                    Set(v) => self.series(vm, "set", id, v.len(), v.iter(), depth)?,
                    Map(v) => {
                        if v.len() > 1024 {
                            return None;
                        }
                        let mut entries = vec![];
                        for (k, x) in v.iter() {
                            let k = self.typed(vm, k, depth + 1)?;
                            entries.push(Json::Array(vec![k, self.typed(vm, x, depth + 1)?]));
                        }
                        Json::Array(vec![json!("dict"), json!(id), Json::Array(entries)])
                    }
                    // Finalize a snapshot, never consume or reset the
                    // hash being updated by the program.
                    Hash(h) => json!([
                        "hash",
                        id,
                        "sha256",
                        format!("{:x}", h.as_ref().clone().finalize())
                    ]),
                    Function(f) => json!(["function", id, label(&f.decl.name)?]),
                    File {
                        path,
                        pos,
                        mode,
                        closed,
                    } => json!(["file", id, sha(path.as_bytes()), pos.get(), mode, closed]),
                    Class(n, _) => json!(["class", id, label(n)?]),
                    Instance(c, _) => json!(["instance", id, self.id(*c)]),
                    SetIter(_, _, pos) | Iter(_, pos) => json!(["iterator", id, pos.get()]),
                    _ => return None,
                }
            }
            _ => return None,
        })
    }
    fn series<'a>(
        &mut self,
        vm: &Vm,
        k: &str,
        id: u32,
        n: usize,
        xs: impl Iterator<Item = &'a V>,
        depth: usize,
    ) -> Option<Json> {
        if n > 2048 {
            return None;
        }
        let mut data = Vec::with_capacity(n);
        for x in xs {
            data.push(self.typed(vm, x, depth + 1)?)
        }
        Some(Json::Array(vec![json!(k), json!(id), Json::Array(data)]))
    }
}
fn label(name: &str) -> Option<&str> {
    (name.len() <= 256).then_some(name)
}
