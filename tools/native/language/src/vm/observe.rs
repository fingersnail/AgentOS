//! Opt-in, invocation-local diagnostic channel. The VM never reads an event
//! or uses its delivery status to decide how to execute a program.
use super::*;
use core::cell::RefCell;
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};
#[cfg(test)]
mod tests;
mod value;

type Sink<'a> = &'a mut dyn FnMut(&[u8]) -> bool;
pub(crate) type Observer<'a> = Box<RefCell<Audit<'a>>>;
pub(crate) struct Audit<'a> {
    sink: Sink<'a>,
    hash: Sha256,
    count: u32,
    bytes: usize,
    failed: Option<&'static str>,
    sites: syntax::Sites,
    site: [u32; 3],
    unit: u32,
    branches: Vec<(u32, u32, &'static str, bool)>,
    parent: u32,
    outputs: [usize; 2],
    ids: Vec<u32>,
    generation: u32,
    nodes: usize,
    // Grid tensors are immutable after allocation. Reuse only a bounded
    // number of digests by allocation generation, never by arena slot.
    grids: Vec<(u32, Json)>,
}
fn sha(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}
fn exception(err: &Exception) -> Json {
    json!(["exception", err.kind(), sha(err.message().as_bytes())])
}
impl<'a> Audit<'a> {
    pub(crate) fn begin(
        sink: Sink<'a>,
        pid: Option<core::num::NonZeroU32>,
        input: &NativeRequest,
    ) -> Observer<'a> {
        let mut obs = Self {
            sink,
            hash: Sha256::new(),
            count: 0,
            bytes: 0,
            failed: None,
            sites: Default::default(),
            site: [0, 0, 0],
            unit: 0,
            branches: Vec::new(),
            parent: 0,
            outputs: [0, 0],
            ids: Vec::new(),
            generation: 0,
            nodes: 0,
            grids: Vec::new(),
        };
        obs.emit(
            "begin",
            json!([
                1,
                pid.map(|n| n.get()),
                sha(input.cwd.as_bytes()),
                input.stdin.len(),
                sha(&input.stdin)
            ]),
        );
        Box::new(RefCell::new(obs))
    }
    fn fail(&mut self, reason: &'static str) {
        self.failed.get_or_insert(reason);
    }
    // Consecutive decisions share a frame, never an outcome or location.
    // Flush at every other event and before changing source or call depth.
    fn flush(&mut self) {
        if !self.branches.is_empty() {
            let (line, col, _, _) = self.branches[0];
            let data = json!(self.branches);
            self.branches.clear();
            let next = core::mem::replace(&mut self.site, [self.unit, line, col]);
            self.frame("branches", data);
            self.site = next;
        }
    }
    fn select_unit(&mut self) {
        if self.site[0] != self.unit {
            self.flush();
            self.unit = self.site[0];
            self.frame("unit", json!(self.unit));
        }
    }
    fn emit(&mut self, kind: &str, value: Json) -> u32 {
        self.flush();
        self.select_unit();
        self.frame(kind, value)
    }
    fn frame(&mut self, kind: &str, value: Json) -> u32 {
        self.nodes = 0;
        if self.failed.is_some() {
            return 0;
        }
        let n = self.count + 1;
        let Ok(mut frame) = serde_json::to_vec(&(n, &self.site[1..], self.parent, kind, value))
        else {
            self.fail("encoding");
            return 0;
        };
        frame.push(b'\n');
        if n > 65536 || frame.len() > 128 * 1024 || self.bytes + frame.len() > 8 * 1024 * 1024 {
            self.fail("limit");
            return 0;
        }
        if !(self.sink)(&frame) {
            self.fail("sink");
            return 0;
        }
        self.hash.update(&frame);
        self.bytes += frame.len();
        self.count = n;
        n
    }
    fn streams(&mut self, out: &[u8], err: &[u8]) {
        for (i, b) in [out, err].into_iter().enumerate() {
            let start = self.outputs[i];
            if b.len() < start {
                self.fail("stream");
                return;
            }
            if start != b.len() {
                self.emit(
                    if i == 0 { "stdout" } else { "stderr" },
                    json!([start, b.len() - start, sha(&b[start..])]),
                );
                self.outputs[i] = b.len();
            }
        }
    }
    pub(crate) fn end(&mut self, response: &NativeResponse, remaining: Option<usize>) {
        if self.parent != 0 {
            self.fail("unclosed")
        }
        self.site = [0, 0, 0];
        self.streams(&response.stdout, &response.stderr);
        for (path, file) in &response.writes {
            self.emit(
                "write",
                json!([
                    sha(path.as_bytes()),
                    file.mode,
                    file.data.len(),
                    sha(&file.data)
                ]),
            );
        }
        for (path, mode) in &response.mkdirs {
            self.emit("mkdir", json!([sha(path.as_bytes()), mode]));
        }
        for path in &response.removes {
            self.emit("remove", json!(sha(path.as_bytes())));
        }
        self.emit(
            "end",
            json!([
                response.status,
                remaining,
                sha(&response.stdout),
                sha(&response.stderr)
            ]),
        );
        let digest = format!("{:x}", self.hash.clone().finalize());
        if let Ok(mut seal) =
            serde_json::to_vec(&("seal", self.count, self.bytes, digest, self.failed))
        {
            seal.push(b'\n');
            (self.sink)(&seal);
        }
    }
    fn id(&mut self, i: usize) -> u32 {
        if let Some(&n) = self.ids.get(i) {
            return n;
        }
        self.fail("object");
        0
    }
    fn result(&mut self, vm: &Vm, r: &R<V>) -> Json {
        match r {
            Ok(v) => self.value(vm, v),
            Err(e) => exception(e),
        }
    }
    fn allocate(&mut self, vm: &Vm, i: usize) {
        if i >= 131072 || self.generation == u32::MAX {
            self.fail("objects");
            return;
        }
        if self.ids.len() <= i {
            self.ids.resize(i + 1, 0)
        }
        self.generation += 1;
        self.ids[i] = self.generation;
        if matches!(vm.arena[i], Set(_)) {
            let set = self.value(vm, &Obj(i));
            self.emit("create", set);
        }
    }
    fn enter(&mut self, vm: &Vm, f: &V, args: &[V], kw: &Kw) -> (u32, [u32; 3]) {
        self.streams(&vm.fs.out, &vm.fs.err);
        let old = (self.parent, self.site);
        if args.len() + kw.len() > 1024 || kw.keys().any(|k| k.len() > 256) {
            self.fail("arguments");
            return old;
        }
        let target = self.value(vm, f);
        let pos = args.iter().map(|v| self.value(vm, v)).collect::<Vec<_>>();
        let named = kw
            .iter()
            .map(|(k, v)| (k.clone(), self.value(vm, v)))
            .collect();
        self.parent = self.emit(
            "call",
            Json::Array(vec![target, Json::Array(pos), Json::Object(named)]),
        );
        old
    }
}
impl Vm<'_> {
    #[inline]
    fn observe<T: Default>(&self, f: impl FnOnce(&mut Audit) -> T) -> T {
        if let Some(a) = &self.audit {
            let mut a = a.borrow_mut();
            if a.failed.is_none() {
                return f(&mut a);
            }
        }
        T::default()
    }
    pub(crate) fn audit_gap(&self, why: &'static str) {
        self.observe(|a| a.fail(why))
    }
    pub(crate) fn observed_exit(&self, error: &Exception) {
        self.observe(|a| a.emit("exception", exception(error)));
    }
    pub(super) fn parse_at(&mut self, input: Source<'_>) -> R<Block> {
        let (kind, path, raw, text) = match input {
            Source::Code(s) => ("code", None, s.as_bytes(), Ok(s)),
            Source::Bundled(path, s) => ("bundled", Some(path), s.as_bytes(), Ok(s)),
            Source::File(path, b) => ("file", Some(path), b, source(b)),
            Source::Stdin(b) => ("stdin", None, b, source(b)),
        };
        self.observe(|a| {
            a.sites.source = a.emit(
                "source",
                json!([kind, path.map(|p| sha(p.as_bytes())), raw.len(), sha(raw)]),
            )
        });
        let body = (|| {
            let text = text?;
            if matches!(input, Source::File(..)) {
                self.charge(text.len())?
            }
            let file = path.is_some();
            if let Some(a) = &self.audit {
                let mut a = a.borrow_mut();
                let body = syntax::located(text, file, &mut a.sites);
                if a.sites.full {
                    a.fail("sites")
                }
                body
            } else if file {
                syntax::parse_file(text)
            } else {
                syntax::parse(text)
            }
        })();
        if let Err(e) = &body {
            self.observe(|a| a.emit("parse_error", exception(e)));
        }
        body
    }
    pub(super) fn interactive_at(
        &self,
        cell: &str,
        eof: bool,
        suite: &mut bool,
    ) -> R<Option<Block>> {
        if let Some(a) = &self.audit {
            let mut a = a.borrow_mut();
            a.flush();
            a.select_unit();
            a.sites.source = a.count + 1;
            let code = syntax::interactive(cell, eof, suite, Some(&mut a.sites));
            if !matches!(code, Ok(None)) {
                a.emit(
                    "source",
                    json!(["console", null, cell.len(), sha(cell.as_bytes())]),
                );
            }
            if a.sites.full {
                a.fail("sites")
            }
            code
        } else {
            syntax::interactive(cell, eof, suite, None)
        }
    }
    pub(super) fn position<T>(&self, node: &T) -> ([u32; 3], bool) {
        self.observe(|a| {
            let (site, guard) = a
                .sites
                .locations
                .get(&core::ptr::from_ref(node).addr())
                .copied()
                .unwrap_or((a.site, false));
            (core::mem::replace(&mut a.site, site), guard)
        })
    }
    pub(super) fn current_site(&self) -> [u32; 3] {
        self.observe(|a| a.site)
    }
    pub(super) fn restore(&self, site: [u32; 3]) {
        self.observe(|a| a.site = site)
    }
    pub(super) fn allocated(&self, i: usize) {
        self.observe(|a| a.allocate(self, i))
    }
    pub(super) fn binding(&self, name: &str, v: &V) {
        self.observe(|a| {
            if let Obj(i) = v
                && matches!(self.arena[*i], Set(_) | Seq('[', _))
            {
                let id = a.id(*i);
                a.emit("bind", json!([sha(name.as_bytes()), id]));
            }
        })
    }
    pub(super) fn inserted(&self, i: usize, v: &V, new: bool) {
        self.observe(|a| {
            let id = a.id(i);
            let item = a.value(self, v);
            a.emit("insert", json!([id, item, new]));
        })
    }
    pub(super) fn branch(&self, op: &'static str, taken: bool) -> bool {
        self.observe(|a| {
            a.select_unit();
            a.branches.push((a.site[1], a.site[2], op, taken));
            if a.branches.len() == 64 {
                a.flush()
            }
        });
        taken
    }
    pub(super) fn enter_call(&self, f: &V, args: &[V], kw: &Kw) -> (u32, [u32; 3]) {
        self.observe(|a| a.enter(self, f, args, kw))
    }
    pub(super) fn leave_call(&self, old: (u32, [u32; 3]), result: &R<V>) {
        self.observe(|a| {
            a.site = old.1;
            a.streams(&self.fs.out, &self.fs.err);
            let x = a.result(self, result);
            a.emit(if result.is_ok() { "return" } else { "raise" }, x);
            a.parent = old.0
        })
    }
    pub(super) fn slice_args(&self, start: Option<i64>, stop: Option<i64>, step: Option<i64>) {
        // Keep an omitted step distinct from an explicit one. The VM
        // normalizes it to one in its evaluated subscript.
        self.observe(|a| a.emit("slice", json!([start, stop, step])));
    }
    pub(super) fn observe_op(&mut self, op: &str, x: V, y: V) -> R<V> {
        let operands = self.observe(|a| {
            let left = a.value(self, &x);
            let right = if let Obj(i) = &y
                && matches!(self.arena[*i], Set(_))
            {
                json!(["set-ref", a.id(*i)])
            } else {
                a.value(self, &y)
            };
            (left, right)
        });
        let r = if op == "index" {
            self.get(x, y)
        } else {
            self.bin(op, x, y)
        };
        self.observe(|a| {
            let result = a.result(self, &r);
            a.emit(op, Json::Array(vec![operands.0, operands.1, result]));
        });
        r
    }
    pub(crate) fn extended(&self, i: usize, start: usize) {
        self.observe(|a| {
            if let Seq('[', values) = &self.arena[i] {
                let id = a.id(i);
                for (j, v) in values.iter().enumerate().skip(start) {
                    let item = a.value(self, v);
                    a.emit("append", json!([id, j, item]));
                    if a.failed.is_some() {
                        break;
                    }
                }
            }
        })
    }
    pub(super) fn iteration_done(&self, id: u32, flow: &R<Flow>) {
        self.observe(|a| {
            let outcome = match flow {
                Ok(Next) => "next",
                Ok(Continue) => "continue",
                Ok(Break) => "break",
                Ok(Return(_)) => "return",
                Err(_) => "raise",
            };
            a.emit("body", json!([id, outcome]));
        })
    }
    pub(crate) fn observed_attr(&self, target: Json, name: &str, result: &R<V>) {
        self.observe(|a| {
            if name.len() > 256 {
                a.fail("attribute");
                return;
            }
            let result = a.result(self, result);
            a.emit("attr", Json::Array(vec![target, json!(name), result]));
        })
    }
    pub(crate) fn typed(&self, x: &V) -> Json {
        self.observe(|a| a.value(self, x))
    }
    pub(super) fn initializing(&self, name: &str, path: &str) {
        self.observe(|a| {
            if name.len() > 256 {
                a.fail("import");
                return;
            }
            a.emit(
                "initialize",
                json!([name, a.sites.source, sha(path.as_bytes())]),
            );
        });
    }
    pub(super) fn observed_import(&self, name: &str, result: &R<bool>) {
        self.observe(|a| {
            if name.len() > 256 {
                a.fail("import");
                return;
            }
            let origin = match result {
                Ok(true) if self.modules.contains_key(name) => "source",
                Ok(true) => "image",
                Ok(false) => "absent",
                Err(_) => "error",
            };
            let release = if origin == "image" {
                builtins::native_release(name)
            } else {
                None
            };
            a.emit(
                "module",
                json!([name, origin, result.as_ref().err().map(exception), release]),
            );
        })
    }
    pub(crate) fn iter_start(&self, v: &V) -> u32 {
        self.observe(|a| {
            let v = a.value(self, v);
            a.emit("iter", v)
        })
    }
    pub(crate) fn unpack_set(&self, v: &V) {
        self.observe(|a| {
            let v = a.value(self, v);
            a.emit("materialize", v);
        })
    }
    pub(crate) fn iter_step(&self, id: u32, next: &R<Option<V>>) {
        self.observe(|a| {
            let (kind, x) = match next {
                Ok(Some(v)) => ("yield", a.value(self, v)),
                Ok(None) => ("exhaust", Json::Null),
                Err(e) => ("iter_error", exception(e)),
            };
            a.emit(kind, json!([id, x]));
        })
    }
}
