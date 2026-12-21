use super::*;
impl Machine {
    pub(super) fn class(&mut self, id: usize) -> Option<u16> {
        let classes = &mut self.program.classes;
        if let Some(i) = classes.iter().position(|x| x.source == id) {
            return Some(i as u16);
        }
        if classes.len() > 128 {
            return None;
        }
        let i = classes.len();
        classes.push(ClassInfo {
            source: id,
            fields: vec![],
            methods: BTreeMap::new(),
        });
        Some(i as u16)
    }
    pub(super) fn import(&mut self, vm: &Vm<'_>, x: &V, depth: u8) -> Option<W> {
        if depth > 44 {
            return None;
        }
        Some(match x {
            Nil => NIL,
            B(v) => W::boolean(*v),
            I(i) => self.heap.number(*i).ok()?,
            S(s) => self.heap.strings.intern(s).ok()?,
            Obj(i) => {
                if let Some(slot) = self.incoming.get(i) {
                    return Some(self.heap.globals[*slot]);
                }
                let out = match &vm.arena[*i] {
                    Seq(k, values) => {
                        let out = self
                            .heap
                            .make(if *k == '(' { TUPLE } else { LIST }, values.len())
                            .ok()?;
                        for (j, value) in values.iter().enumerate() {
                            let w = self.import(vm, value, depth + 1)?;
                            self.heap.items_mut(out)[j] = w;
                        }
                        out
                    }
                    Instance(c, attrs) => {
                        let ci = self.class(*c)?;
                        let out = self.heap.make(RECORD, attrs.len() + 1).ok()?;
                        self.heap.items_mut(out)[0] = W(ci as u32);
                        for (j, (n, value)) in attrs.iter().enumerate() {
                            let names = &mut self.program.symbols;
                            if names.len() >= 512 {
                                return None;
                            }
                            let sym = names.iter().position(|s| s == n).unwrap_or_else(|| {
                                names.push(n.clone());
                                names.len() - 1
                            }) as u16;
                            let fields = &mut self.program.classes[ci as usize].fields;
                            if j == fields.len() {
                                fields.push(sym)
                            }
                            if fields[j] != sym {
                                return None;
                            }
                            let w = self.import(vm, value, depth + 1)?;
                            self.heap.items_mut(out)[j + 1] = w;
                        }
                        out
                    }
                    Map(entries) => {
                        let m = self.heap.make(MAP, 0).ok()?;
                        for (k, v) in entries {
                            let k = self.import(vm, k, depth + 1)?;
                            let v = self.import(vm, v, depth + 1)?;
                            self.heap.insert(m, k, v).ok()?
                        }
                        m
                    }
                    Set(entries) => {
                        let m = self.heap.make(SET, 0).ok()?;
                        // Removal and pop use the full VM. An existing deletion
                        // marker or pop cursor must survive crossing a region.
                        if entries.fill != entries.len() || entries.finger != 0 {
                            return None;
                        }
                        for (_, k) in &entries.entries {
                            let k = self.import(vm, k, depth + 1)?;
                            self.heap.insert(m, k, NIL).ok()?;
                        }
                        if !entries.slots.is_empty() {
                            self.heap.install_slots(m, &entries.slots).ok()?;
                        }
                        m
                    }
                    _ => return None,
                };
                self.incoming.insert(*i, self.heap.globals.len());
                self.heap.globals.push(out);
                out
            }
            _ => return None,
        })
    }

