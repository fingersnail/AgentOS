//! Native column and date operators. Labels are ordered and distinct, and
//! all materialised columns of a table always have the same length.
use super::*;
use crate::builtins::{arg, cmp};
use crate::codec::csv_rows;
use Object::{Data as D, Map, Seq};
use V::*;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Day,
    Naive,
    Utc,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Date([u32; 6], Kind);
fn utc(tz: &V) -> bool {
    matches!(tz,Builtin(k) if k=="datetime.timezone.utc")
}
impl Date {
    pub fn is_day(&self) -> bool {
        self.1 == Kind::Day
    }
    pub fn as_day(&self) -> Self {
        let mut date = self.clone();
        date.0[3..].fill(0);
        date.1 = Kind::Day;
        date
    }
    pub fn compatible(&self, other: &Self) -> R<()> {
        if self.1 != other.1 {
            return Err("TypeError: incompatible date or timezone".into());
        }
        Ok(())
    }
    pub fn compare(&self, other: &Self) -> R<core::cmp::Ordering> {
        self.compatible(other)?;
        Ok(self.0.cmp(&other.0))
    }
    pub fn isoformat(&self, space: bool) -> R<String> {
        if self.is_day() {
            return self.format("%Y-%m-%d");
        }
        let mut text = self.format(if space {
            "%Y-%m-%d %H:%M:%S"
        } else {
            "%Y-%m-%dT%H:%M:%S"
        })?;
        if self.1 == Kind::Utc {
            text.push_str("+00:00")
        }
        Ok(text)
    }
    pub fn representation(&self) -> String {
        let [year, month, day, h, m, s] = self.0;
        if self.is_day() {
            return format!("datetime.date({year}, {month}, {day})");
        }
        let mut text = format!("datetime.datetime({year}, {month}, {day}, {h}, {m}");
        if s != 0 {
            text += &format!(", {s}")
        }
        if self.1 == Kind::Utc {
            text += ", tzinfo=datetime.timezone.utc"
        }
        text.push(')');
        text
    }
    fn epoch() -> Self {
        Self([1970, 1, 1, 0, 0, 0], Kind::Utc)
    }
    pub fn timestamp(&self) -> R<V> {
        if self.1 != Kind::Utc {
            return Err("NotImplementedError: UTC datetime required".into());
        }
        Ok(F((self.seconds() - Self::epoch().seconds()) as f64))
    }
    pub(super) fn iso(text: &str, day: bool) -> R<Self> {
        // ISO constructors are stricter than the table reader. In
        // particular, never discard a numeric offset to make a naive date.
        let bad = "ValueError: invalid ISO date";
        if !text.is_ascii() || text.trim() != text {
            return Err(bad.into());
        }
        let input = text
            .strip_suffix('Z')
            .or_else(|| text.strip_suffix("+00:00"));
        let s = input.unwrap_or(text);
        if s.len() == 10 && input.is_none() {
            let date = Self::parse(s, Some("%Y-%m-%d"))?;
            return Ok(if day { date.as_day() } else { date });
        }
        if day || s.len() < 19 {
            return Err(bad.into());
        }
        if s.len() > 19 && matches!(s.as_bytes()[19], b'+' | b'-' | b'.') {
            return Err("NotImplementedError: offset or fractional ISO time".into());
        }
        let pattern = match s.as_bytes()[10] {
            b'T' => "%Y-%m-%dT%H:%M:%S",
            b' ' => "%Y-%m-%d %H:%M:%S",
            _ => return Err(bad.into()),
        };
        if s.len() != 19 {
            return Err(bad.into());
        }
        let mut dt = Self::parse(s, Some(pattern))?;
        if input.is_some() {
            dt.1 = Kind::Utc
        }
        Ok(dt)
    }
    pub fn component(&self, key: &str) -> Option<V> {
        if key == "tzinfo" && !self.is_day() {
            return Some(if self.1 == Kind::Utc {
                Builtin("datetime.timezone.utc".into())
            } else {
                Nil
            });
        }
        if self.is_day() && matches!(key, "hour" | "minute" | "second" | "tzinfo") {
            return None;
        }
        ["year", "month", "day", "hour", "minute", "second"]
            .iter()
            .position(|s| *s == key)
            .map(|i| I(self.0[i] as i64))
    }
    // Count days from the Monday at the start of year 1 in the proleptic
    // Gregorian calendar. One leap day is suppressed in three centuries
    // out of every four, including for dates before 1582.
    fn first(year: i64) -> i64 {
        let y = year - 1;
        y * 365 + y / 4 - y / 100 + y / 400
    }
    pub fn seconds(&self) -> i64 {
        let [year, m, d, h, min, s] = self.0.map(i64::from);
        let mut days = Self::first(year)
            + [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334][m as usize - 1]
            + d
            - 1;
        if m > 2 && Self::first(year + 1) - Self::first(year) == 366 {
            days += 1
        }
        days * 86400 + h * 3600 + min * 60 + s
    }
    pub fn shift(&self, seconds: i64) -> R<V> {
        let total = self
            .seconds()
            .checked_add(seconds)
            .ok_or("OverflowError: date")?;
        if !(0..Self::first(10000) * 86400).contains(&total) {
            return Err("OverflowError: date".into());
        }
        let (mut y, mut hi) = (1, 10000);
        while y + 1 < hi {
            let mid = (hi + y) / 2;
            if Self::first(mid) <= total / 86400 {
                y = mid
            } else {
                hi = mid
            }
        }
        let mut date = Self([y as u32, 1, 1, 0, 0, 0], self.1);
        for month in (1..=12).rev() {
            date.0[1] = month;
            if date.seconds() <= total {
                break;
            }
        }
        let rem = (total - date.seconds()) as u32;
        date.0[2] = 1 + rem / 86400;
        date.0[3] = rem / 3600 % 24;
        date.0[4] = rem / 60 % 60;
        date.0[5] = rem % 60;
        Ok(Stamp(if self.is_day() { date.as_day() } else { date }))
    }
    pub fn change(&self, kw: Kw) -> R<V> {
        let mut date = self.0;
        let mut kind = self.1;
        for (k, v) in kw {
            if self.is_day() && !matches!(k.as_str(), "year" | "month" | "day") {
                return Err("TypeError: invalid date argument".into());
            }
            if k == "tzinfo" {
                kind = if utc(&v) {
                    Kind::Utc
                } else if v == Nil {
                    Kind::Naive
                } else {
                    return Err("NotImplementedError: timezone".into());
                };
                continue;
            }
            if k == "microsecond" && v.int()? == 0 {
                continue;
            }
            let i = ["year", "month", "day", "hour", "minute", "second"]
                .iter()
                .position(|s| *s == k)
                .ok_or("NotImplementedError: date field")?;
            date[i] = u32::try_from(v.int()?).map_err(|_| "ValueError: date field")?
        }
        let mut dt = Self::checked(date)?;
        dt.1 = kind;
        Ok(Stamp(dt))
    }
    fn checked(a: [u32; 6]) -> R<Self> {
        let [y, m, d, h, i, s] = a;
        let max = match m {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 => 28 + u32::from(y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)),
            _ => 0,
        };
        if !(1..10000).contains(&y) || d == 0 || d > max || h >= 24 || i >= 60 || s >= 60 {
            return Err("ValueError: date out of range".into());
        }
        Ok(Self(a, Kind::Naive))
    }
    fn parse(s: &str, fmt: Option<&str>) -> R<Self> {
        let s = s.trim();
        let Some(fmt) = fmt else {
            for f in [
                "%Y-%m-%d",
                "%Y-%m-%d %H:%M:%S",
                "%Y-%m-%dT%H:%M:%S",
                "%m/%d/%Y",
                "%Y/%m/%d",
                "%m-%d-%Y",
            ] {
                if let Ok(d) = Self::parse(s, Some(f)) {
                    return Ok(d);
                }
            }
            return Err("ValueError: invalid date".into());
        };
        let mut a = [1900, 1, 1, 0, 0, 0];
        let mut chars = fmt.chars();
        let mut rest = s;
        while let Some(c) = chars.next() {
            if c != '%' {
                rest = rest
                    .strip_prefix(c)
                    .ok_or("ValueError: date format mismatch")?;
                continue;
            }
            let code = chars.next().ok_or("ValueError: incomplete directive")?;
            let j = "YmdHMS"
                .find(code)
                .ok_or("NotImplementedError: date directive")?;
            let n = rest
                .bytes()
                .take(if j == 0 { 4 } else { 2 })
                .take_while(u8::is_ascii_digit)
                .count();
            if n == 0 || j == 0 && n < 4 {
                return Err("ValueError: date format mismatch".into());
            }
            a[j] = rest[..n].parse().map_err(|_| "ValueError: date part")?;
            rest = &rest[n..];
        }
        if !rest.is_empty() {
            return Err("ValueError: unconverted date data".into());
        }
        Self::checked(a)
    }
    pub fn format(&self, fmt: &str) -> R<String> {
        let mut chars = fmt.chars();
        let mut s = String::new();
        while let Some(c) = chars.next() {
            if c != '%' {
                s.push(c);
                continue;
            }
            let x = chars.next().ok_or("ValueError: incomplete directive")?;
            if x == '%' {
                s.push('%');
                continue;
            }
            if matches!(x, 'z' | 'Z') {
                if self.1 == Kind::Utc {
                    s += if x == 'z' { "+0000" } else { "UTC" }
                }
                limited(s.len(), MAX)?;
                continue;
            }
            let i = "YmdHMS"
                .find(x)
                .ok_or("NotImplementedError: date directive")?;
            s += &format!("{:0w$}", self.0[i], w = if i == 0 { 4 } else { 2 });
            limited(s.len(), MAX)?;
        }
        Ok(s)
    }
}
#[derive(Clone, Default)]
pub struct Frame {
    pub cols: Vec<String>,
    pub rows: Vec<Vec<V>>,
}
impl Frame {
    // Compact, index-bearing previews for scalar columns. Large tables
    // must be sliced explicitly, rather than silently clipping output.
    pub(super) fn preview(&self, vm: &Vm<'_>) -> R<String> {
        if self.rows.is_empty() || self.cols.is_empty() {
            return Ok(format!(
                "Empty DataFrame\nColumns: [{}]\nIndex: []",
                self.cols.join(", ")
            ));
        }
        if self.rows.len() > 60 {
            return Err("NotImplementedError: truncated DataFrame display".into());
        }
        // Separate the inter-column space from padding inside a field.
        // Numeric labels reserve a sign position. Text labels do not, even
        // when wider than every value in the displayed slice.
        let mut columns = vec![(0usize, true); self.cols.len()];
        let mut rendered = Vec::with_capacity(self.rows.len());
        let mut total = 0;
        for row in &self.rows {
            let mut cells = Vec::with_capacity(row.len());
            for (j, v) in row.iter().enumerate() {
                let val = match v {
                    Nil => "NaN".into(),
                    S(s) => s.replace('\n', "\\n").replace('\t', "\\t"),
                    I(_) | F(_) | Stamp(_) | B(_) => vm.show(v, false)?,
                    _ => return Err("NotImplementedError: nested frame display".into()),
                };
                total += val.len();
                limited(total, MAX)?;
                let (width, numeric) = &mut columns[j];
                *numeric &= matches!(v, I(_) | F(_) | B(_));
                let pad = match v {
                    I(n) => *n >= 0,
                    F(n) => !n.is_sign_negative(),
                    Stamp(_) => false,
                    _ => true,
                };
                *width = (*width).max(val.chars().count() + usize::from(pad));
                cells.push(val);
            }
            rendered.push(cells)
        }
        let widths = columns
            .into_iter()
            .zip(&self.cols)
            .map(|((width, numeric), label)| {
                width.max(label.chars().count() + usize::from(numeric))
            })
            .collect::<Vec<_>>();
        let index = (self.rows.len() - 1).to_string().len();
        let line = widths.iter().sum::<usize>() + widths.len() + index + 1;
        limited(line.saturating_mul(self.rows.len() + 1), MAX)?;
        let mut text = " ".repeat(index);
        for (j, label) in self.cols.iter().enumerate() {
            text.push_str(&format!(" {label:>width$}", width = widths[j]));
        }
        for (i, row) in rendered.iter().enumerate() {
            text.push_str(&format!("\n{i:<index$}"));
            for (j, value) in row.iter().enumerate() {
                text.push_str(&format!(" {value:>width$}", width = widths[j]));
            }
        }
        limited(text.len(), MAX)?;
        Ok(text)
    }
    pub(super) fn pos(&self, n: &str) -> R<usize> {
        self.cols
            .iter()
            .position(|k| k == n)
            .ok_or_else(|| format!("KeyError: {n}").into())
    }
    pub(super) fn check(&self) -> R<()> {
        limited(
            self.rows.len().saturating_mul(self.cols.len().max(1)),
            ITEMS,
        )?;
        if self.rows.iter().any(|r| r.len() != self.cols.len())
            || self.cols.iter().collect::<BTreeSet<_>>().len() != self.cols.len()
        {
            return Err("ValueError: invalid frame shape or duplicate labels".into());
        }
        Ok(())
    }
    fn read_csv(text: &str, sep: char) -> R<Self> {
        let mut lines = csv_rows(text, sep)?
            .into_iter()
            .filter(|r| r.len() != 1 || !r[0].is_empty());
        let cols = lines.next().ok_or("EmptyDataError")?;
        let mut rows = vec![];
        for fields in lines {
            if fields.len() != cols.len() {
                return Err("ParserError: wrong number of columns".into());
            }
            rows.push(
                fields
                    .into_iter()
                    .map(|s| {
                        if matches!(s.as_str(), "" | "NA" | "NaN" | "N/A" | "NULL" | "null") {
                            Nil
                        } else {
                            V::text(s)
                        }
                    })
                    .collect::<Vec<_>>(),
            )
        }
        for i in 0..cols.len() {
            let values = rows.iter().filter_map(|r| r[i].string().ok());
            let integer = values.clone().all(|v| v.trim().parse::<i64>().is_ok())
                && rows.iter().all(|r| r[i] != Nil);
            let numeric = values.clone().all(|v| v.trim().parse::<f64>().is_ok());
            if !numeric {
                continue;
            }
            for row in &mut rows {
                if let S(s) = &row[i] {
                    row[i] = if integer {
                        I(s.trim().parse().unwrap())
                    } else {
                        F(s.trim().parse().unwrap())
                    }
                }
            }
        }
        Ok(Self { cols, rows })
    }
    fn merge(&self, right: &Self, keys: &[String]) -> R<Self> {
        if keys.is_empty() {
            return Err("ValueError: no keys".into());
        }
        let join = keys
            .iter()
            .map(|k| Ok((self.pos(k)?, right.pos(k)?)))
            .collect::<R<Vec<_>>>()?;
        let mut cols = self.cols.clone();
        for c in &mut cols {
            if !keys.contains(c) && right.cols.contains(c) {
                *c += "_x"
            }
        }
        let mut append = vec![];
        for (i, c) in right.cols.iter().enumerate() {
            if !keys.contains(c) {
                cols.push(if self.cols.contains(c) {
                    format!("{c}_y")
                } else {
                    c.clone()
                });
                append.push(i)
            }
        }
        limited(self.rows.len() * right.rows.len(), 8 * MAX)?;
        let mut rows = vec![];
        for a in &self.rows {
            for b in &right.rows {
                if join.iter().all(|(i, j)| a[*i] == b[*j]) {
                    limited((rows.len() + 1) * cols.len(), ITEMS)?;
                    let mut row = a.clone();
                    row.extend(append.iter().map(|&j| b[j].clone()));
                    rows.push(row)
                }
            }
        }
        Ok(Self { cols, rows })
    }
}
#[derive(Clone)]
pub enum Data {
    Schema(crate::parquet::Schema),
    Arrow(Frame, crate::parquet::Schema),
    ParquetFile(usize, Rc<crate::parquet::Layout>),
    ParquetSchema(Rc<crate::parquet::Layout>),
    Frame(Frame),
    Series(Vec<V>),
    // Groups retain ordered (label, table/column) pairs. Selecting a
    // column preserves the key and row order for each callback.
    Groups(Option<Vec<String>>, Vec<V>),
    Indexed(Vec<(V, V)>),
    Iloc(usize),
}
impl Data {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Schema(_) => "Schema",
            Self::Arrow(..) => "Table",
            Self::ParquetFile(..) => "ParquetFile",
            Self::ParquetSchema(_) => "ParquetSchema",
            Self::Frame(_) => "DataFrame",
            Self::Series(_) | Self::Indexed(_) => "Series",
            Self::Groups(Some(_), _) => "DataFrameGroupBy",
            Self::Groups(None, _) => "SeriesGroupBy",
            Self::Iloc(_) => "iloc",
        }
    }
    pub fn values(&self) -> R<Vec<V>> {
        match self {
            Self::Frame(f) => Ok(f.cols.iter().map(V::text).collect()),
            Self::Series(v) | Self::Groups(_, v) => Ok(v.clone()),
            Self::Indexed(v) => Ok(v.iter().map(|(_, val)| val.clone()).collect()),
            _ => Err("TypeError: not iterable".into()),
        }
    }
}
fn na(x: &V) -> bool {
    matches!(x, Nil) || matches!(x,F(n) if n.is_nan())
}
fn number(v: &V) -> R<V> {
    match v {
        Nil | I(_) | F(_) => Ok(v.clone()),
        S(s) => s
            .trim()
            .parse::<i64>()
            .map(I)
            .or_else(|_| s.trim().parse::<f64>().map(F))
            .map_err(|_| "ValueError: not numeric".into()),
        _ => Err("TypeError: not numeric".into()),
    }
}
impl Vm<'_> {
    fn labels(&self, v: &V) -> R<Vec<String>> {
        if let S(s) = v {
            return Ok(vec![s.to_string()]);
        }
        self.items(v)?
            .iter()
            .map(|x| Ok(x.string()?.into()))
            .collect()
    }
    pub fn series(&self, v: &V) -> Option<&[V]> {
        if let Obj(i) = v
            && let D(Data::Series(s)) = &self.arena[*i]
        {
            Some(s)
        } else {
            None
        }
    }
    fn column(&mut self, v: Vec<V>) -> R<V> {
        limited(v.len(), ITEMS)?;
        self.charge(v.len() * 64)?;
        self.alloc(D(Data::Series(v)))
    }
    pub fn table(&mut self, f: Frame) -> R<V> {
        f.check()?;
        self.charge((f.cols.len() + 1) * (f.rows.len() + 1) * 64)?;
        self.alloc(D(Data::Frame(f)))
    }
    pub fn frame(&self, v: &V) -> R<&Frame> {
        if let D(Data::Frame(f)) = &self.arena[v.id()?] {
            Ok(f)
        } else {
            Err("TypeError: expected DataFrame".into())
        }
    }
    fn records(&mut self, data: &V, mut cols: Vec<String>) -> R<V> {
        let mut rows = vec![];
        if let Obj(i) = data
            && let Map(p) = &self.arena[*i]
        {
            if cols.is_empty() {
                cols = p
                    .iter()
                    .map(|(k, _)| Ok(k.string()?.into()))
                    .collect::<R<_>>()?
            }
            let vectors = cols
                .iter()
                .map(|n| {
                    self.items(
                        &p.iter()
                            .find(|(k, _)| k.string().ok() == Some(n))
                            .ok_or("KeyError")?
                            .1,
                    )
                })
                .collect::<R<Vec<_>>>()?;
            let n = vectors.first().map_or(0, Vec::len);
            if vectors.iter().any(|v| v.len() != n) {
                return Err("ValueError: mismatched lengths".into());
            }
            limited(n * cols.len(), ITEMS)?;
            for j in 0..n {
                rows.push(vectors.iter().map(|v| v[j].clone()).collect())
            }
        } else if *data != Nil {
            let items = self.items(data)?;
            if cols.is_empty() {
                for row in &items {
                    for (k, _) in self.pairs(row)? {
                        let key = k.string()?.into();
                        if !cols.contains(&key) {
                            cols.push(key)
                        }
                    }
                }
            }
            limited(items.len() * cols.len(), ITEMS)?;
            for row in &items {
                if let Ok(p) = self.pairs(row) {
                    rows.push(
                        cols.iter()
                            .map(|n| {
                                p.iter()
                                    .find(|(k, _)| k.string().ok() == Some(n))
                                    .map(|(_, v)| v.clone())
                                    .unwrap_or(Nil)
                            })
                            .collect(),
                    )
                } else {
                    rows.push(self.items(row)?)
                }
            }
        }
        self.table(Frame { cols, rows })
    }
    pub fn set_column(&mut self, i: usize, k: V, x: V) -> R<()> {
        let key = k.string()?.to_string();
        let mut f = self.frame(&Obj(i))?.clone();
        let vals = if let Obj(_) = x {
            self.items(&x)?
        } else {
            vec![x; f.rows.len()]
        };
        if f.rows.is_empty() && f.cols.is_empty() {
            f.rows.resize(vals.len(), vec![])
        }
        if vals.len() != f.rows.len() {
            return Err("ValueError: column length".into());
        }
        self.charge(64 * vals.len())?;
        if let Ok(j) = f.pos(&key) {
            for (r, v) in f.rows.iter_mut().zip(vals) {
                r[j] = v
            }
        } else {
            f.cols.push(key);
            for (r, v) in f.rows.iter_mut().zip(vals) {
                r.push(v)
            }
        }
        f.check()?;
        self.arena[i] = D(Data::Frame(f));
        Ok(())
    }
    pub fn data_get(&mut self, i: usize, key: V) -> R<V> {
        match &self.arena[i] {
            D(Data::Frame(f)) => {
                if let Some(mask) = self.series(&key) {
                    if mask.len() != f.rows.len() || !mask.iter().all(|v| matches!(v, B(_))) {
                        return Err("ValueError: invalid selection".into());
                    }
                    return self.table(Frame {
                        cols: f.cols.clone(),
                        rows: f
                            .rows
                            .iter()
                            .zip(mask)
                            .filter(|(_, m)| **m == B(true))
                            .map(|(r, _)| r.clone())
                            .collect(),
                    });
                }
                let j = f.pos(key.string()?)?;
                self.column(f.rows.iter().map(|r| r[j].clone()).collect())
            }
            D(Data::Groups(Some(cols), pairs)) => {
                let name = key.string()?;
                let pos = cols
                    .iter()
                    .position(|c| c == name)
                    .ok_or("KeyError: group column")?;
                let mut groups = Vec::with_capacity(pairs.len());
                for pair in pairs.clone() {
                    self.tick()?;
                    let pair = self.items(&pair)?;
                    let values = self
                        .frame(&pair[1])?
                        .rows
                        .iter()
                        .map(|row| row[pos].clone())
                        .collect();
                    let column = self.column(values)?;
                    groups.push(self.alloc(Seq('(', vec![pair[0].clone(), column]))?);
                }
                self.charge(groups.len() * size_of::<V>())?;
                self.alloc(D(Data::Groups(None, groups)))
            }
            D(Data::Indexed(entries)) => entries
                .iter()
                .find_map(|(k, x)| if k == &key { Some(x.clone()) } else { None })
                .ok_or_else(|| "KeyError".into()),
            D(Data::Iloc(j)) => {
                let f = self.frame(&Obj(*j))?;
                let row = f.rows.get(key.int()? as usize).ok_or("IndexError")?;
                self.map(
                    f.cols
                        .iter()
                        .map(V::text)
                        .zip(row.iter().cloned())
                        .collect(),
                )
            }
            D(Data::Series(v)) => v
                .get(key.int()? as usize)
                .cloned()
                .ok_or("IndexError".into()),
            _ => Err("TypeError".into()),
        }
    }
    pub fn data_attr(&mut self, i: usize, n: &str) -> R<V> {
        match &self.arena[i] {
            D(Data::ParquetFile(_, layout)) if n == "schema" => {
                return self.alloc(D(Data::ParquetSchema(layout.clone())));
            }
            D(Data::ParquetFile(_, layout)) if n == "schema_arrow" => {
                return self.alloc(D(Data::Schema(layout.fields.clone())));
            }
            D(Data::Arrow(f, fields)) => match n {
                "schema" => return self.alloc(D(Data::Schema(fields.clone()))),
                "column_names" => return self.list(f.cols.iter().map(V::text).collect()),
                "num_rows" => return Ok(I(f.rows.len() as i64)),
                "num_columns" => return Ok(I(f.cols.len() as i64)),
                _ => {}
            },
            D(Data::ParquetSchema(layout)) if n == "names" => {
                return self.list(
                    layout
                        .fields
                        .iter()
                        .map(|(name, ..)| V::text(name))
                        .collect(),
                );
            }
            D(Data::Schema(fields)) if n == "names" => {
                return self.list(fields.iter().map(|(name, ..)| V::text(name)).collect());
            }
            D(Data::Frame(f)) => match n {
                "empty" => return Ok(B(f.rows.is_empty() || f.cols.is_empty())),
                "iloc" => return self.alloc(D(Data::Iloc(i))),
                "columns" => return self.list(f.cols.iter().map(V::text).collect()),
                n if f.pos(n).is_ok() => return self.data_get(i, V::text(n)),
                _ => {}
            },
            D(Data::Series(_)) if matches!(n, "dt" | "str") => return Ok(Obj(i)),
            _ => {}
        }
        Ok(Method(Box::new(Obj(i)), n.into()))
    }
    pub fn series_bin(&mut self, op: &str, x: &V, y: &V) -> R<V> {
        let n = self
            .series(x)
            .or_else(|| self.series(y))
            .ok_or("TypeError")?
            .len();
        let v = |x: &V| {
            self.series(x)
                .map_or_else(|| vec![x.clone(); n], |a| a.to_vec())
        };
        let a = v(x);
        let b = v(y);
        if a.len() != b.len() {
            return Err("ValueError: mismatched series".into());
        }
        let mut out = vec![];
        for (x, y) in a.into_iter().zip(b) {
            out.push(if na(&x) || na(&y) {
                if op == "==" { B(false) } else { Nil }
            } else {
                self.bin(op, x, y)?
            })
        }
        self.column(out)
    }
    pub(super) fn wall_seconds(&self) -> R<i64> {
        self.timer
            .and_then(Timer::unix_seconds)
            .ok_or_else(|| "NotImplementedError: wall clock required".into())
    }
    pub fn data_call(&mut self, n: &str, a: Vec<V>, kw: Kw) -> R<V> {
        let x = || arg(&a, 0);
        match n {
            "datetime.date" if a.len() == 3 && kw.is_empty() => {
                let mut parts = [0; 6];
                for (i, v) in a.iter().enumerate() {
                    parts[i] = u32::try_from(v.int()?).map_err(|_| "ValueError: date")?
                }
                Ok(Stamp(Date::checked(parts)?.as_day()))
            }
            "datetime.datetime.now" | "datetime.datetime.fromtimestamp" => {
                let given = n.ends_with("fromtimestamp");
                let pos = usize::from(given);
                let z = match (a.get(pos), kw.get("tz")) {
                    (Some(t), None) if a.len() == pos + 1 && kw.is_empty() => t,
                    (None, Some(t)) if a.len() == pos && kw.len() == 1 => t,
                    (None, None) if a.len() == pos && kw.is_empty() => {
                        return Err("NotImplementedError: local timezone unavailable".into());
                    }
                    _ => return Err("TypeError: invalid timestamp arguments".into()),
                };
                if !utc(z) {
                    return Err("NotImplementedError: UTC timezone required".into());
                }
                let seconds = if given {
                    match x()? {
                        F(t) if t.is_finite() && libm::trunc(*t) == *t => *t as i64,
                        F(_) => return Err("NotImplementedError: fractional Unix seconds".into()),
                        v => v.int()?,
                    }
                } else {
                    self.wall_seconds()?
                };
                Date::epoch().shift(seconds)
            }
            "datetime.datetime" if (3..=6).contains(&a.len()) => {
                let mut parts = [0u32; 6];
                for (i, v) in a.iter().enumerate() {
                    parts[i] = u32::try_from(v.int()?).map_err(|_| "ValueError: date")?
                }
                Date::checked(parts)?.change(kw)
            }
            "datetime.timedelta" if a.len() <= 2 => {
                let mut total = 0i64;
                for (name, v) in a
                    .iter()
                    .enumerate()
                    .map(|(i, v)| (["days", "seconds"][i], v))
                    .chain(kw.iter().map(|(k, v)| (k.as_str(), v)))
                {
                    let multiplier = match name {
                        "days" => 86400,
                        "hours" => 3600,
                        "minutes" => 60,
                        "seconds" => 1,
                        "weeks" => 604800,
                        _ => return Err("NotImplementedError: timedelta unit".into()),
                    };
                    total = v
                        .int()?
                        .checked_mul(multiplier)
                        .and_then(|x| total.checked_add(x))
                        .ok_or("OverflowError: timedelta")?;
                }
                Ok(Delta(total))
            }
            "datetime.datetime.strptime" => Ok(Stamp(Date::parse(
                x()?.string()?,
                Some(arg(&a, 1)?.string()?),
            )?)),
            "datetime.datetime.fromisoformat" | "datetime.date.fromisoformat"
                if a.len() == 1 && kw.is_empty() =>
            {
                Ok(Stamp(Date::iso(
                    x()?.string()?,
                    n == "datetime.date.fromisoformat",
                )?))
            }
            "pandas.read_csv" => {
                if !kw
                    .keys()
                    .all(|k| matches!(k.as_str(), "sep" | "parse_dates"))
                {
                    return Err("NotImplementedError: CSV option".into());
                }
                let p = self.fs.path(x()?.string()?)?;
                let s =
                    core::str::from_utf8(self.fs.read(&p)?).map_err(|_| "UnicodeDecodeError")?;
                let sep = kw.get("sep").map(V::string).transpose()?.unwrap_or(",");
                if sep.chars().count() != 1 {
                    return Err("ValueError: separator".into());
                }
                let mut frame = Frame::read_csv(s, sep.chars().next().unwrap())?;
                frame.check()?;
                if let Some(keys) = kw.get("parse_dates") {
                    let mut requested = BTreeSet::new();
                    for k in self.items(keys)? {
                        let name = k.string()?;
                        let pos = frame
                            .pos(name)
                            .map_err(|_| format!("ValueError: missing date column {name}"))?;
                        if !requested.insert(pos) {
                            continue;
                        }
                        // A failed conversion leaves the original column intact.
                        let mut values = Vec::with_capacity(frame.rows.len());
                        for (j, row) in frame.rows.iter().enumerate() {
                            if j % 128 == 0 {
                                self.tick()?
                            }
                            match &row[pos] {
                                Nil => values.push(Nil),
                                S(s) => match Date::parse(s, None) {
                                    Ok(v) => values.push(Stamp(v)),
                                    Err(_) => break,
                                },
                                _ => break,
                            }
                        }
                        if values.len() == frame.rows.len() {
                            for (row, val) in frame.rows.iter_mut().zip(values) {
                                row[pos] = val;
                            }
                        }
                    }
                }
                self.table(frame)
            }
            "pandas.read_json" => {
                let p = self.fs.path(x()?.string()?)?;
                let data = V::text(
                    core::str::from_utf8(self.fs.read(&p)?).map_err(|_| "UnicodeDecodeError")?,
                );
                let obj = self.codec("json.loads", vec![data], Kw::new())?;
                self.records(&obj, vec![])
            }
            "pandas.DataFrame" => {
                let cols = kw
                    .get("columns")
                    .map(|x| self.labels(x))
                    .transpose()?
                    .unwrap_or_default();
                self.records(a.first().unwrap_or(&Nil), cols)
            }
            "pandas.concat" => {
                let mut out = Frame::default();
                for v in self.items(x()?)? {
                    let f = self.frame(&v)?;
                    if out.cols.is_empty() {
                        out.cols = f.cols.clone()
                    }
                    if f.cols != out.cols {
                        return Err("NotImplementedError: heterogeneous concat".into());
                    }
                    limited((out.rows.len() + f.rows.len()) * out.cols.len(), ITEMS)?;
                    out.rows.extend(f.rows.iter().cloned())
                }
                self.table(out)
            }
            "pandas.isna" | "pandas.notna" | "pandas.to_numeric" | "pandas.to_datetime" => {
                let series = self.series(x()?).is_some();
                let values = self
                    .series(x()?)
                    .map_or_else(|| vec![a[0].clone()], |v| v.to_vec());
                let mut out = vec![];
                for value in values {
                    let result = match n {
                        "pandas.isna" => Ok(B(na(&value))),
                        "pandas.notna" => Ok(B(!na(&value))),
                        "pandas.to_numeric" => number(&value),
                        _ if na(&value) => Ok(Nil),
                        _ => Date::parse(
                            value.string()?,
                            kw.get("format").map(V::string).transpose()?,
                        )
                        .map(Stamp),
                    };
                    out.push(
                        if kw.get("errors").and_then(|v| v.string().ok()) == Some("coerce") {
                            result.unwrap_or(Nil)
                        } else {
                            result?
                        },
                    )
                }
                if series {
                    self.column(out)
                } else {
                    Ok(out.remove(0))
                }
            }
            _ => Err(format!("NotImplementedError: {n}").into()),
        }
    }
    pub fn data_method(&mut self, i: usize, n: &str, a: Vec<V>, kw: Kw) -> R<V> {
        let x = || arg(&a, 0);
        if let D(Data::ParquetFile(table, _)) = &self.arena[i] {
            return if n == "read" && a.is_empty() && kw.is_empty() {
                Ok(Obj(*table))
            } else {
                Err(format!("NotImplementedError: ParquetFile.{n}").into())
            };
        }
        if let D(Data::Arrow(f, _)) = &self.arena[i] {
            if n == "to_pydict" && a.is_empty() && kw.is_empty() {
                let f = f.clone();
                let mut items = vec![];
                for (j, key) in f.cols.iter().enumerate() {
                    let col = self.list(f.rows.iter().map(|r| r[j].clone()).collect())?;
                    items.push((V::text(key), col))
                }
                return self.map(items);
            }
            return Err(format!("NotImplementedError: Arrow.{n}").into());
        }
        if let D(Data::Groups(None, pairs)) = &self.arena[i] {
            if n != "apply" || a.len() != 1 || !kw.is_empty() {
                return Err(format!("NotImplementedError: SeriesGroupBy.{n}").into());
            }
            let pairs = pairs.clone();
            self.charge(pairs.len() * size_of::<(V, V)>())?;
            let mut out = Vec::with_capacity(pairs.len());
            for pair in &pairs {
                let pair = self.items(pair)?;
                let result = self.call(a[0].clone(), vec![pair[1].clone()], Kw::new())?;
                out.push((pair[0].clone(), result));
            }
            return self.alloc(D(Data::Indexed(out)));
        }
        if let D(Data::Indexed(entries)) = &self.arena[i] {
            if n == "to_dict" && a.is_empty() && kw.is_empty() {
                return self.map(entries.clone());
            }
            return Err(format!("NotImplementedError: indexed Series.{n}").into());
        }
        if let Some(s) = self.series(&Obj(i)) {
            if n == "nunique" {
                let dropna = match (a.as_slice(), kw.get("dropna")) {
                    ([], None) if kw.is_empty() => true,
                    ([], Some(B(b))) if kw.len() == 1 => *b,
                    ([B(b)], None) if kw.is_empty() => *b,
                    _ => return Err("TypeError: nunique(dropna=True)".into()),
                };
                let mut values = s.iter().filter(|v| !na(v)).collect::<Vec<_>>();
                let missing = !dropna && values.len() != s.len();
                if let Some(first) = values.first() {
                    for v in &values {
                        cmp(first, v)?;
                    }
                }
                values.sort_unstable_by(|a, b| cmp(a, b).unwrap_or(core::cmp::Ordering::Equal));
                values.dedup_by(|a, b| cmp(a, b).is_ok_and(|v| v.is_eq()));
                return Ok(I((values.len() + usize::from(missing)) as i64));
            }
            let mut out = vec![];
            if n == "mean" || n == "sum" {
                let mut sum = 0.;
                let mut count = 0;
                for v in s {
                    if !na(v) {
                        sum += v.num()?;
                        count += 1
                    }
                }
                return Ok(F(if n == "sum" { sum } else { sum / count as f64 }));
            }
            for (j, v) in s.to_vec().into_iter().enumerate() {
                let result = match n {
                    "map" => self.call(x()?.clone(), vec![v], Kw::new())?,
                    "normalize" => {
                        if let Stamp(mut d) = v {
                            d.0[3..].fill(0);
                            Stamp(d)
                        } else if v == Nil {
                            Nil
                        } else {
                            return Err("TypeError: expected timestamp".into());
                        }
                    }
                    "astype" => match x()? {
                        Builtin(k) if k == "str" => V::text(if na(&v) {
                            String::from("nan")
                        } else {
                            self.show(&v, false)?
                        }),
                        S(k) if &**k == "object" => v,
                        S(k) if matches!(&**k, "Int64" | "int64") => {
                            if v == Nil && &**k == "Int64" {
                                Nil
                            } else {
                                let f = v.num()?;
                                if libm::trunc(f) != f {
                                    return Err("ValueError: non-integer".into());
                                }
                                I(f as i64)
                            }
                        }
                        _ => return Err("NotImplementedError: dtype".into()),
                    },
                    "replace" | "strip" | "lower" => self.method(v, n, a.clone(), kw.clone())?,
                    "where" => {
                        let m = self
                            .series(x()?)
                            .and_then(|s| s.get(j))
                            .ok_or("ValueError: mask")?;
                        if self.truth(m) {
                            v
                        } else {
                            arg(&a, 1)?.clone()
                        }
                    }
                    _ => return Err(format!("NotImplementedError: Series.{n}").into()),
                };
                out.push(result)
            }
            return self.column(out);
        }
        if n == "head" && a.len() <= 1 && kw.is_empty() {
            let count = a.first().map(V::int).transpose()?.unwrap_or(5);
            let frame = self.frame(&Obj(i))?;
            let len = frame.rows.len();
            let end = if count < 0 {
                len.saturating_sub(count.unsigned_abs() as usize)
            } else {
                len.min(count as usize)
            };
            return self.table(Frame {
                cols: frame.cols.clone(),
                rows: frame.rows[..end].to_vec(),
            });
        }
        let mut f = self.frame(&Obj(i))?.clone();
        match n {
            "rename" => {
                for (k, v) in self.pairs(kw.get("columns").ok_or("TypeError: columns")?)? {
                    if let Ok(j) = f.pos(k.string()?) {
                        f.cols[j] = v.string()?.into()
                    }
                }
                self.table(f)
            }
            "merge" => {
                if kw.get("how").map(V::string).transpose()?.unwrap_or("inner") != "inner" {
                    return Err("NotImplementedError: merge type".into());
                }
                let keys = self.labels(kw.get("on").ok_or("TypeError: on")?)?;
                self.table(f.merge(self.frame(x()?)?, &keys)?)
            }
            "dropna" | "drop_duplicates" => {
                if kw
                    .get("keep")
                    .map(V::string)
                    .transpose()?
                    .unwrap_or("first")
                    != "first"
                {
                    return Err("NotImplementedError: keep".into());
                }
                let keys = kw
                    .get("subset")
                    .map(|s| self.labels(s))
                    .transpose()?
                    .unwrap_or_else(|| f.cols.clone());
                let ids = keys.iter().map(|k| f.pos(k)).collect::<R<Vec<_>>>()?;
                let mut seen = BTreeSet::new();
                let mut kept = vec![];
                for row in f.rows {
                    let keep = if n == "dropna" {
                        ids.iter().all(|&j| !na(&row[j]))
                    } else {
                        seen.insert(
                            ids.iter()
                                .map(|&j| self.show(&row[j], true))
                                .collect::<R<Vec<_>>>()?,
                        )
                    };
                    if keep {
                        kept.push(row)
                    }
                }
                f.rows = kept;
                self.table(f)
            }
            "groupby" if a.len() == 1 => {
                let idx = f.pos(x()?.string()?)?;
                let (mut dropna, mut sort) = (true, true);
                for (key, value) in &kw {
                    match (key.as_str(), value) {
                        ("dropna", B(b)) => dropna = *b,
                        ("sort", B(b)) => sort = *b,
                        _ => {
                            return Err(
                                format!("TypeError: unsupported groupby argument {key}").into()
                            );
                        }
                    }
                }
                // Match the order of first appearance when sort=False. Keep
                // row positions as a tiebreaker, including within the NA group.
                self.charge(f.rows.len() * size_of::<(usize, Vec<V>)>())?;
                let mut keyed = Vec::with_capacity(f.rows.len());
                let mut missing = Vec::new();
                let mut missing_start = None;
                let mut first = None;
                for (pos, row) in f.rows.into_iter().enumerate() {
                    self.tick()?;
                    let key = &row[idx];
                    if na(key) {
                        if !dropna {
                            missing_start.get_or_insert(pos);
                            missing.push(row);
                        }
                    } else {
                        cmp(first.get_or_insert_with(|| key.clone()), key)?;
                        keyed.push((pos, row));
                    }
                }
                keyed.sort_unstable_by(|(i, a), (j, b)| {
                    cmp(&a[idx], &b[idx])
                        .unwrap_or(core::cmp::Ordering::Equal)
                        .then(i.cmp(j))
                });
                let mut groups: Vec<(usize, V, Vec<Vec<V>>)> = Vec::new();
                for (pos, row) in keyed {
                    let key = &row[idx];
                    if let Some((_, last, rows)) = groups.last_mut()
                        && cmp(key, last)?.is_eq()
                    {
                        rows.push(row)
                    } else {
                        groups.push((pos, key.clone(), vec![row]))
                    }
                }
                if let Some(pos) = missing_start {
                    groups.push((pos, F(f64::NAN), missing));
                }
                if !sort {
                    groups.sort_unstable_by_key(|g| g.0);
                }
                let mut values = vec![];
                for (_, k, rows) in groups {
                    self.tick()?;
                    let group = self.table(Frame {
                        cols: f.cols.clone(),
                        rows,
                    })?;
                    values.push(self.alloc(Seq('(', vec![k, group]))?)
                }
                self.charge(values.len() * size_of::<V>())?;
                self.alloc(D(Data::Groups(Some(f.cols), values)))
            }
            "to_string" if kw.get("index") == Some(&B(false)) => {
                let mut names = f.cols.clone();
                for (j, name) in names.iter_mut().enumerate() {
                    if f.rows.iter().any(|r| matches!(r[j], I(_) | F(_))) {
                        name.insert(0, ' ')
                    }
                }
                let mut rows = vec![names];
                for row in f.rows {
                    rows.push(
                        row.iter()
                            .map(|v| self.show(v, false))
                            .collect::<R<Vec<_>>>()?,
                    )
                }
                let widths = (0..f.cols.len())
                    .map(|j| rows.iter().map(|r| r[j].chars().count()).max().unwrap_or(0))
                    .collect::<Vec<_>>();
                limited(
                    (widths.iter().sum::<usize>() + widths.len()).saturating_mul(rows.len()),
                    MAX,
                )?;
                Ok(V::text(
                    rows.into_iter()
                        .map(|r| {
                            r.into_iter()
                                .zip(&widths)
                                .map(|(s, w)| format!("{s:>w$}"))
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                ))
            }
            _ => Err(format!("NotImplementedError: DataFrame.{n}").into()),
        }
    }
}
