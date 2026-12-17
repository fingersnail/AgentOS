//! Ex window and tab state. Splitting a leaf on its parent's axis inserts a
//! sibling; splitting on the other axis creates a nested frame.
use super::*;
type Id = i64;
#[derive(Clone)]
enum Layout {
    Leaf(Id),
    Group(bool, Vec<Layout>),
}
use Layout::*;
impl Layout {
    fn split(&mut self, id: Id, new: Id, vertical: bool, after: bool) -> bool {
        match self {
            Leaf(old) if *old == id => {
                let mut pair = vec![Leaf(*old), Leaf(new)];
                if !after {
                    pair.reverse()
                }
                *self = Group(vertical, pair);
                true
            }
            Leaf(_) => false,
            Group(v, children) => {
                if vertical == *v
                    && let Some(k) = children.iter().position(|c| matches!(c,Leaf(i) if *i==id))
                {
                    children.insert(k + usize::from(after), Leaf(new));
                    return true;
                }
                children
                    .iter_mut()
                    .any(|c| c.split(id, new, vertical, after))
            }
        }
    }
    fn value(&self, h: &mut Heap) -> R<Value> {
        match self {
            Leaf(n) => h.list(vec![Str("leaf".into()), Num(*n)]),
            Group(v, c) => {
                let parts = c.iter().map(|x| x.value(h)).collect::<R<_>>()?;
                let children = h.list(parts)?;
                h.list(vec![Str(if *v { "row" } else { "col" }.into()), children])
            }
        }
    }
    fn rects(&self, x: i64, y: i64, w: i64, h: i64, r: &mut Vec<(Id, i64, i64)>) {
        match self {
            Leaf(n) => r.push((*n, x, y)),
            Group(v, c) => {
                let n = c.len() as i64;
                let size = if *v { w } else { h };
                let pos = |i: i64| (size * i + n - 1) / n;
                for (i, f) in c.iter().enumerate() {
                    let start = pos(i as i64);
                    let span = pos(i as i64 + 1) - start;
                    if *v {
                        f.rects(x + start, y, span, h, r)
                    } else {
                        f.rects(x, y + start, w, span, r)
                    }
                }
            }
        }
    }
}
struct Tab {
    root: Layout,
    active: Id,
    prev: Id,
}
impl Tab {
    fn new(id: Id) -> Self {
        Self {
            root: Leaf(id),
            active: id,
            prev: id,
        }
    }
    fn order(&self) -> Vec<Id> {
        let mut c = Vec::new();
        self.root.rects(1, 1, 81, 23, &mut c);
        c.iter().map(|x| x.0).collect()
    }
    fn focus(&mut self, n: Id) {
        if self.active != n {
            self.prev = self.active;
            self.active = n
        }
    }
}
pub(super) struct Windows {
    tabs: Vec<Tab>,
    tab: usize,
    windows: Map<Id, Id>,
    buffers: Map<Id, String>,
    next: Id,
    pub(super) values: Map<Id, Vec<u8>>,
}
impl Windows {
    pub(super) fn new() -> Self {
        Self {
            tabs: vec![Tab::new(1000)],
            tab: 0,
            windows: Map::from([(1000, 1)]),
            buffers: Map::from([(1, String::new())]),
            next: 1001,
            values: Map::new(),
        }
    }
    fn tab(&self) -> &Tab {
        &self.tabs[self.tab]
    }
    pub(super) fn ids(&self) -> Vec<Id> {
        self.tab().order()
    }
    pub(super) fn buffer(&self) -> Id {
        self.windows[&self.tab().active]
    }
    pub(super) fn name(&self) -> &str {
        &self.buffers[&self.buffer()]
    }
    pub(super) fn edit(&mut self, fs: &Fs, name: &str) -> R<()> {
        let id = self.tab().active;
        if !name.is_empty() {
            let p = fs.path(name)?;
            if let Some((b, _)) = self
                .buffers
                .iter()
                .find(|(_, n)| !n.is_empty() && fs.path(n).is_ok_and(|x| x == p))
            {
                self.windows.insert(id, *b);
                return Ok(());
            }
        }
        let b = if self.name().is_empty()
            && self
                .windows
                .values()
                .filter(|x| **x == self.buffer())
                .count()
                == 1
        {
            self.buffer()
        } else {
            self.buffers.len() as i64 + 1
        };
        check(b < 512, "buffer limit")?;
        self.buffers.insert(b, name.into());
        self.windows.insert(id, b);
        Ok(())
    }
    // :buffer selects existing buffers. Do not send unmatched names to
    // :edit, which would create a new buffer even on a failed lookup.
    pub(super) fn select(&mut self, arg: &str, alternate: &str) -> R<()> {
        if arg.is_empty() {
            return Ok(());
        }
        let target = if arg.bytes().all(|c| c.is_ascii_digit()) {
            let id = arg.parse::<Id>().map_err(|_| "buffer number overflow")?;
            check(id != 0, "E939: Positive count required")?;
            if !self.buffers.contains_key(&id) {
                return Err(format!("E86: Buffer {id} does not exist"));
            }
            id
        } else {
            let query = if arg == "#" {
                check(
                    !alternate.is_empty(),
                    "E194: No alternate file name to substitute for '#'",
                )?;
                alternate
            } else {
                check(
                    !arg.contains(['*', '?', '[', ']']),
                    "unsupported buffer pattern",
                )?;
                arg
            };
            // Vim disambiguates a literal fragment by anchoring it first
            // at both ends, then the start, then the end of the file name.
            let mut best = None;
            let mut ambiguous = false;
            for (&id, name) in &self.buffers {
                let rank = if name == query {
                    0
                } else if arg == "#" {
                    continue;
                } else if name.starts_with(query) {
                    1
                } else if name.ends_with(query) {
                    2
                } else if name.contains(query) {
                    3
                } else {
                    continue;
                };
                match best {
                    Some((score, _)) if rank > score => {}
                    Some((score, _)) if rank == score => ambiguous = true,
                    _ => {
                        best = Some((rank, id));
                        ambiguous = false;
                    }
                }
            }
            if ambiguous {
                return Err(format!("E93: More than one match for {query}"));
            }
            best.ok_or_else(|| format!("E94: No matching buffer for {query}"))?
                .1
        };
        let current = self.buffer();
        if target != current
            && self.values.contains_key(&current)
            && self.windows.values().filter(|&&id| id == current).count() == 1
        {
            return Err("E37: No write since last change".into());
        }
        self.windows.insert(self.tab().active, target);
        Ok(())
    }
    pub(super) fn split(&mut self, vertical: bool, after: bool, tab: bool) -> R<()> {
        check(self.windows.len() < 64, "window limit")?;
        let n = self.next;
        self.next += 1;
        if tab {
            let buf = self.buffers.len() as i64 + 1;
            self.buffers.insert(buf, String::new());
            self.windows.insert(n, buf);
            self.tab += 1;
            self.tabs.insert(self.tab, Tab::new(n))
        } else {
            self.windows.insert(n, self.buffer());
            let t = &mut self.tabs[self.tab];
            check(t.root.split(t.active, n, vertical, after), "window missing")?;
            t.focus(n)
        }
        Ok(())
    }
    pub(super) fn go(&mut self, id: Id) -> bool {
        for (i, t) in self.tabs.iter_mut().enumerate() {
            if t.order().contains(&id) {
                self.tab = i;
                t.focus(id);
                return true;
            }
        }
        false
    }
    pub(super) fn next(&mut self, s: &str) -> R<()> {
        let k = if s.is_empty() {
            (self.tab + 1) % self.tabs.len() + 1
        } else {
            s.parse().map_err(|_| "expected tab number")?
        };
        check(k > 0 && k <= self.tabs.len(), "tab out of range")?;
        self.tab = k - 1;
        Ok(())
    }
    pub(super) fn move_win(&mut self, cmd: &str) -> R<()> {
        let t = &mut self.tabs[self.tab];
        let mut rects = vec![];
        t.root.rects(1, 1, 81, 23, &mut rects);
        let i = rects
            .iter()
            .position(|r| r.0 == t.active)
            .ok_or("window missing")?;
        let (_, x, y) = rects[i];
        let n = match cmd {
            "t" => rects[0].0,
            "p" => t.prev,
            "w" => rects[(i + 1) % rects.len()].0,
            "b" => rects.last().unwrap().0,
            "h" | "l" | "j" | "k" => {
                let dist = |a: i64, b: i64| match cmd {
                    "l" => (a - x, (b - y).abs()),
                    "h" => (x - a, (b - y).abs()),
                    "j" => (b - y, (a - x).abs()),
                    _ => (y - b, (a - x).abs()),
                };
                rects
                    .iter()
                    .filter(|r| dist(r.1, r.2).0 > 0)
                    .min_by_key(|r| dist(r.1, r.2))
                    .map_or(t.active, |r| r.0)
            }
            _ => return Err("unsupported wincmd".into()),
        };
        t.focus(n);
        Ok(())
    }
    pub(super) fn call(&mut self, h: &mut Heap, name: &str, args: &[Value]) -> R<Value> {
        let first = args.first();
        let arg = || first.ok_or_else(|| String::from("missing argument"))?.int();
        let t = self.tab();
        let tab = || -> R<Option<&Tab>> {
            if first.is_none() {
                Ok(Some(t))
            } else {
                Ok(arg()?
                    .checked_sub(1)
                    .and_then(|n| self.tabs.get(n as usize)))
            }
        };
        let window = || -> R<Id> {
            let id = arg()?;
            Ok(if id == 0 {
                t.active
            } else if id >= 1000 {
                id
            } else if id > 0 {
                t.order().get(id as usize - 1).copied().unwrap_or(-1)
            } else {
                -1
            })
        };
        match name {
            "tabpagenr" => Ok(Num(if first.is_some() {
                self.tabs.len()
            } else {
                self.tab + 1
            } as i64)),
            "winnr" => Ok(Num(if first.is_some() {
                t.order().len()
            } else {
                t.order()
                    .iter()
                    .position(|x| *x == t.active)
                    .unwrap_or_default()
                    + 1
            } as i64)),
            "win_getid" => Ok(Num(if first.is_none() { t.active } else { window()? })),
            "win_gotoid" => Ok(Num(i64::from(self.go(arg()?)))),
            "winlayout" => {
                if let Some(tab) = tab()? {
                    tab.root.value(h)
                } else {
                    h.list(vec![])
                }
            }
            "winbufnr" => Ok(Num(*self.windows.get(&window()?).unwrap_or(&-1))),
            "bufname" => Ok(Str(self
                .buffers
                .get(&if first.is_none() {
                    self.buffer()
                } else {
                    arg()?
                })
                .cloned()
                .unwrap_or_default())),
            "win_screenpos" => {
                let mut rects = vec![];
                let id = window()?;
                t.root.rects(
                    1,
                    if self.tabs.len() > 1 { 2 } else { 1 },
                    81,
                    23,
                    &mut rects,
                );
                let (_, x, y) = rects.into_iter().find(|r| r.0 == id).unwrap_or((0, 0, 0));
                h.list(vec![Num(y), Num(x)])
            }
            "gettabinfo" => {
                let mut values = vec![];
                for (i, tab) in self.tabs.iter().enumerate() {
                    if first.is_some() && arg()? != i as i64 + 1 {
                        continue;
                    }
                    let windows = h.list(tab.order().into_iter().map(Num).collect())?;
                    let vars = h.dict(Map::new())?;
                    values.push(h.dict(Map::from([
                        ("tabnr".into(), Num(i as i64 + 1)),
                        ("windows".into(), windows),
                        ("variables".into(), vars),
                    ]))?)
                }
                h.list(values)
            }
            "getwininfo" => {
                let mut records = vec![];
                for (i, tab) in self.tabs.iter().enumerate() {
                    for (j, id) in tab.order().into_iter().enumerate() {
                        if first.is_some() && id != arg()? {
                            continue;
                        }
                        records.push(h.dict(Map::from([
                            ("winid".into(), Num(id)),
                            ("winnr".into(), Num(j as i64 + 1)),
                            ("bufnr".into(), Num(self.windows[&id])),
                            ("tabnr".into(), Num(i as i64 + 1)),
                        ]))?)
                    }
                }
                h.list(records)
            }
            _ => Err(format!("unknown function {name}")),
        }
    }
}