    // External builtins here consume values, never retain mutable inputs.
    // Only write back argument identity once, on leaving the linked region.
    pub(super) fn export(&self, vm: &mut Vm<'_>, v: W) -> R<V> {
        self.export_one(vm, v, &mut BTreeMap::new(), 0)
    }
    pub(super) fn leave(&self, vm: &mut Vm<'_>, result: R<W>) -> R<Flow> {
        // An interrupted collection can contain forwarding addresses.
        // Termination must not attempt to traverse a half-moved heap.
        if let Err(ref e) = result
            && matches!(
                e.kind(),
                "TimeoutError" | "KeyboardInterrupt" | "MemoryError"
            )
        {
            return Err(e.clone());
        }
        let mut seen = BTreeMap::new();
        for (&id, &j) in &self.incoming {
            seen.insert(self.heap.globals[j].0, id);
        }
        for (&id, &j) in &self.incoming {
            let v = self.heap.globals[j];
            if v.kind() == TUPLE {
                continue;
            }
            let mut obj = self.object(vm, v, &mut seen, 0)?;
            let total = vm.object_charge(&mut obj)?;
            let old = vm.recycler.replace_charge(id, total);
            if let Err(e) = vm.charge(total.saturating_sub(old)) {
                vm.recycler.replace_charge(id, old);
                return Err(e);
            }
            vm.budget += old.saturating_sub(total);
            vm.arena[id] = obj;
        }
        for (&j, (scope, name)) in &self.save {
            let v = self.export_one(vm, self.heap.globals[j], &mut seen, 0)?;
            vm.scopes[*scope].vars.insert(name.clone(), v);
        }
        let v = result?;
        if v == UNSET {
            Ok(Flow::Next)
        } else {
            Ok(Flow::Return(self.export_one(vm, v, &mut seen, 0)?))
        }
    }
    fn export_one(
        &self,
        vm: &mut Vm<'_>,
        v: W,
        seen: &mut BTreeMap<u32, usize>,
        depth: u8,
    ) -> R<V> {
        if depth > 48 {
            return Err("RecursionError: value depth".into());
        }
        Ok(match v {
            NIL => Nil,
            TRUE | FALSE => B(v == TRUE),
            _ if v.is_int() || v.kind() == WIDE => I(self.heap.int(v)?),
            _ if v.kind() == TEXT => V::text(self.heap.strings.get(v)),
            _ if v.kind() == EXTERNAL => self.heap.external[v.at()].clone(),
            _ if v.kind() >= LIST => {
                if let Some(id) = seen.get(&v.0) {
                    return Ok(Obj(*id));
                }
                let obj = self.object(vm, v, seen, depth)?;
                let out = vm.alloc(obj)?;
                seen.insert(v.0, out.id()?);
                out
            }
            _ => return Err("UnboundLocalError: uninitialized register".into()),
        })
    }
    fn object(
        &self,
        vm: &mut Vm<'_>,
        v: W,
        seen: &mut BTreeMap<u32, usize>,
        depth: u8,
    ) -> R<Object> {
        let items = self.heap.items(v);
        Ok(match v.kind() {
            RECORD => {
                let c = &self.program.classes[items[0].0 as usize];
                let mut attrs = Kw::new();
                for (&field, &value) in c.fields.iter().zip(&items[1..]) {
                    if value != UNSET {
                        attrs.insert(
                            self.program.symbols[field as usize].clone(),
                            self.export_one(vm, value, seen, depth + 1)?,
                        );
                    }
                }
                Instance(c.source, attrs)
            }
            LIST | TUPLE => {
                let mut xs = Vec::new();
                for &x in items {
                    xs.push(self.export_one(vm, x, seen, depth + 1)?)
                }
                Seq(if v.kind() == LIST { '[' } else { '(' }, xs)
            }
            MAP => {
                let mut pairs = Vec::new();
                for p in items.chunks_exact(2) {
                    pairs.push((
                        self.export_one(vm, p[0], seen, depth + 1)?,
                        self.export_one(vm, p[1], seen, depth + 1)?,
                    ))
                }
                Map(Table::new(pairs))
            }
            SET => Set(Members {
                entries: items
                    .iter()
                    .map(|x| {
                        Ok((
                            self.heap.set_hash(*x, 0)?,
                            self.export_one(vm, *x, seen, depth + 1)?,
                        ))
                    })
                    .collect::<R<Vec<_>>>()?,
                slots: self.heap.slots(v).iter().map(|w| w.0).collect(),
                fill: items.len(),
                finger: 0,
            }),
            _ => return Err("TypeError: unsupported result".into()),
        })
    }
    pub(super) fn wrap(&mut self, v: V) -> R<W> {
        match v {
            Nil => Ok(NIL),
            B(x) => Ok(W::boolean(x)),
            I(i) => self.heap.number(i),
            S(s) => self.heap.strings.intern(&s),
            v => self.heap.ext(v),
        }
    }
}
