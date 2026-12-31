use super::*;
use Object::*;
use V::*;
use core::cmp::Ordering;
// Module lookup must fail at import/attribute access, including probes
// which check for an optional dependency without ever calling it.
pub(crate) fn native_release(module: &str) -> Option<&'static str> {
    match module {
        "duckdb" => Some("native-subset-graphitesql"),
        "jsonschema" | "rdflib" | "cvxpy" | "pandas" | "pyarrow" | "numpy" => Some("native-subset"),
        _ => None,
    }
}
fn exported(module: &str, name: &str) -> bool {
    let names = match module {
        "base64" => "b64encode b64decode",
        "binascii" => "Error a2b_hex b2a_hex hexlify unhexlify",
        "collections" => "defaultdict deque",
        "concurrent.futures" => "ProcessPoolExecutor",
        "collections.abc" => "Awaitable Callable Iterable Iterator Mapping Sequence",
        "cvxpy" => "Variable multiply sum sum_squares square power Minimize Problem",
        "csv" => "DictReader reader writer",
        "datetime" => "date datetime timedelta timezone",
        "decimal" => "Decimal",
        "fractions" => "Fraction",
        "functools" => "reduce",
        "hashlib" => "pbkdf2_hmac sha256",
        "itertools" => "chain",
        "inspect" => "getsource signature isfunction iscoroutinefunction",
        "json" => "dump dumps load loads",
        "duckdb" => "connect",
        "jsonschema" => "validate ValidationError SchemaError",
        "math" => "ceil cos exp fabs floor gcd isfinite isnan log sin sqrt",
        "numpy" => {
            "argsort array asarray copy dot empty exp eye isfinite load log max maximum mean min minimum ogrid ones ones_like reshape save savetxt sqrt sum unique zeros zeros_like"
        }
        "numpy.linalg" => "LinAlgError lstsq norm solve",
        "os" => "chmod getcwd getenv getpid kill makedirs mkdir remove rename replace rmdir unlink",
        "os.path" => "abspath basename dirname exists isdir isfile join",
        "pandas" => {
            "DataFrame concat isna notna read_csv read_json read_parquet to_datetime to_numeric"
        }
        "pathlib" => "Path",
        "PIL.Image" => "open",
        "heapq" => "heapify heappop heappush",
        "pyarrow" => "Table bool_ field float64 int64 schema string",
        "pyarrow.parquet" => "ParquetFile read_table write_table",
        "rdflib" => "Graph",
        "random" => "choice getrandbits randint random randrange seed",
        "re" => "compile error findall fullmatch match search",
        "shutil" => "rmtree",
        "signal" => "raise_signal",
        "sqlite3" => "Error DatabaseError IntegrityError OperationalError ProgrammingError connect",
        "struct" => "calcsize error pack unpack",
        "subprocess" => "run CalledProcessError SubprocessError CompletedProcess",
        "sys" => "exit",
        "sys.stdin" => "read readline",
        "sys.stdout" | "sys.stderr" => "write",
        "time" => "monotonic time",
        "typing" => {
            "Any Awaitable Callable Dict Iterable Iterator List Mapping Optional Sequence Set Tuple Union"
        }
        "__future__" => "annotations",
        _ => return false,
    };
    names.split_ascii_whitespace().any(|s| s == name)
}
pub(crate) fn builtin(n: &str) -> bool {
    matches!(
        n,
        "print"
            | "open"
            | "input"
            | "int"
            | "float"
            | "str"
            | "bool"
            | "list"
            | "tuple"
            | "set"
            | "dict"
            | "bytes"
            | "range"
            | "map"
            | "zip"
            | "enumerate"
            | "sorted"
            | "round"
            | "sum"
            | "abs"
            | "max"
            | "min"
            | "len"
            | "any"
            | "all"
            | "reversed"
            | "isinstance"
            | "exit"
            | "type"
            | "repr"
            | "ord"
            | "chr"
            | "divmod"
            | "pow"
            | "next"
            | "iter"
            | "SystemExit"
            | "KeyboardInterrupt"
            | "Exception"
            | "BaseException"
    ) || n.ends_with("Error")
}
pub(crate) fn arg(v: &[V], i: usize) -> R<&V> {
    v.get(i).ok_or_else(|| "TypeError: missing argument".into())
}
pub(crate) fn idx(x: i64, n: usize) -> R<usize> {
    let i = if x < 0 { x + n as i64 } else { x };
    if i < 0 || i as usize >= n {
        Err("IndexError: index out of range".into())
    } else {
        Ok(i as usize)
    }
}
fn typename(vm: &Vm, x: &V) -> String {
    match x {
        Fraction(..) => "Fraction",
        Decimal(_) => "Decimal",
        Delta(_) => "timedelta",
        Range(_) => "range",
        Stamp(d) if d.is_day() => "date",
        Stamp(_) => "datetime",
        Isolated => "isolated",
        Nil => "NoneType",
        B(_) => "bool",
        F(_) => "float",
        I(_) => "int",
        S(_) => "str",
        Path(_) => "PosixPath",
        Bytes(_) => "bytes",
        Obj(i) => match &vm.arena[*i] {
            Vacant => unreachable!("released arena slot"),
            CsvWriter(..) => "writer",
            SetIter(..) => "set_iterator",
            RangeIter(..) => "range_iterator",
            Iter(..) | Until(..) => "iterator",
            Enumerate(..) => "enumerate",
            Deque(_) => "deque",
            Generator(..) => "generator",
            Hash(_) => "HASH",
            Pattern(_) => "Pattern",
            Groups(_) => "Match",
            Database(_) => "Connection",
            Cursor(_) => "Cursor",
            FrameQuery(_) => "DuckDBPyConnection",
            Picture(_) => "Image",
            Async(_) => "awaitable",
            Data(t) => t.name(),
            Grid(_) => "ndarray",
            Seq('(', _) => "tuple",
            Set(_) => "set",
            Seq(..) => "list",
            Map(_) => "dict",
            Function(_) => "function",
            Class(..) => "type",
            Instance(id, _) => match &vm.arena[*id] {
                Class(name, _) => return name.clone(),
                _ => unreachable!(),
            },
            Graph(_) => "Graph",
            TermValue(t) => t.name(),
            Signature(_) => "Signature",
            Symbol(s) => s.name(),
            Executor { .. } => "ProcessPoolExecutor",
            Completed(_) => "CompletedProcess",
            Future(_) => "Future",
            File { .. } => "TextIOWrapper",
        },
        Exc(e) => e.kind(),
        Numeric(_) => "ndarray",
        Npi(_) => "numpy.int64",
        Npf(_) => "numpy.float64",
        Dtype(_) => "numpy.dtype",
        OGrid => "numpy.lib._index_tricks_impl.OGridClass",
        Module(_) => "module",
        Builtin(_) => "type",
        Method(..) | Bound(..) => "method",
        Slice(..) => "slice",
    }
    .into()
}
fn floatstr(n: f64) -> String {
    if n.is_nan() {
        return "nan".into();
    }
    let mut s = format!("{n:?}");
    if let Some((a, b)) = s.split_once('e')
        && let Ok(i) = b.parse::<i32>()
    {
        s = format!("{a}e{i:+03}")
    }
    s
}
pub(crate) fn cmp(a: &V, b: &V) -> R<Ordering> {
    if matches!(a, Decimal(_)) || matches!(b, Decimal(_)) {
        return Ok(decimal::operand(a)?.compare(decimal::operand(b)?));
    }
    if (matches!(a, Fraction(..)) || matches!(b, Fraction(..)))
        && !matches!((a, b), (F(_), _) | (_, F(_)))
    {
        return numbers::compare(a, b);
    }
    if let (Stamp(x), Stamp(y)) = (a, b) {
        return x.compare(y);
    }
    if let (Path(x), Path(y)) = (a, b) {
        Ok(x.split('/').cmp(y.split('/')))
    } else if let (S(x), S(y)) = (a, b) {
        Ok(x.cmp(y))
    } else if let (I(x) | Npi(x), I(y) | Npi(y)) = (a, b) {
        Ok(x.cmp(y))
    } else {
        a.num()?
            .partial_cmp(&b.num()?)
            .ok_or_else(|| "ValueError: NaN ordering".into())
    }
}
impl Vm<'_> {
    // Container references are arena indices. Compare their contents in
    // order, including when used as sort keys. Self-references and very
    // deep nesting must not grow the carrier stack without bound.
    fn order(&self, a: &V, b: &V, depth: usize) -> R<Ordering> {
        if let (Obj(i), Obj(j)) = (a, b)
            && let (Seq(kind @ ('(' | '['), left), Seq(other, right)) =
                (&self.arena[*i], &self.arena[*j])
            && kind == other
        {
            if i == j {
                return Ok(Ordering::Equal);
            }
            if depth >= 16 {
                return Err("RecursionError: comparing sequences".into());
            }
            for (x, y) in left.iter().zip(right) {
                if x == y {
                    continue;
                }
                let ord = self.order(x, y, depth + 1)?;
                if !ord.is_eq() {
                    return Ok(ord);
                }
            }
            return Ok(left.len().cmp(&right.len()));
        }
        cmp(a, b)
    }
    // Tuple keys compare by element value, even when built in different
    // calls. Cloning the entire container on each lookup costs O(n) space.
    pub(crate) fn equal(&self, x: &V, y: &V, depth: usize) -> R<bool> {
        if x == y {
            return Ok(true);
        }
        if depth > 16 {
            return Err("RecursionError: comparing sequences".into());
        }
        Ok(match (x, y) {
            (Obj(a), Obj(b)) => match (&self.arena[*a], &self.arena[*b]) {
                (TermValue(u), TermValue(v)) => u == v,
                (Set(u), Set(v)) if u.len() == v.len() => {
                    for item in u.iter() {
                        if !v.contains(self, item, depth + 1)? {
                            return Ok(false);
                        }
                    }
                    true
                }
                (Map(u), Map(v)) if u.len() == v.len() => {
                    // JSON keys are strings. Index them once so that reversed
                    // insertion order need not turn into a quadratic scan.
                    if u.iter().chain(v).all(|(k, _)| matches!(k, S(_))) {
                        let mut indexed = BTreeMap::new();
                        for (k, b) in v {
                            indexed.insert(k.string()?, b);
                        }
                        for (key, a) in u {
                            let Some(b) = indexed.get(key.string()?) else {
                                return Ok(false);
                            };
                            if !self.equal(a, b, depth + 1)? {
                                return Ok(false);
                            }
                        }
                    } else {
                        limited(u.len().saturating_mul(v.len()), MAX)?;
                        'entry: for (key, a) in u {
                            for (other, b) in v {
                                if self.equal(key, other, depth + 1)? {
                                    if !self.equal(a, b, depth + 1)? {
                                        return Ok(false);
                                    }
                                    continue 'entry;
                                }
                            }
                            return Ok(false);
                        }
                    }
                    true
                }
                (Seq(l, u), Seq(r, v)) if l == r && u.len() == v.len() => {
                    for (a, b) in u.iter().zip(v) {
                        if !self.equal(a, b, depth + 1)? {
                            return Ok(false);
                        }
                    }
                    true
                }
                _ => false,
            },
            (Fraction(..), Fraction(..) | I(_) | B(_)) | (I(_) | B(_), Fraction(..)) => {
                numbers::compare(x, y)?.is_eq()
            }
            (Decimal(_), Decimal(_) | I(_)) | (I(_), Decimal(_)) => {
                decimal::operand(x)?.compare(decimal::operand(y)?).is_eq()
            }
            (I(_) | Npi(_) | B(_), I(_) | Npi(_) | B(_)) => x.int()? == y.int()?,
            (Dtype(k), other) | (other, Dtype(k)) => array::Kind::parse(other).ok() == Some(*k),
            (I(_) | Npi(_) | F(_) | Npf(_) | B(_), I(_) | Npi(_) | F(_) | Npf(_) | B(_)) => {
                x.num()? == y.num()?
            }
            _ => false,
        })
    }
    fn contains(&self, values: &[V], x: &V) -> R<bool> {
        for item in values {
            if self.equal(item, x, 0)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
    pub fn native_module(&self, n: &str) -> bool {
        matches!(
            n,
            "fractions"
                | "decimal"
                | "random"
                | "struct"
                | "binascii"
                | "itertools"
                | "inspect"
                | "functools"
                | "sqlite3"
                | "heapq"
                | "hashlib"
                | "re"
                | "PIL"
                | "PIL.Image"
                | "signal"
                | "asyncio"
                | "time"
                | "collections"
                | "collections.abc"
                | "concurrent"
                | "concurrent.futures"
                | "pyarrow"
                | "pyarrow.parquet"
                | "json"
                | "jsonschema"
                | "duckdb"
                | "base64"
                | "csv"
                | "datetime"
                | "rdflib"
                | "cvxpy"
                | "_wagent_numpy"
                | "_wagent_pandas"
                | "numpy.linalg"
                | "os"
                | "os.path"
                | "pathlib"
                | "shutil"
                | "math"
                | "subprocess"
                | "sys"
                | "__future__"
                | "typing"
        )
    }
    pub fn truth(&self, v: &V) -> bool {
        match v {
            Range(r) => r.len != 0,
            Nil => false,
            I(x) | Npi(x) | Fraction(x, _) => *x != 0,
            Decimal(x) => x.0 != 0,
            B(b) => *b,
            F(f) | Npf(f) => *f != 0.,
            S(s) => !s.is_empty(),
            Bytes(b) => !b.is_empty(),
            Obj(i) => match &self.arena[*i] {
                Seq(_, v) => !v.is_empty(),
                Deque(v) => !v.is_empty(),
                Set(v) => !v.is_empty(),
                Map(v) => !v.is_empty(),
                _ => true,
            },
            _ => true,
        }
    }
    pub fn show(&self, v: &V, repr: bool) -> R<String> {
        self.display(v, repr, 0)
    }
    fn display(&self, v: &V, repr: bool, depth: usize) -> R<String> {
        if depth > 16 {
            return Err("RecursionError: display".into());
        }
        Ok(match v {
            Numeric(_) => return Err("NotImplementedError: ndarray display".into()),
            Delta(v) => {
                let days = v.div_euclid(86400);
                let s = v.rem_euclid(86400);
                let prefix = if days == 0 {
                    String::new()
                } else {
                    format!("{days} day{}, ", if days.abs() == 1 { "" } else { "s" })
                };
                format!("{prefix}{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
            }
            Range(r) if r.step == 1 => format!("range({}, {})", r.start, r.stop),
            Range(r) => format!("range({}, {}, {})", r.start, r.stop, r.step),
            Stamp(d) if repr => d.representation(),
            Stamp(d) => d.isoformat(true)?,
            Builtin(k) if k == "datetime.timezone.utc" => {
                if repr {
                    k.clone()
                } else {
                    "UTC".into()
                }
            }
            Nil => "None".into(),
            B(b) => if *b { "True" } else { "False" }.into(),
            Decimal(x) if repr => format!("Decimal('{}')", x.decimal_string()),
            Decimal(x) => x.decimal_string(),
            Fraction(a, b) if repr => format!("Fraction({a}, {b})"),
            Fraction(a, 1) => a.to_string(),
            Fraction(a, b) => format!("{a}/{b}"),
            Npi(n) if repr => format!("np.int64({n})"),
            Npf(n) if repr => format!("np.float64({})", floatstr(*n)),
            Dtype(k) if repr => format!("dtype('{}')", k.name()),
            Dtype(k) => k.name().into(),
            Npi(n) | I(n) => n.to_string(),
            Npf(n) | F(n) => floatstr(*n),
            S(s) if repr => format!(
                "'{}'",
                s.replace('\\', "\\\\")
                    .replace('\'', "\\'")
                    .replace('\n', "\\n")
                    .replace('\t', "\\t")
                    .replace('\r', "\\r")
            ),
            S(s) => s.to_string(),
            Path(s) if repr => format!("PosixPath({})", self.show(&S(s.clone()), true)?),
            Path(s) => s.to_string(),
            Bytes(b) => {
                let mut s = String::from("b'");
                for &v in b.iter() {
                    match v {
                        10 => s += "\\n",
                        13 => s += "\\r",
                        9 => s += "\\t",
                        39 | 92 => {
                            s.push('\\');
                            s.push(v as char)
                        }
                        32..=126 => s.push(v as char),
                        _ => s += &format!("\\x{v:02x}"),
                    }
                }
                s.push('\'');
                s
            }
            Obj(i) => {
                let (l, r, pairs) = match &self.arena[*i] {
                    TermValue(t) => return t.show(self, repr),
                    Grid(g) => return g.display(),
                    Data(crate::data::Data::Frame(frame)) => return frame.preview(self),
                    Data(crate::data::Data::ParquetSchema(layout)) => return layout.render(),
                    Data(crate::data::Data::Schema(fields)) => {
                        return crate::parquet::arrow_schema(fields);
                    }
                    Data(crate::data::Data::Arrow(frame, fields)) => {
                        return crate::parquet::show_table(frame, fields);
                    }
                    Signature(s) => {
                        return Ok(if repr {
                            format!("<Signature {s}>")
                        } else {
                            s.clone()
                        });
                    }
                    Set(v) if v.is_empty() => return Ok("set()".into()),
                    Set(v) => ("{", "}", v.iter().map(|x| (x, None)).collect::<Vec<_>>()),
                    Seq(k, v) => {
                        let lr = match k {
                            '(' => ("(", if v.len() == 1 { ",)" } else { ")" }),
                            _ => ("[", "]"),
                        };
                        (lr.0, lr.1, v.iter().map(|x| (x, None)).collect::<Vec<_>>())
                    }
                    Map(v) => ("{", "}", v.iter().map(|(k, x)| (k, Some(x))).collect()),
                    _ => return Err("NotImplementedError: object representation".into()),
                };
                let mut s = String::from(l);
                for (i, (x, y)) in pairs.into_iter().enumerate() {
                    if i > 0 {
                        s += ", "
                    }
                    s += &self.display(x, true, depth + 1)?;
                    if let Some(y) = y {
                        s += ": ";
                        s += &self.display(y, true, depth + 1)?
                    }
                    limited(s.len(), MAX)?
                }
                s + r
            }
            Exc(e) => e.message(),
            Builtin(n) => format!("<class '{n}'>"),
            _ => return Err("NotImplementedError: representation".into()),
        })
    }
    pub fn format(&self, v: &V, fmt: &str) -> R<String> {
        if fmt.is_empty() || fmt == "!r" {
            return self.show(v, fmt == "!r");
        }
        if let Some(s) = fmt.strip_suffix('d') {
            let n = s.parse::<usize>().unwrap_or(0);
            limited(n, 128)?;
            return Ok(format!("{:0n$}", v.int()?));
        }
        if let Some(prec) = fmt.strip_prefix('.') {
            let n = prec
                .get(..prec.len().saturating_sub(1))
                .and_then(|s| s.parse::<usize>().ok())
                .ok_or("ValueError: format")?;
            limited(n, 64)?;
            let x = v.num()?;
            if fmt.ends_with('f') {
                return Ok(format!("{x:.n$}"));
            }
            if fmt.ends_with('e') {
                let s = format!("{x:.n$e}");
                if let Some((a, b)) = s.split_once('e')
                    && let Ok(i) = b.parse::<i32>()
                {
                    return Ok(format!("{a}e{i:+03}"));
                }
                return Ok(s);
            }
        }
        Err(format!("NotImplementedError: format {fmt}").into())
    }
    pub fn items(&self, v: &V) -> R<Vec<V>> {
        if let Range(r) = v {
            return Ok((0..r.len).filter_map(|i| r.at(i)).collect());
        }
        if let Obj(id) = v
            && let RangeIter(r, pos) = &self.arena[*id]
        {
            return Ok((pos.replace(r.len)..r.len)
                .filter_map(|i| r.at(i))
                .collect());
        }
        if let Numeric(a) = v {
            return a.values();
        }
        match v {
            Obj(i) => match &self.arena[*i] {
                File {
                    path,
                    pos,
                    mode,
                    closed,
                } => {
                    if *closed {
                        return Err("ValueError: closed file".into());
                    }
                    if !mode.starts_with('r') && !mode.contains('+') {
                        return Err("UnsupportedOperation: not readable".into());
                    }
                    let contents = self.fs.resident(path)?;
                    let tail = contents.get(pos.get()..).unwrap_or_default();
                    let mut lines = vec![];
                    for r in tail.split_inclusive(|b| *b == b'\n') {
                        limited(lines.len() + 1, ITEMS)?;
                        lines.push(if mode.contains('b') {
                            Bytes(r.into())
                        } else {
                            V::text(source_text(r)?.replace("\r\n", "\n"))
                        });
                    }
                    pos.set(contents.len());
                    return Ok(lines);
                }
                SetIter(id, n, pos) => {
                    let Set(s) = &self.arena[*id] else {
                        unreachable!()
                    };
                    let mut out = vec![];
                    while let Some(x) = s.advance(*n, pos)? {
                        out.push(x)
                    }
                    return Ok(out);
                }
                Iter(xs, pos) => return Ok(xs[pos.replace(xs.len())..].to_vec()),
                Data(t) => return t.values(),
                Grid(g) => return g.items(),

                Seq(_, a) => return Ok(a.clone()),
                Set(set) => {
                    self.unpack_set(v);
                    return Ok(set.iter().cloned().collect());
                }
                Deque(a) => return Ok(a.iter().cloned().collect()),
                Map(a) => return Ok(a.iter().map(|(k, _)| k.clone()).collect()),
                _ => {}
            },
            S(s) => {
                limited(s.len(), ITEMS)?;
                return Ok(s.chars().map(|c| V::text(c.to_string())).collect());
            }
            Bytes(b) => {
                limited(b.len(), ITEMS)?;
                return Ok(b.iter().map(|v| I(*v as i64)).collect());
            }
            _ => {}
        }
        Err("TypeError: not iterable".into())
    }
    pub fn pairs(&self, v: &V) -> R<Vec<(V, V)>> {
        if let Obj(i) = v
            && let Map(p) = &self.arena[*i]
        {
            return Ok(p.entries.clone());
        }
        Err("TypeError: expected mapping".into())
    }
    pub fn collect(&mut self, k: char, v: Vec<V>) -> R<V> {
        if k == '{' {
            let d = self.map(vec![])?;
            for pair in v.chunks_exact(2) {
                self.put(d.clone(), pair[0].clone(), pair[1].clone())?
            }
            Ok(d)
        } else if k == 's' {
            self.build_set(v, false)
        } else {
            self.alloc(Seq(k, v))
        }
    }
    pub fn put(&mut self, v: V, k: V, x: V) -> R<()> {
        if let Numeric(b) = &v {
            return b.set(self, k, x);
        }
        let i = v.id()?;
        match &self.arena[i] {
            Data(_) => self.set_column(i, k, x),
            Seq('[', a) => {
                let j = idx(k.int()?, a.len())?;
                if let Seq(_, a) = &mut self.arena[i] {
                    a[j] = x;
                }
                Ok(())
            }
            Map(p) => self.put_at(i, p.locate(self, &k)?, k, x),
            _ => Err("TypeError: unsupported item assignment".into()),
        }
    }
    fn put_at(&mut self, i: usize, slot: Slot, k: V, x: V) -> R<()> {
        match slot {
            Slot::Vacant(pos) => {
                self.charge(128)?;
                let Map(p) = &mut self.arena[i] else {
                    unreachable!()
                };
                limited(p.len() + 1, ITEMS)?;
                p.append(pos, (k, x));
                self.promote_table(i);
            }
            Slot::Found(j) => {
                let Map(p) = &mut self.arena[i] else {
                    unreachable!()
                };
                p.entries[j].1 = x;
            }
        }
        Ok(())
    }
    pub fn get(&mut self, v: V, k: V) -> R<V> {
        if let Range(r) = v {
            if let Slice(a, b, step) = k {
                return Ok(Range(r.slice(a, b, step.unwrap_or(1))?));
            }
            return r
                .at(idx(k.int()?, r.len)?)
                .ok_or_else(|| "IndexError: range index out of range".into());
        }
        if matches!(v, OGrid) {
            return self.ogrid(k);
        }
        if let Obj(i) = v
            && matches!(self.arena[i], Grid(_))
        {
            return self.grid_get(i, k);
        }
        if let Obj(i) = v
            && matches!(self.arena[i], Data(_))
        {
            return self.data_get(i, k);
        }
        if let Numeric(a) = &v {
            return a.at(self, k);
        }
        if let Obj(i) = v
            && let Map(p) = &self.arena[i]
        {
            if let Some(j) = p.locate(self, &k)?.found() {
                return Ok(p[j].1.clone());
            }
            if let Some(factory) = self.factories.get(&i).cloned() {
                let x = self.call(factory, vec![], Kw::new())?;
                self.put(v, k, x.clone())?;
                return Ok(x);
            }
            return Err("KeyError".into());
        }
        if let Slice(a, b, step) = k {
            let step = step.unwrap_or(1);
            if step == 0 {
                return Err("ValueError: slice step cannot be zero".into());
            }
            if let Bytes(buf) = &v
                && step == 1
            {
                let len = buf.len() as i64;
                let idx = |i: i64| {
                    if i < 0 {
                        (i + len).max(0) as usize
                    } else {
                        i.min(len) as usize
                    }
                };
                let x = idx(a.unwrap_or(0));
                let y = idx(b.unwrap_or(len)).max(x);
                self.charge(y - x)?;
                return Ok(Bytes(buf[x..y].into()));
            }
            let values = self.items(&v)?;
            let n = values.len() as i64;
            let pos = step > 0;
            let index = |x: i64| {
                let x = if x < 0 { x + n } else { x };
                if pos {
                    x.clamp(0, n)
                } else {
                    x.clamp(-1, n - 1)
                }
            };
            let mut i = a.map(index).unwrap_or(if pos { 0 } else { n - 1 });
            let end = b.map(index).unwrap_or(if pos { n } else { -1 });
            let mut result = vec![];
            while if pos { i < end } else { i > end } {
                result.push(values[i as usize].clone());
                i = i.saturating_add(step)
            }
            return match v {
                S(_) => Ok(V::text(
                    result
                        .iter()
                        .map(|t| t.string().unwrap_or(""))
                        .collect::<String>(),
                )),
                Bytes(_) => Ok(Bytes(
                    result.iter().map(|v| v.int().unwrap_or(0) as u8).collect(),
                )),
                Obj(i) if matches!(self.arena[i], Seq('(', _)) => self.alloc(Seq('(', result)),
                _ => self.list(result),
            };
        }
        let i = k.int()?;
        if let S(s) = &v {
            limited(s.len(), ITEMS)?;
            if s.is_ascii() {
                let j = idx(i, s.len())?;
                return Ok(V::text(&s[j..j + 1]));
            }
            let mut chars = s.chars();
            let c = if i >= 0 {
                chars.nth(i as usize)
            } else {
                chars.nth_back((i.unsigned_abs() - 1) as usize)
            };
            return c
                .map(|ch| V::text(ch.encode_utf8(&mut [0; 4])))
                .ok_or_else(|| "IndexError: index out of range".into());
        }
        if let Bytes(buf) = &v {
            return Ok(I(buf[idx(i, buf.len())?] as i64));
        }
        if let Obj(x) = v
            && let Seq(_, a) = &self.arena[x]
        {
            return Ok(a[idx(i, a.len())?].clone());
        }
        let a = self.items(&v)?;
        Ok(a[idx(i, a.len())?].clone())
    }
    fn interpolate(&mut self, template: &str, args: &V) -> R<V> {
        let values = if let Obj(i) = args
            && let Seq('(', v) = &self.arena[*i]
        {
            v.as_slice()
        } else {
            core::slice::from_ref(args)
        };
        let mut values = values.iter();
        let mut chars = template.chars().peekable();
        let mut s = String::new();
        while let Some(c) = chars.next() {
            if c != '%' {
                s.push(c);
                continue;
            }
            if chars.next_if_eq(&'%').is_some() {
                s.push('%');
                continue;
            }
            let v = values
                .next()
                .ok_or("TypeError: not enough arguments for format string")?;
            let mut spec = String::new();
            if chars.next_if_eq(&'.').is_some() {
                spec.push('.');
                while let Some(x) = chars.next_if(char::is_ascii_digit) {
                    spec.push(x);
                }
                limited(spec.len(), 4)?;
            }
            let part = match chars.next().ok_or("ValueError: incomplete format")? {
                'r' if spec.is_empty() => self.show(v, true)?,
                's' if spec.is_empty() => self.show(v, false)?,
                'd' if spec.is_empty() => v.int()?.to_string(),
                c @ ('f' | 'e') => {
                    if spec.is_empty() {
                        spec.push_str(".6")
                    }
                    spec.push(c);
                    self.format(v, &spec)?
                }
                _ => return Err("NotImplementedError: percent format".into()),
            };
            limited(s.len() + part.len(), MAX)?;
            s += &part;
        }
        if values.next().is_some() {
            return Err("TypeError: not all arguments converted".into());
        }
        limited(s.len(), MAX)?;
        self.charge(s.len())?;
        Ok(S(s.into()))
    }
    pub fn bin(&mut self, op: &str, x: V, y: V) -> R<V> {
        // Identity never invokes an operand's element-wise arithmetic.
        if matches!(op, "is" | "is not") {
            return Ok(B((x == y) ^ (op == "is not")));
        }
        if op == "|"
            && let (Obj(i), Obj(j)) = (&x, &y)
            && matches!((&self.arena[*i], &self.arena[*j]), (Set(_), Set(_)))
        {
            let out = self.copy_set(*i)?;
            self.update_set(out.id()?, &y, true)?;
            return Ok(out);
        }
        if self.symbolic(&x) || self.symbolic(&y) {
            return self.convex_bin(op, &x, &y);
        }
        if matches!(op, "<" | ">" | "==" | "!=") {
            let (left, right, method) = match op {
                "<" => (&x, &y, "__lt__"),
                ">" => (&y, &x, "__lt__"),
                _ => (&x, &y, "__eq__"),
            };
            if let Some(f) = self.special(left, method) {
                let v = self.call(f, vec![right.clone()], Kw::new())?;
                return Ok(if op == "!=" { B(!self.truth(&v)) } else { v });
            }
        }
        if op == "%"
            && let S(template) = &x
        {
            return self.interpolate(template, &y);
        }
        if let (B(l), B(r)) = (&x, &y)
            && matches!(op, "&" | "|" | "^")
        {
            return Ok(B(match op {
                "&" => l & r,
                "|" => l | r,
                _ => l ^ r,
            }));
        }
        if op == "/" && (matches!(&x, Path(_)) || matches!(&y, Path(_))) {
            return paths::joined(&x, &y);
        }
        match (&x, op, &y) {
            (Stamp(dt), "+", Delta(s)) | (Delta(s), "+", Stamp(dt)) => return dt.shift(*s),
            (Stamp(dt), "-", Delta(s)) => {
                let offset = if dt.is_day() {
                    s.div_euclid(86400)
                        .checked_mul(86400)
                        .ok_or("OverflowError: duration")?
                } else {
                    *s
                };
                return dt.shift(offset.checked_neg().ok_or("OverflowError: duration")?);
            }
            (Stamp(l), "-", Stamp(r)) => {
                l.compatible(r)?;
                return Ok(Delta(l.seconds() - r.seconds()));
            }
            _ => {}
        }
        if self.tensor(&x).is_some() || self.tensor(&y).is_some() {
            return self.grid_bin(op, &x, &y);
        }
        if self.series(&x).is_some() || self.series(&y).is_some() {
            return self.series_bin(op, &x, &y);
        }
        if matches!(&x, Numeric(_)) || matches!(&y, Numeric(_)) {
            return self.array_bin(op, &x, &y);
        }
        if (matches!(x, Decimal(_)) || matches!(y, Decimal(_)))
            && !matches!(op, "is" | "is not" | "in" | "not in")
        {
            return decimal::operand(&x)?.binary(op, decimal::operand(&y)?);
        }
        if matches!(x, Fraction(..)) || matches!(y, Fraction(..)) {
            if matches!(
                (&x, &y),
                (I(_) | B(_) | Fraction(..), I(_) | B(_) | Fraction(..))
            ) {
                match op {
                    "==" | "!=" => {
                        return Ok(B((numbers::compare(&x, &y)?.is_eq()) ^ (op == "!=")));
                    }
                    "+" | "-" | "*" | "/" => return numbers::binary(op, &x, &y),
                    _ => {}
                }
            } else if matches!((&x, &y), (F(_), _) | (_, F(_))) {
                return self.bin(op, F(x.num()?), F(y.num()?));
            }
        }
        if matches!(op, "==" | "!=") {
            return Ok(B(self.equal(&x, &y, 0)? ^ (op == "!=")));
        }
        if matches!(op, "in" | "not in") {
            let yes = if let Range(r) = y {
                r.index(&x).is_some()
            } else if let Obj(id) = y
                && matches!(
                    self.arena[id],
                    Generator(..)
                        | Iter(..)
                        | SetIter(..)
                        | RangeIter(..)
                        | Until(_)
                        | Enumerate(..)
                )
            {
                let mut values = self.iter_values(&y)?;
                let mut found = false;
                while let Some(v) = values.advance(self)? {
                    if self.equal(&x, &v, 0)? {
                        found = true;
                        break;
                    }
                }
                found
            } else if let Obj(id) = &y
                && let Map(p) = &self.arena[*id]
            {
                p.locate(self, &x)?.found().is_some()
            } else if let Obj(id) = &y
                && let Set(s) = &self.arena[*id]
            {
                s.contains(self, &x, 0)?
            } else if let S(s) = y {
                s.contains(x.string()?)
            } else {
                if let Obj(i) = &y
                    && let Seq(_, v) = &self.arena[*i]
                {
                    self.contains(v, &x)?
                } else {
                    self.contains(&self.items(&y)?, &x)?
                }
            };
            return Ok(B(yes ^ (op == "not in")));
        }
        if matches!(op, "<" | ">" | "<=" | ">=") {
            let ord = self.order(&x, &y, 0)?;
            return Ok(B(match op {
                "<" => ord.is_lt(),
                ">" => ord.is_gt(),
                "<=" => !ord.is_gt(),
                _ => !ord.is_lt(),
            }));
        }
        if op == "+" {
            match (&x, &y) {
                (Bytes(a), Bytes(b)) => {
                    let len = a.len().saturating_add(b.len());
                    limited(len, MAX)?;
                    if a.is_empty() {
                        return Ok(y);
                    }
                    if b.is_empty() {
                        return Ok(x);
                    }
                    self.charge(len)?;
                    return Ok(Bytes([&a[..], &b[..]].concat().into()));
                }
                (S(a), S(b)) => {
                    limited(a.len() + b.len(), MAX)?;
                    self.charge(a.len() + b.len())?;
                    return Ok(V::text(format!("{a}{b}")));
                }
                (Obj(a), Obj(b))
                    if let (Seq(k, u), Seq(l, v)) = (&self.arena[*a], &self.arena[*b])
                        && k == l =>
                {
                    return self.alloc(Seq(*k, [&u[..], &v[..]].concat()));
                }
                _ => {}
            }
        }
        if op == "*" {
            let (a, b) = if matches!(x, I(_) | B(_)) {
                (&y, &x)
            } else {
                (&x, &y)
            };
            if let Bytes(bytes) = a {
                let count = b.int()?.max(0) as usize;
                if bytes.is_empty() || count == 1 {
                    return Ok(a.clone());
                }
                let size = bytes.len().saturating_mul(count);
                limited(size, MAX)?;
                self.charge(size)?;
                return Ok(Bytes(bytes.repeat(count).into()));
            }
            if let S(s) = a {
                let n = b.int()?.max(0) as usize;
                limited(n, MAX)?;
                limited(n.saturating_mul(s.len()), MAX)?;
                self.charge(n * s.len())?;
                return Ok(V::text(s.repeat(n)));
            }
            if let Obj(i) = a
                && let Seq(k, v) = &self.arena[*i]
            {
                let n = b.int()?.max(0) as usize;
                limited(n, ITEMS)?;
                limited(v.len() * n, ITEMS)?;
                return self.alloc(Seq(*k, (0..n).flat_map(|_| v.iter().cloned()).collect()));
            }
        }
        if (matches!(x, Npi(_) | Npf(_)) || matches!(y, Npi(_) | Npf(_)))
            && x.num().is_ok()
            && y.num().is_ok()
        {
            if let (Ok(a), Ok(b)) = (x.int(), y.int()) {
                match op {
                    "+" => return Ok(Npi(a.wrapping_add(b))),
                    "-" => return Ok(Npi(a.wrapping_sub(b))),
                    "*" => return Ok(Npi(a.wrapping_mul(b))),
                    _ => (),
                }
            }
            let val = self.bin(op, x.python_number(), y.python_number())?;
            return Ok(match val {
                I(n) => Npi(n),
                F(x) => Npf(x),
                x => x,
            });
        }
        if let (I(a), I(b)) = (&x, &y)
            && op != "/"
            && !(op == "**" && *b < 0)
        {
            let (a, b) = (*a, *b);
            if b == 0 && matches!(op, "//" | "%") {
                return Err("ZeroDivisionError: integer division or modulo by zero".into());
            }
            return match op {
                "+" => a.checked_add(b),
                "-" => a.checked_sub(b),
                "*" => a.checked_mul(b),
                "//" => a
                    .checked_div(b)
                    .map(|n| n - i64::from((a ^ b) < 0 && a % b != 0)),
                "%" => a
                    .checked_rem(b)
                    .map(|n| if n != 0 && (n ^ b) < 0 { n + b } else { n }),
                "**" => u32::try_from(b).ok().and_then(|n| a.checked_pow(n)),
                "&" => Some(a & b),
                "|" => Some(a | b),
                "^" => Some(a ^ b),
                "<<" => u32::try_from(b).ok().and_then(|n| a.checked_shl(n)),
                ">>" => u32::try_from(b).ok().and_then(|n| a.checked_shr(n)),
                _ => return Err(format!("NotImplementedError: {op}").into()),
            }
            .map(I)
            .ok_or_else(|| "OverflowError: integer".into());
        }
        let (a, b) = (x.num()?, y.num()?);
        if b == 0. && matches!(op, "/" | "//" | "%") {
            return Err("ZeroDivisionError: division by zero".into());
        }
        Ok(F(match op {
            "+" => a + b,
            "-" => a - b,
            "*" => a * b,
            "/" => a / b,
            "//" => libm::floor(a / b),
            "%" => a - b * libm::floor(a / b),
            "**" if a == 0. && b < 0. => {
                return Err("ZeroDivisionError: zero to negative power".into());
            }
            "**" => numbers::power(a, b),
            _ => return Err(format!("NotImplementedError: {op}").into()),
        }))
    }
    pub(super) fn module_attr(&mut self, m: &str, name: &str) -> R<Option<V>> {
        if let Some(i) = self.modules.get(m) {
            return Ok(self.scopes[*i].vars.get(name).cloned());
        }
        // Private operator modules address native functions. The public
        // package globals above contain the code actually loaded from disk.
        let m = match m {
            "_wagent_numpy" => "numpy",
            "_wagent_pandas" => "pandas",
            _ => m,
        };
        if name == "__version__"
            && let Some(version) = native_release(m)
        {
            return Ok(Some(V::text(version)));
        }
        let n = format!("{m}.{name}");
        Ok(Some(match n.as_str() {
            "datetime.UTC" => Builtin("datetime.timezone.utc".into()),
            "signal.SIGINT" => I(2),
            "re.MULTILINE" | "re.M" => I(8),
            "decimal.ROUND_HALF_UP" | "decimal.ROUND_HALF_EVEN" => V::text(name),
            "re.IGNORECASE" | "re.I" => I(2),
            "re.S" | "re.DOTALL" => I(16),
            "re.X" | "re.VERBOSE" => I(64),
            "sqlite3.sqlite_version" => V::text(database::SQLITE_VERSION),
            "PIL.Image" | "numpy.linalg" | "pyarrow.parquet" | "collections.abc"
            | "concurrent.futures" => Module(n),

            "numpy.inf" => F(f64::INFINITY),
            "numpy.ogrid" => OGrid,
            "numpy.float64" | "numpy.int64" | "numpy.ndarray" => Builtin(n),
            "math.pi" => F(core::f64::consts::PI),
            "math.e" => F(core::f64::consts::E),
            "math.inf" => F(f64::INFINITY),
            "math.nan" => F(f64::NAN),
            "sys.path" => self.search.clone(),
            "sys.executable" => V::text(format!("/usr/bin/{}", self.exe)),
            "subprocess.PIPE" => I(-1),
            "subprocess.STDOUT" => I(-2),
            "subprocess.DEVNULL" => I(-3),
            "sys.argv" => self.argv.clone(),
            "sys.stdin" | "sys.stderr" | "sys.stdout" | "os.path" => Module(n),
            "os.environ" => self.map(
                self.fs
                    .env
                    .iter()
                    .map(|(k, v)| (V::text(k), V::text(v)))
                    .collect(),
            )?,
            _ if exported(m, name) => Builtin(n),
            _ => return Ok(None),
        }))
    }
    pub fn getattr(&mut self, v: V, name: &str) -> R<V> {
        if self.audit.is_none() {
            return self.attribute(v, name);
        }
        let target = self.typed(&v);
        let result = self.attribute(v, name);
        self.observed_attr(target, name, &result);
        result
    }
    fn attribute(&mut self, v: V, name: &str) -> R<V> {
        if let Exc(Exception::Called(p, _)) = &v {
            return p.attr(name, true);
        }
        if let Obj(i) = &v
            && let Completed(p) = &self.arena[*i]
        {
            return if name == "check_returncode" {
                Ok(Method(Box::new(v), name.into()))
            } else {
                p.attr(name, false)
            };
        }
        if name == "code"
            && let Exc(Exception::SystemExit(code)) = &v
        {
            return Ok(match code {
                Exit::None => Nil,
                Exit::Integer(i) => I(*i),
                Exit::Boolean(b) => B(*b),
                Exit::Message(s) => V::text(s),
            });
        }
        if let Range(r) = v {
            return Ok(match name {
                "start" => I(r.start),
                "stop" => I(r.stop),
                "step" => I(r.step),
                "count" | "index" => Method(Box::new(v), name.into()),
                _ => return Err(format!("AttributeError: range.{name}").into()),
            });
        }
        if name == "description"
            && let Obj(id) = v
            && matches!(self.arena[id], Cursor(_))
        {
            return self.cursor_description(id);
        }
        if let Obj(i) = v
            && let Symbol(s) = &self.arena[i]
        {
            return match (&**s, name) {
                (convex::Node::Variable(_, x), "value") => Ok(x.clone().unwrap_or(Nil)),
                (convex::Node::Problem { value, .. }, "value") => Ok(value.map_or(Nil, F)),
                (convex::Node::Problem { .. }, "solve") => Ok(Method(Box::new(v), name.into())),
                _ => Err(format!("AttributeError: {name}").into()),
            };
        }
        if let Obj(i) = v
            && matches!(self.arena[i], Class(..) | Instance(..))
        {
            return self.class_attr(i, name);
        }
        if let Obj(i) = &v
            && let Function(f) = &self.arena[*i]
            && name == "__name__"
        {
            return Ok(V::text(&f.decl.name));
        }
        if let Path(s) = &v
            && let Some(x) = paths::attribute(s, name)?
        {
            return Ok(x);
        }
        if let Stamp(d) = &v
            && let Some(part) = d.component(name)
        {
            return Ok(part);
        }
        if let Delta(s) = &v
            && name == "days"
        {
            return Ok(I(s.div_euclid(86400)));
        }
        if let Fraction(a, b) = v {
            return match name {
                "numerator" => Ok(I(a)),
                "denominator" => Ok(I(b)),
                _ => Err("AttributeError: Fraction".into()),
            };
        }
        if let Obj(i) = v
            && matches!(self.arena[i], Grid(_))
        {
            return self.grid_attr(i, name);
        }
        if let Obj(i) = v
            && matches!(self.arena[i], Picture(_))
        {
            return self.pic_attr(i, name);
        }
        if let Obj(i) = v
            && matches!(self.arena[i], Data(_))
        {
            return self.data_attr(i, name);
        }
        if let Builtin(ref n) = v
            && n == "datetime.timezone"
            && name == "utc"
        {
            return Ok(Builtin("datetime.timezone.utc".into()));
        }
        if let Builtin(ref n) = v
            && matches!(
                n.as_str(),
                "bytes" | "datetime.datetime" | "datetime.date" | "pyarrow.Table"
            )
        {
            return Ok(Builtin(format!("{n}.{name}")));
        }
        if let Numeric(a) = &v {
            return match name {
                "size" => Ok(I(a.size() as i64)),
                "shape" => self.array_shape(a.shape()),
                "ndim" => Ok(I(if a.cols.is_some() { 2 } else { 1 })),
                "dtype" => Ok(Dtype(a.kind())),
                _ => Ok(Method(Box::new(v), name.into())),
            };
        }
        if matches!(v, OGrid) {
            return match name {
                "sparse" => Ok(B(true)),
                _ => Err(format!("AttributeError: OGridClass.{name}").into()),
            };
        }
        if let Dtype(k) = v {
            return match name {
                "name" => Ok(V::text(k.name())),
                "type" => Ok(Builtin(format!("numpy.{}", k.name()))),
                _ => Err(format!("AttributeError: dtype.{name}").into()),
            };
        }
        if matches!(v, Npi(_) | Npf(_)) {
            return match name {
                "dtype" => Ok(Dtype(if matches!(v, Npi(_)) {
                    array::Kind::Int
                } else {
                    array::Kind::Float
                })),
                "shape" => self.array_shape(vec![]),
                "ndim" => Ok(I(0)),
                "size" => Ok(I(1)),
                "item" | "tolist" => Ok(Method(Box::new(v), name.into())),
                _ => Err(format!("AttributeError: scalar.{name}").into()),
            };
        }
        if let Module(m) = v {
            return self
                .module_attr(&m, name)?
                .ok_or_else(|| format!("AttributeError: {m}.{name}").into());
        }
        if let Builtin(k) = &v
            && name == "__name__"
        {
            return Ok(V::text(
                if k.starts_with("numpy.") || k.starts_with("subprocess.") {
                    k.rsplit('.').next().unwrap()
                } else {
                    k
                },
            ));
        }
        Ok(Method(Box::new(v), name.into()))
    }
    pub fn enter(&mut self, v: &V) -> R<(V, Option<V>)> {
        if matches!(self.arena[v.id()?], Database(None)) {
            return Err("ProgrammingError: closed SQLite handle".into());
        }
        if matches!(
            self.arena[v.id()?],
            File { .. } | Database(Some(_)) | Executor { closed: false, .. }
        ) {
            return Ok((v.clone(), None));
        }
        // Look up both methods before acquisition, including the exit
        // method that must run even if binding the target later fails.
        let enter = self
            .special(v, "__enter__")
            .ok_or("TypeError: not a context manager")?;
        let exit = self
            .special(v, "__exit__")
            .ok_or("TypeError: not a context manager")?;
        Ok((self.call(enter, vec![], Kw::new())?, Some(exit)))
    }
    pub fn exit_context(&mut self, manager: V, exit: Option<V>, flow: R<Flow>) -> R<Flow> {
        let Some(method) = exit else {
            if let Obj(id) = manager
                && matches!(self.arena[id], Database(_))
            {
                self.exit_transaction(id, flow.is_ok())?;
                return flow;
            }
            if let Obj(id) = manager
                && matches!(self.arena[id], Executor { .. })
            {
                self.shutdown_pool(id);
                return flow;
            }
            self.close(manager)?;
            return flow;
        };
        let args = if let Err(error) = &flow {
            let kind = error.kind();
            vec![Builtin(kind.into()), Exc(error.clone()), Nil]
        } else {
            vec![Nil, Nil, Nil]
        };
        let old = flow.as_ref().err().map(|e| self.exc.replace(e.clone()));
        let value = self.call(method, args, Kw::new());
        if let Some(previous) = old {
            self.exc = previous;
        }
        let result = value?;
        if flow.is_err() && self.truth(&result) && self.left > 0 && self.budget > 0 {
            Ok(Flow::Next)
        } else {
            flow
        }
    }
    pub fn close(&mut self, v: V) -> R<()> {
        if let File { path, closed, .. } = &mut self.arena[v.id()?]
            && !*closed
        {
            *closed = true;
            if self.fs.output.is_some() && self.fs.dirty.contains(path) {
                let path = path.clone();
                if !self.arena.iter().any(|o| {
                    matches!(o,File{path:p,closed:false,..} if *p==path)
                        || matches!(o,Database(Some(db)) if db.path.as_ref()==Some(&path))
                }) {
                    self.fs.closed.insert(path);
                }
            }
        }
        Ok(())
    }
    fn open(&mut self, path: &str, mode: &str) -> R<V> {
        let p = self.fs.path(path)?;
        if !matches!(
            mode,
            "r" | "rt"
                | "rb"
                | "w"
                | "wt"
                | "wb"
                | "a"
                | "at"
                | "ab"
                | "x"
                | "xb"
                | "r+"
                | "w+"
                | "a+"
                | "rb+"
                | "wb+"
        ) {
            return Err("ValueError: invalid mode".into());
        }
        if mode.starts_with('x') && self.fs.is_file(&p) {
            return Err("FileExistsError".into());
        }
        self.fs.access(
            &p,
            mode.starts_with('r') || mode.contains('+'),
            !mode.starts_with('r') || mode.contains('+'),
            !mode.starts_with('r'),
        )?;
        if mode.starts_with(['w', 'x']) || !self.fs.is_file(&p) {
            self.fs.write(&p, &[], 0, true)?
        } else {
            self.fs.restore(&p)?;
        }
        self.fs.closed.remove(&p);
        let pos = if mode.starts_with('a') {
            self.fs.files[&p].1.len()
        } else {
            0
        };
        self.alloc(File {
            path: p,
            pos: pos.into(),
            mode: mode.into(),
            closed: false,
        })
    }
    pub fn method(&mut self, v: V, n: &str, a: Vec<V>, kw: Kw) -> R<V> {
        if let Obj(i) = &v
            && let Completed(p) = &self.arena[*i]
            && n == "check_returncode"
        {
            if !a.is_empty() || !kw.is_empty() {
                return Err("TypeError: check_returncode takes no arguments".into());
            }
            return p.check(self);
        }
        if let Range(r) = v {
            if a.len() != 1 || !kw.is_empty() {
                return Err("TypeError: expected a single value".into());
            }
            let pos = r.index(&a[0]);
            return match n {
                "index" => pos
                    .map(|i| I(i as i64))
                    .ok_or_else(|| "ValueError: value is not in range".into()),
                "count" => Ok(I(i64::from(pos.is_some()))),
                _ => Err("AttributeError: unknown range method".into()),
            };
        }
        if matches!(v, Npi(_) | Npf(_)) && matches!(n, "item" | "tolist") {
            if !a.is_empty() || !kw.is_empty() {
                return Err("TypeError: scalar conversion takes no arguments".into());
            }
            return Ok(v.python_number());
        }
        if n == "reshape" && (matches!(v, Numeric(_)) || self.tensor(&v).is_some()) {
            return self.reshape(&v, &a, &kw);
        }
        if matches!(v, Numeric(_)) {
            let mut args = a;
            args.insert(0, v);
            return self.numpy(&format!("numpy.{n}"), args, kw);
        }
        if let Path(s) = &v {
            return self.path_method(s, n, a, kw);
        }
        let x = || arg(&a, 0);
        if let Decimal(value) = &v
            && n == "quantize"
            && a.len() == 1
            && kw.keys().all(|k| k == "rounding")
        {
            let up = match kw.get("rounding").map(V::string).transpose()? {
                None | Some("ROUND_HALF_EVEN") => false,
                Some("ROUND_HALF_UP") => true,
                _ => return Err("NotImplementedError: decimal rounding".into()),
            };
            return value.quantize(decimal::operand(x()?)?, up);
        }
        if let Stamp(d) = &v
            && a.is_empty()
        {
            if n == "timestamp" && kw.is_empty() {
                return d.timestamp();
            }
            if n == "isoformat" && kw.is_empty() {
                return Ok(V::text(d.isoformat(false)?));
            }
            if n == "date" && kw.is_empty() && !d.is_day() {
                return Ok(Stamp(d.as_day()));
            }
            if n == "weekday" && kw.is_empty() {
                return Ok(I(d.seconds() / 86400 % 7));
            }
            if n == "replace" {
                return d.change(kw);
            }
        }
        if let Delta(s) = &v
            && n == "total_seconds"
            && a.is_empty()
        {
            return Ok(F(*s as f64));
        }
        if let Stamp(d) = &v
            && n == "strftime"
        {
            return Ok(V::text(d.format(x()?.string()?)?));
        }
        match &v {
            Obj(i) => match &self.arena[*i] {
                Executor { .. } | Future(_) => return self.pool_method(*i, n, a, kw),
                Generator(..) if n == "close" && a.is_empty() && kw.is_empty() => {
                    self.resume_generator(*i, true)?;
                    return Ok(Nil);
                }
                Deque(q) if kw.is_empty() => {
                    if matches!(n, "append" | "appendleft") && a.len() == 1 {
                        limited(q.len() + 1, ITEMS)?;
                        self.charge(core::mem::size_of::<V>())?;
                        let Deque(q) = &mut self.arena[*i] else {
                            unreachable!()
                        };
                        if n == "appendleft" {
                            q.push_front(a[0].clone())
                        } else {
                            q.push_back(a[0].clone())
                        }
                        return Ok(Nil);
                    }
                    if a.is_empty() {
                        let Deque(q) = &mut self.arena[*i] else {
                            unreachable!()
                        };
                        let item = match n {
                            "pop" => q.pop_back(),
                            "popleft" => q.pop_front(),
                            "clear" => {
                                q.clear();
                                return Ok(Nil);
                            }
                            _ => return Err(format!("NotImplementedError: deque.{n}").into()),
                        };
                        return item.ok_or_else(|| "IndexError: pop from an empty deque".into());
                    }
                    return Err("TypeError: deque method arguments".into());
                }
                CsvWriter(file, sep) if n == "writerow" && a.len() == 1 => {
                    return self.csv_row(file.clone(), *sep, &a[0]);
                }
                FrameQuery(_) => return self.frame_method(*i, n, a, kw),
                Database(_) | Cursor(_) => return self.sql_method(*i, n, a, kw),
                Hash(_) if kw.is_empty() => return self.hash_method(*i, n, &a),
                Groups(g) if n == "group" && a.len() <= 1 && kw.is_empty() => {
                    let key = a.first().map(V::int).transpose()?.unwrap_or(0);
                    return g
                        .get(key as usize)
                        .cloned()
                        .ok_or_else(|| "IndexError: no such group".into());
                }
                Pattern(r) if a.len() == 1 && kw.is_empty() => {
                    return self.matches(&r.clone(), n, x()?.string()?);
                }
                Picture(_) => return self.pic_method(*i, n, a, kw),
                Async(_) if kw.is_empty() => return self.async_method(*i, n, a),
                Async(_) => return Err("TypeError: unexpected keyword argument".into()),
                Symbol(_) if n == "solve" && a.is_empty() && kw.is_empty() => {
                    return self.optimize(*i);
                }
                Graph(_) => return self.graph_method(*i, n, a, kw),
                Data(_) => return self.data_method(*i, n, a, kw),
                Grid(_) => {
                    return self.numpy(
                        &format!("numpy.{n}"),
                        [&[v.clone()][..], &a[..]].concat(),
                        kw,
                    );
                }
                File {
                    path,
                    pos,
                    mode,
                    closed,
                } => {
                    if *closed {
                        return Err("ValueError: I/O operation on closed file".into());
                    }
                    let path = path.clone();
                    let binary = mode.contains('b');
                    let mut offset = pos.get();
                    let ret = match n {
                        "close" => {
                            self.close(v)?;
                            return Ok(Nil);
                        }
                        "read" | "readline" | "readlines" => {
                            if !mode.starts_with('r') && !mode.contains('+') {
                                return Err("UnsupportedOperation: not readable".into());
                            }
                            let data = self.fs.resident(&path)?.get(offset..).unwrap_or_default();
                            let len = a.first().map(V::int).transpose()?.unwrap_or(-1);
                            let mut size = data.len().min(len as usize);
                            if n == "readline" {
                                size = data[..size]
                                    .iter()
                                    .position(|b| *b == 10)
                                    .map_or(size, |i| i + 1)
                            }
                            offset += size;
                            if binary {
                                Bytes(data[..size].into())
                            } else {
                                let text = source_text(&data[..size])?;
                                if n == "readlines" {
                                    self.list(text.split_inclusive('\n').map(V::text).collect())?
                                } else {
                                    V::text(text)
                                }
                            }
                        }
                        "write" => {
                            if mode.starts_with('r') && !mode.contains('+') {
                                return Err("UnsupportedOperation: not writable".into());
                            }
                            if mode.starts_with('a') {
                                offset =
                                    self.fs.files.get(&path).ok_or("FileNotFoundError")?.1.len()
                            }
                            let bytes = match x()? {
                                Bytes(b) if binary => &b[..],
                                S(s) if !binary => s.as_bytes(),
                                _ => return Err("TypeError: write".into()),
                            };
                            self.fs.write(&path, bytes, offset, false)?;
                            offset += bytes.len();
                            I(if binary {
                                bytes.len()
                            } else {
                                x()?.string()?.chars().count()
                            } as i64)
                        }
                        "tell" => I(offset as i64),
                        "flush" => Nil,
                        "seek" => {
                            offset = x()?.int()?.try_into().map_err(|_| "ValueError: seek")?;
                            I(offset as i64)
                        }
                        _ => return Err(format!("AttributeError: file.{n}").into()),
                    };
                    if let File { pos, .. } = &mut self.arena[*i] {
                        pos.set(offset)
                    }
                    return Ok(ret);
                }
                Set(_) if kw.is_empty() => match (n, a.as_slice()) {
                    ("add", [x]) => {
                        self.add_to_set(*i, x.clone())?;
                        return Ok(Nil);
                    }
                    ("copy", []) => return self.copy_set(*i),
                    ("remove" | "discard", [_]) | ("pop" | "clear", []) => {
                        return self.set_method(*i, n, a.first());
                    }
                    ("update" | "union", _) => {
                        let out = if n == "union" {
                            self.copy_set(*i)?
                        } else {
                            v.clone()
                        };
                        for q in &a {
                            self.update_set(out.id()?, q, false)?;
                        }
                        return Ok(if n == "union" { out } else { Nil });
                    }
                    _ => {}
                },
                Seq(kind, s) => match n {
                    "copy" if *kind != '(' && a.is_empty() => {
                        return self.alloc(Seq(*kind, s.clone()));
                    }
                    "reverse" if *kind == '[' && a.is_empty() => {
                        if let Seq(_, values) = &mut self.arena[*i] {
                            values.reverse()
                        }
                        return Ok(Nil);
                    }
                    "insert" if *kind == '[' && a.len() == 2 => {
                        let count = s.len() as i64;
                        limited(s.len() + 1, ITEMS)?;
                        let j = a[0].int()?;
                        let j = if j < 0 {
                            (j + count).max(0)
                        } else {
                            j.min(count)
                        };
                        self.charge(64)?;
                        if let Seq(_, b) = &mut self.arena[*i] {
                            b.insert(j as usize, a[1].clone())
                        }
                        return Ok(Nil);
                    }
                    "append" | "extend" => {
                        let vals = if n == "extend" {
                            self.items(x()?)?
                        } else {
                            vec![x()?.clone()]
                        };
                        let start = s.len();
                        limited(start + vals.len(), ITEMS)?;
                        self.charge(64 * vals.len())?;
                        if let Seq(k, b) = &mut self.arena[*i] {
                            match (*k, n) {
                                ('[', "append" | "extend") => b.extend(vals),
                                _ => return Err("AttributeError: immutable sequence".into()),
                            }
                        }
                        self.extended(*i, start);
                        return Ok(Nil);
                    }
                    "pop" | "remove" | "index" => {
                        let j = if n == "pop" {
                            idx(a.first().map(V::int).transpose()?.unwrap_or(-1), s.len())?
                        } else {
                            s.iter()
                                .position(|z| a.first() == Some(z))
                                .ok_or("ValueError: not in list")?
                        };
                        if n == "index" {
                            return Ok(I(j as i64));
                        }
                        if let Seq('[', b) = &mut self.arena[*i] {
                            let item = b.remove(j);
                            return Ok(if n == "pop" { item } else { Nil });
                        }
                    }
                    "sort" => {
                        let sorted = self.builtin("sorted", vec![v.clone()], kw)?;
                        let vals = self.items(&sorted)?;
                        if let Seq('[', b) = &mut self.arena[*i] {
                            *b = vals;
                            return Ok(Nil);
                        }
                    }
                    _ => {}
                },
                Map(p) => match n {
                    "get" | "setdefault" => {
                        let k = x()?;
                        let slot = p.locate(self, k)?;
                        if let Slot::Found(j) = slot {
                            return Ok(p[j].1.clone());
                        }
                        let d = a.get(1).cloned().unwrap_or(Nil);
                        if n == "setdefault" {
                            self.put_at(*i, slot, k.clone(), d.clone())?
                        }
                        return Ok(d);
                    }
                    "keys" | "values" => {
                        return self.list(
                            p.iter()
                                .map(|(k, v)| if n == "keys" { k } else { v }.clone())
                                .collect(),
                        );
                    }
                    "items" => {
                        let mut out = vec![];
                        for (k, x) in p.entries.clone() {
                            out.push(self.alloc(Seq('(', vec![k, x]))?)
                        }
                        return self.list(out);
                    }
                    _ => {}
                },
                _ => {}
            },
            S(s) => {
                return Ok(match n {
                    "rjust" | "ljust" if (1..=2).contains(&a.len()) => {
                        let width = usize::try_from(a[0].int()?).unwrap_or(0);
                        let fill = a.get(1).map(V::string).transpose()?.unwrap_or(" ");
                        if fill.chars().count() != 1 {
                            return Err("TypeError: expected one fill character".into());
                        }
                        let count = width.saturating_sub(s.chars().count());
                        limited(
                            count.saturating_mul(fill.len()).saturating_add(s.len()),
                            MAX,
                        )?;
                        let pad = fill.repeat(count);
                        if n == "rjust" {
                            V::text(pad + s)
                        } else {
                            V::text(s.to_string() + &pad)
                        }
                    }
                    "strip" | "lstrip" | "rstrip" => {
                        let set = a.first().map(V::string).transpose()?;
                        let f = |c: char| set.map_or_else(|| c.is_whitespace(), |v| v.contains(c));
                        V::text(match n {
                            "strip" => s.trim_matches(f),
                            "lstrip" => s.trim_start_matches(f),
                            _ => s.trim_end_matches(f),
                        })
                    }
                    "count" if (1..=3).contains(&a.len()) && kw.is_empty() => {
                        let needle = x()?.string()?;
                        let len = s.chars().count() as i64;
                        let offset = |i: i64| if i < 0 { (len + i).max(0) } else { i };
                        let start = offset(a.get(1).map(V::int).transpose()?.unwrap_or(0));
                        let end = offset(a.get(2).map(V::int).transpose()?.unwrap_or(len)).min(len);
                        if start > end {
                            I(0)
                        } else {
                            let pos =
                                |n: i64| s.char_indices().nth(n as usize).map_or(s.len(), |x| x.0);
                            I(s[pos(start)..pos(end)].matches(needle).count() as i64)
                        }
                    }
                    "find" | "index" if a.len() == 1 => {
                        let pos = s
                            .find(x()?.string()?)
                            .map(|j| s[..j].chars().count() as i64)
                            .unwrap_or(-1);
                        if pos < 0 && n == "index" {
                            return Err("ValueError: substring not found".into());
                        }
                        I(pos)
                    }
                    "lower" => V::text(s.to_lowercase()),
                    "upper" => V::text(s.to_uppercase()),
                    "replace" => {
                        let key = x()?.string()?;
                        let value = arg(&a, 1)?.string()?;
                        limited(
                            s.len()
                                .saturating_add(s.matches(key).count().saturating_mul(value.len())),
                            MAX,
                        )?;
                        V::text(s.replace(key, value))
                    }
                    "startswith" => B(s.starts_with(x()?.string()?)),
                    "endswith" => B(s.ends_with(x()?.string()?)),
                    "split" | "splitlines" => {
                        let vals = if n == "splitlines" {
                            s.lines().take(ITEMS + 1).map(V::text).collect()
                        } else if a.is_empty() {
                            s.split_whitespace().take(ITEMS + 1).map(V::text).collect()
                        } else {
                            let sep = x()?.string()?;
                            if sep.is_empty() {
                                return Err("ValueError: empty separator".into());
                            }
                            s.splitn(
                                a.get(1).map(V::int).transpose()?.map_or(ITEMS + 1, |n| {
                                    if n < 0 {
                                        ITEMS + 1
                                    } else {
                                        (n as usize + 1).min(ITEMS + 1)
                                    }
                                }),
                                sep,
                            )
                            .map(V::text)
                            .collect()
                        };
                        self.list(vals)?
                    }
                    "join" => {
                        let mut buf = String::new();
                        for (i, x) in self.consume(x()?)?.iter().enumerate() {
                            if i != 0 {
                                buf += s
                            }
                            buf += x.string()?;
                            limited(buf.len(), MAX)?
                        }
                        V::text(buf)
                    }
                    "isdigit" => B(!s.is_empty() && s.chars().all(|c| c.is_ascii_digit())),
                    "encode" => Bytes(s.as_bytes().into()),
                    _ => return Err(format!("AttributeError: str.{n}").into()),
                });
            }
            Bytes(b) if n == "find" && (1..=3).contains(&a.len()) && kw.is_empty() => {
                return binary::find(b, &a);
            }
            Bytes(b) if n == "join" && a.len() == 1 && kw.is_empty() => {
                let mut source = self.iter_values(x()?)?;
                let mut out = Vec::new();
                let mut first = true;
                while let Some(part) = source.advance(self)? {
                    self.tick()?;
                    let Bytes(bytes) = part else {
                        return Err("TypeError: expected bytes".into());
                    };
                    if !first {
                        push(&mut out, b)?
                    }
                    first = false;
                    push(&mut out, &bytes)?;
                }
                self.charge(out.len())?;
                return Ok(Bytes(out.into()));
            }
            Bytes(b) if n == "hex" && a.is_empty() => return Ok(V::text(crate::hashing::hex(b)?)),
            Bytes(b) if n == "decode" => return Ok(V::text(source_text(b)?)),
            _ => {}
        }
        Err(format!("AttributeError: {}.{n}", typename(self, &v)).into())
    }
    pub fn builtin(&mut self, n: &str, a: Vec<V>, mut kw: Kw) -> R<V> {
        let x = || arg(&a, 0);
        let y = || arg(&a, 1);
        match n.split('.').next().unwrap_or("") {
            "subprocess" if n == "subprocess.run" => return self.subprocess(a, kw),
            "pathlib" | "shutil" => return self.path_call(n, a, kw),
            "os" if matches!(
                n,
                "os.mkdir"
                    | "os.makedirs"
                    | "os.remove"
                    | "os.rmdir"
                    | "os.unlink"
                    | "os.chmod"
                    | "os.rename"
                    | "os.replace"
            ) =>
            {
                return self.path_call(n, a, kw);
            }
            "concurrent" if n == "concurrent.futures.ProcessPoolExecutor" => {
                return self.pool(a, kw);
            }
            "heapq" if kw.is_empty() => return self.heap(n, &a),
            "random" if kw.is_empty() => return self.random(n, &a),
            "inspect" => return self.inspect(n, &a, &kw),
            "struct" | "binascii" if kw.is_empty() => return self.binary_struct(n, &a),
            "re" => return self.re_call(n, a, kw),
            "hashlib" => return self.hash_call(n, a, kw),
            "rdflib" => return self.graph_call(n, a, kw),
            "cvxpy" => return self.convex_call(n, a, kw),
            "duckdb" if n == "duckdb.connect" => return self.frame_connect(a, kw),
            "sqlite3" => return self.connect(n, a, kw),
            "PIL" => return self.picture(n, a, kw),
            "os" if matches!(n, "os.getpid" | "os.kill") => return self.async_call(n, a, kw),
            "asyncio" | "signal" | "time" => return self.async_call(n, a, kw),
            "pyarrow" => return self.arrow(n, a, kw),
            "pandas" if n == "pandas.read_parquet" => return self.arrow(n, a, kw),
            "pandas" | "datetime" => return self.data_call(n, a, kw),
            "jsonschema" if n == "jsonschema.validate" => return self.validate_json(n, a, kw),
            "json" | "base64" | "csv" => return self.codec(n, a, kw),
            _ => {}
        }
        if !kw.is_empty()
            && !matches!(
                n,
                "print" | "open" | "dict" | "enumerate" | "max" | "min" | "sorted" | "os.makedirs"
            )
            && !n.starts_with("numpy.")
        {
            return Err(format!("TypeError: unsupported keyword for {n}").into());
        }
        let value = match n {
            "collections.deque" if a.len() <= 1 => {
                let mut q = alloc::collections::VecDeque::new();
                if let Some(v) = a.first() {
                    let mut values = self.iter_values(v)?;
                    while let Some(item) = values.advance(self)? {
                        limited(q.len() + 1, ITEMS)?;
                        q.push_back(item)
                    }
                }
                self.charge(q.len() * core::mem::size_of::<V>())?;
                self.alloc(Deque(q))?
            }
            "collections.defaultdict" if a.len() <= 1 => {
                let map = self.map(vec![])?;
                if let Some(factory) = a.first()
                    && *factory != Nil
                {
                    if !matches!(factory, Builtin(_) | Method(..))
                        && !matches!(factory,Obj(i) if matches!(self.arena[*i],Function(_)))
                    {
                        return Err("TypeError: first argument must be callable or None".into());
                    }
                    self.factories.insert(map.id()?, factory.clone());
                }
                map
            }
            "decimal.Decimal" if a.len() <= 1 => {
                Decimal(decimal::Number::parse(a.first().unwrap_or(&I(0)))?)
            }
            "fractions.Fraction" => return numbers::construct(&a),
            "iter" if a.len() == 2 => {
                if !matches!(&a[0], Builtin(_) | Method(..) | Bound(..))
                    && !matches!(a[0],Obj(i) if matches!(self.arena[i],Function(_)|Class(..)))
                {
                    return Err("TypeError: iter(v, w) requires a callable".into());
                }
                self.alloc(Until(Some(Box::new((a[0].clone(), a[1].clone())))))?
            }
            "iter" if a.len() == 1 => {
                if let Range(r) = x()? {
                    return self.alloc(RangeIter(*r, 0.into()));
                }
                if let Obj(i) = x()?
                    && matches!(
                        self.arena[*i],
                        Until(_)
                            | Iter(..)
                            | SetIter(..)
                            | RangeIter(..)
                            | Generator(..)
                            | Enumerate(..)
                    )
                {
                    return Ok(x()?.clone());
                }
                if let Obj(id) = x()?
                    && let Set(s) = &self.arena[*id]
                {
                    return self.alloc(SetIter(*id, s.len(), 0.into()));
                }
                self.alloc(Iter(self.items(x()?)?, core::cell::Cell::new(0)))?
            }
            "next" if a.len() <= 2 => {
                let id = x()?.id()?;
                if matches!(
                    self.arena[id],
                    Generator(..) | SetIter(..) | RangeIter(..) | Enumerate(..)
                ) {
                    return self
                        .iter_values(x()?)?
                        .advance(self)?
                        .or_else(|| a.get(1).cloned())
                        .ok_or_else(|| "StopIteration".into());
                }
                if matches!(self.arena[id], Until(_)) {
                    return self
                        .until_next(id)?
                        .or_else(|| a.get(1).cloned())
                        .ok_or("StopIteration".into());
                }
                let Iter(values, pos) = &self.arena[id] else {
                    return Err("TypeError: expected iterator".into());
                };
                if let Some(v) = values.get(pos.get()) {
                    pos.set(pos.get() + 1);
                    v.clone()
                } else {
                    a.get(1).cloned().ok_or("StopIteration")?
                }
            }
            "functools.reduce" if (2..=3).contains(&a.len()) => {
                let mut vals = self.consume(y()?)?.into_iter();
                let mut value = a
                    .get(2)
                    .cloned()
                    .or_else(|| vals.next())
                    .ok_or("TypeError: reduce of empty iterable")?;
                for v in vals {
                    value = self.call(x()?.clone(), vec![value, v], Kw::new())?
                }
                value
            }
            "itertools.chain" => {
                let mut out = vec![];
                for arg in &a {
                    out.extend(self.consume(arg)?);
                    limited(out.len(), ITEMS)?
                }
                self.alloc(Iter(out, core::cell::Cell::new(0)))?
            }
            "math.gcd" => {
                let mut g = 0;
                for arg in &a {
                    g = numbers::gcd(g, arg.int()?.unsigned_abs() as u128)
                }
                I(g.try_into().map_err(|_| "OverflowError: gcd")?)
            }
            "os.path.abspath" if a.len() == 1 => V::text(self.fs.path(x()?.filename()?)?),
            "bytes.fromhex" if a.len() == 1 => return hashing::unhex(x()?.string()?),
            op if op.starts_with("numpy.") => return self.numpy(n, a, kw),
            "print" => {
                let sep = kw.remove("sep").unwrap_or(V::text(" "));
                let end = kw.remove("end").unwrap_or(V::text("\n"));
                let mut buf = String::new();
                for (i, v) in a.iter().enumerate() {
                    if i != 0 {
                        buf += sep.string()?
                    }
                    buf += &self.str_value(v, false)?;
                    limited(buf.len(), MAX)?
                }
                buf += end.string()?;
                match kw.remove("file") {
                    None | Some(Nil) => push(&mut self.fs.out, buf.as_bytes())?,
                    Some(Module(s)) if s == "sys.stderr" => push(&mut self.fs.err, buf.as_bytes())?,
                    Some(Module(s)) if s == "sys.stdout" => push(&mut self.fs.out, buf.as_bytes())?,
                    Some(f) => {
                        self.method(f, "write", vec![V::text(buf)], Kw::new())?;
                    }
                }
                Nil
            }
            "chr" | "ord" if a.len() != 1 => {
                return Err(format!("TypeError: {n} expects exactly one argument").into());
            }
            "chr" => {
                let value = x()?.int()?;
                if !(0..=0x10ffff).contains(&value) {
                    return Err("ValueError: chr() arg not in range(0x110000)".into());
                }
                // VM strings are valid UTF-8. Never substitute a replacement
                // character for a lone surrogate.
                let c = char::from_u32(value as u32)
                    .ok_or("NotImplementedError: isolated surrogate in chr()")?;
                V::text(c.encode_utf8(&mut [0; 4]))
            }
            "ord" => I(match x()? {
                S(s) => {
                    let mut chars = s.chars();
                    match (chars.next(), chars.next()) {
                        (Some(c), None) => i64::from(c as u32),
                        _ => return Err("TypeError: ord() expected one character".into()),
                    }
                }
                Bytes(b) if b.len() == 1 => i64::from(b[0]),
                _ => return Err("TypeError: ord() expected one character".into()),
            }),
            "len" => I(match x()? {
                Range(r) => r.len,
                S(s) => s.chars().count(),
                Numeric(b) => b.len(),
                Bytes(b) => b.len(),
                Obj(i) => match &self.arena[*i] {
                    Seq(_, v) => v.len(),
                    Data(crate::data::Data::Frame(f)) => f.rows.len(),
                    Data(crate::data::Data::Series(v) | crate::data::Data::Groups(_, v)) => v.len(),
                    Data(crate::data::Data::Indexed(v)) => v.len(),
                    Map(v) => v.len(),
                    Set(v) => v.len(),
                    Deque(v) => v.len(),

                    File { .. } | Iter(..) | RangeIter(..) => {
                        return Err("TypeError: object has no len()".into());
                    }
                    _ => self.items(&Obj(*i))?.len(),
                },
                v => self.items(v)?.len(),
            } as i64),
            "str" | "repr" => V::text(if a.is_empty() {
                String::new()
            } else {
                self.str_value(x()?, n == "repr")?
            }),
            "bool" => B(a.first().is_some_and(|x| self.truth(x))),
            "int" => I(match a.first() {
                None => 0,
                Some(S(s)) => {
                    let radix = a.get(1).map(V::int).transpose()?.unwrap_or(10);
                    if !(2..=36).contains(&radix) {
                        return Err("ValueError: invalid radix".into());
                    }
                    i64::from_str_radix(s.trim(), radix as u32)
                        .map_err(|_| "ValueError: invalid literal for int()")?
                }
                Some(I(n) | Npi(n)) => *n,
                Some(v) => v.num()? as i64,
            }),
            "float" => F(match a.first() {
                None => 0.,
                Some(S(s)) => s
                    .trim()
                    .parse()
                    .map_err(|_| "ValueError: could not convert string to float")?,
                Some(v) => v.num()?,
            }),
            "type" => match x()? {
                Exc(Exception::Called(..)) => Builtin("subprocess.CalledProcessError".into()),
                Obj(id) => match &self.arena[*id] {
                    Completed(_) => Builtin("subprocess.CompletedProcess".into()),
                    Instance(class, _) => Obj(*class),
                    _ => Builtin(typename(self, x()?)),
                },
                _ => Builtin(typename(self, x()?)),
            },
            "isinstance" => B(match y()? {
                Obj(class) if matches!(self.arena[*class], Class(..)) => {
                    matches!(x()?,Obj(id) if matches!(&self.arena[*id],Instance(c,_) if c==class))
                }
                Builtin(t) if matches!(x()?, Stamp(_)) && t == "datetime.date" => true,
                Builtin(t)
                    if matches!(x()?,Stamp(d) if !d.is_day()) && t == "datetime.datetime" =>
                {
                    true
                }
                Builtin(t) if t == "subprocess.CompletedProcess" => {
                    matches!(x()?,Obj(i) if matches!(self.arena[*i],Completed(_)))
                }
                Builtin(t)
                    if matches!(
                        t.as_str(),
                        "subprocess.CalledProcessError" | "subprocess.SubprocessError"
                    ) =>
                {
                    matches!(x()?, Exc(Exception::Called(..)))
                }
                Builtin(t) if t == "numpy.ndarray" => typename(self, x()?) == "ndarray",
                Builtin(t) if t == "float" && matches!(x()?, Npf(_)) => true,
                Builtin(t) => typename(self, x()?) == *t,
                _ => self.items(y()?)?.contains(&Builtin(typename(self, x()?))),
            }),
            "set" if a.len() > 1 || !kw.is_empty() => {
                return Err("TypeError: invalid set arguments".into());
            }
            "set" if matches!(a.first(),Some(Obj(i)) if matches!(self.arena[*i],Set(_)|Map(_))) => {
                let out = self.build_set(vec![], false)?;
                self.update_set(out.id()?, &a[0], false)?;
                out
            }
            "list" | "tuple" | "set" => {
                let mut v = vec![];
                if let Some(x) = a.first() {
                    v = self.consume(x)?
                }
                self.collect(
                    match n {
                        "tuple" => '(',
                        "set" => 's',
                        _ => '[',
                    },
                    v,
                )?
            }
            "dict" => {
                if a.len() > 1 {
                    return Err("TypeError: dict expected at most one argument".into());
                }
                let d = match a.first() {
                    None => self.map(vec![])?,
                    Some(Obj(id)) if matches!(self.arena[*id], Map(_)) => {
                        self.map(self.pairs(&a[0])?)?
                    }
                    Some(seq) => {
                        let d = self.map(vec![])?;
                        let mut it = self.iter_values(seq)?;
                        while let Some(pair) = it.advance(self)? {
                            let [key, value]: [V; 2] = self
                                .consume(&pair)?
                                .try_into()
                                .map_err(|_| "ValueError: expected a pair")?;
                            self.put(d.clone(), key, value)?;
                        }
                        d
                    }
                };
                for (k, v) in kw {
                    self.put(d.clone(), V::text(k), v)?
                }
                d
            }
            "range" => Range(span::Span::from_args(&a)?),
            "reversed" if a.len() == 1 && matches!(a[0], Range(_)) => {
                let Range(r) = a[0] else { unreachable!() };
                self.alloc(RangeIter(r.slice(None, None, -1)?, 0.into()))?
            }
            "enumerate" => {
                let start = a
                    .get(1)
                    .or(kw.get("start"))
                    .map(V::int)
                    .transpose()?
                    .unwrap_or(0);
                if a.len() > 2
                    || (a.len() == 2 && !kw.is_empty())
                    || kw.keys().any(|k| k != "start")
                {
                    return Err("TypeError: enumerate arguments".into());
                }
                let source = self.iter_values(x()?)?;
                self.alloc(Enumerate(Some(source), Some(start)))?
            }
            "map" | "zip" => {
                let mut v = vec![];
                let items = a
                    .iter()
                    .skip(usize::from(n == "map"))
                    .map(|x| self.consume(x))
                    .collect::<R<Vec<_>>>()?;
                for i in 0..items.iter().map(Vec::len).min().unwrap_or(0) {
                    let row = items.iter().map(|s| s[i].clone()).collect();
                    v.push(if n == "map" {
                        self.call(x()?.clone(), row, Kw::new())?
                    } else {
                        self.alloc(Seq('(', row))?
                    })
                }
                self.list(v)?
            }
            "sum" => {
                let mut s = a.get(1).cloned().unwrap_or(I(0));
                // Python 3.12 accumulates the low-order remainder for
                // heterogeneous int/float sequences after promotion.
                let mut low = 0.;
                let mut items = self.iter_values(x()?)?;
                while let Some(v) = items.advance(self)? {
                    self.tick()?;
                    if matches!((&s, &v), (F(_), I(_) | F(_)) | (I(_), F(_))) {
                        let (x, y) = (s.num()?, v.num()?);
                        let z = x + y;
                        low += if x.abs() >= y.abs() {
                            (x - z) + y
                        } else {
                            (y - z) + x
                        };
                        s = F(z)
                    } else {
                        if low.is_finite() && low != 0. {
                            s = F(s.num()? + low)
                        }
                        low = 0.;
                        s = self.bin("+", s, v)?
                    }
                }
                if low.is_finite() && low != 0. {
                    F(s.num()? + low)
                } else {
                    s
                }
            }
            "any" | "all" => {
                let mut items = self.iter_values(x()?)?;
                let default = n == "all";
                while let Some(v) = items.advance(self)? {
                    if self.truth(&v) != default {
                        return Ok(B(!default));
                    }
                }
                B(default)
            }
            "max" | "min" | "sorted" => {
                let v = if a.len() > 1 {
                    a.clone()
                } else {
                    self.consume(x()?)?
                };
                let mut keyed = vec![];
                for z in v {
                    let k = if let Some(f) = kw.get("key") {
                        self.call(f.clone(), vec![z.clone()], Kw::new())?
                    } else {
                        z.clone()
                    };
                    keyed.push((k, z))
                }
                let rev = n == "max" || kw.get("reverse").is_some_and(|t| self.truth(t));
                let mut bad = None;
                keyed.sort_by(|(a, _), (b, _)| {
                    let o = self.order(a, b, 0).unwrap_or_else(|e| {
                        bad = Some(e);
                        Ordering::Equal
                    });
                    if rev { o.reverse() } else { o }
                });
                if let Some(e) = bad {
                    return Err(e);
                }
                if n == "sorted" {
                    self.list(keyed.into_iter().map(|(_, v)| v).collect())?
                } else {
                    keyed
                        .into_iter()
                        .next()
                        .map(|p| p.1)
                        .or_else(|| kw.remove("default"))
                        .ok_or("ValueError: empty sequence")?
                }
            }
            "abs" => match x()? {
                I(v) => I(v.checked_abs().ok_or("OverflowError")?),
                v => F(v.num()?.abs()),
            },
            "round" => {
                let f = x()?.num()?;
                if a.len() > 1 {
                    let s = libm::pow(10., y()?.num()?);
                    F(libm::rint(f * s) / s)
                } else {
                    I(libm::rint(f) as i64)
                }
            }
            "math.log" | "math.sqrt" | "math.exp" | "math.sin" | "math.cos" | "math.isfinite"
            | "math.fabs" | "math.isnan" | "math.floor" | "math.ceil" => {
                let f = x()?.num()?;
                match n {
                    "math.log" if f <= 0. => return Err("ValueError: math domain error".into()),
                    "math.log" => F(if a.len() > 1 {
                        libm::log(f) / libm::log(y()?.num()?)
                    } else {
                        libm::log(f)
                    }),
                    "math.sqrt" if f < 0. => return Err("ValueError: math domain error".into()),
                    "math.sqrt" => F(libm::sqrt(f)),
                    "math.exp" => F(libm::exp(f)),
                    "math.sin" => F(libm::sin(f)),
                    "math.cos" => F(libm::cos(f)),
                    "math.fabs" => F(f.abs()),
                    "math.isfinite" => B(f.is_finite()),
                    "math.isnan" => B(f.is_nan()),
                    "math.floor" => I(libm::floor(f) as i64),
                    _ => I(libm::ceil(f) as i64),
                }
            }
            "input" | "sys.stdin.read" | "sys.stdin.readline" => {
                if n == "input" && !a.is_empty() {
                    push(&mut self.fs.out, x()?.string()?.as_bytes())?
                }
                if n == "input" && self.fs.input.is_empty() {
                    return Err("EOFError: EOF when reading a line".into());
                }
                let len = if n == "sys.stdin.read" {
                    a.first().map(V::int).transpose()?.unwrap_or(-1) as usize
                } else {
                    self.fs
                        .input
                        .iter()
                        .position(|x| *x == 10)
                        .map_or(usize::MAX, |i| i + 1)
                };
                let data = self
                    .fs
                    .input
                    .drain(..len.min(self.fs.input.len()))
                    .collect::<Vec<_>>();
                let text = source_text(&data)?;
                V::text(if n == "input" {
                    text.trim_end_matches(['\r', '\n'])
                } else {
                    text
                })
            }
            "sys.stdout.write" | "sys.stderr.write" => {
                let s = x()?.string()?;
                push(
                    if n == "sys.stdout.write" {
                        &mut self.fs.out
                    } else {
                        &mut self.fs.err
                    },
                    s.as_bytes(),
                )?;
                I(s.chars().count() as i64)
            }
            "sys.exit" | "exit" | "SystemExit" => {
                let exit = match a.as_slice() {
                    [] | [Nil] => Exit::None,
                    [I(i)] => Exit::Integer(*i),
                    [B(b)] => Exit::Boolean(*b),
                    [value] => Exit::Message(self.show(value, false)?),
                    _ if n != "SystemExit" => {
                        return Err("TypeError: sys.exit expected at most 1 argument".into());
                    }
                    _ => {
                        let tuple = self.alloc(Seq('(', a))?;
                        Exit::Message(self.show(&tuple, false)?)
                    }
                };
                let e = Exception::SystemExit(exit);
                if n != "SystemExit" {
                    return Err(e);
                }
                Exc(e)
            }
            "open" => {
                let mode = a
                    .get(1)
                    .or(kw.get("mode"))
                    .map(V::string)
                    .transpose()?
                    .unwrap_or("r");
                if kw
                    .get("encoding")
                    .is_some_and(|e| !matches!(e.string(), Ok("utf8" | "utf-8" | "UTF-8")))
                {
                    return Err("LookupError: encoding".into());
                }
                self.open(x()?.filename()?, mode)?
            }
            "os.getcwd" => V::text(&self.fs.cwd),
            "os.getenv" => self
                .fs
                .env
                .get(x()?.string()?)
                .map(V::text)
                .unwrap_or_else(|| a.get(1).cloned().unwrap_or(Nil)),
            "os.path.exists" | "os.path.isfile" | "os.path.isdir" => {
                B(self.fs.test_entry(x()?.filename()?, n, self.paths)?)
            }
            "os.path.dirname" => V::text(
                x()?.filename()?
                    .rsplit_once('/')
                    .map_or("", |t| if t.0.is_empty() { "/" } else { t.0 }),
            ),
            "os.path.basename" => V::text(x()?.filename()?.rsplit('/').next().unwrap_or_default()),
            "os.path.join" => {
                let mut path = String::new();
                for s in &a {
                    let s = s.filename()?;
                    if s.starts_with('/') {
                        path.clear()
                    } else if !path.is_empty() && !path.ends_with('/') {
                        path.push('/')
                    }
                    path += s;
                    limited(path.len(), 4096)?
                }
                V::text(path)
            }
            xname
                if xname.ends_with("Error")
                    || matches!(xname, "Exception" | "KeyboardInterrupt") =>
            {
                Exc(if a.is_empty() {
                    n.into()
                } else {
                    format!("{n}: {}", self.show(x()?, false)?).into()
                })
            }
            _ => return Err(format!("NotImplementedError: {n}").into()),
        };
        Ok(value)
    }
}
fn source_text(b: &[u8]) -> R<&str> {
    core::str::from_utf8(b).map_err(|_| "UnicodeDecodeError".into())
}
