use super::*;
use core::cmp::Ordering;
fn lines(b: &[u8]) -> impl DoubleEndedIterator<Item = &[u8]> {
    b.split_inclusive(|x| *x == 10)
}
fn body(b: &[u8]) -> &[u8] {
    b.strip_suffix(b"\n").unwrap_or(b)
}
#[derive(Clone, Copy)]
pub(super) enum Kind {
    Head,
    Tail,
    Sort,
    Uniq,
    Cut,
    Tr,
}

pub(super) struct Args<'a> {
    kind: Kind,
    options: Options<'a>,
}

impl<'a> Args<'a> {
    pub(super) fn parse(kind: Kind, args: &[&'a str]) -> Result<Self> {
        use Kind::*;
        let (takes, flags) = match kind {
            Head | Tail => ("nc", "#qv"),
            Sort => ("tko", "nrufbs"),
            Uniq => ("", "cdiu"),
            Cut => ("bcfd", "s"),
            Tr => ("", "cdsC"),
        };
        Ok(Self {
            kind,
            options: opts(args, takes, flags)?,
        })
    }

    pub(super) fn inputs(&self) -> Inputs<'a> {
        let (flags, paths) = &self.options;
        if matches!(self.kind, Kind::Tr) {
            return Inputs::data(&[]);
        }
        let mut inputs = Inputs::data(paths);
        // The destination is needed for mode and overwrite checks. It
        // never supplies stdin, even when it is the only named operand.
        if matches!(self.kind, Kind::Sort) {
            inputs
                .files
                .extend(flags.iter().find(|x| x.0 == 'o').map(|x| x.1));
        } else if matches!(self.kind, Kind::Uniq) {
            inputs.reads_stdin = paths.first().is_none_or(|s| *s == "-");
        }
        inputs
    }

    pub(super) fn run(self, c: &mut Context) -> Result<()> {
        use Kind::*;
        match self.kind {
            Head | Tail => slice(c, matches!(self.kind, Tail), self.options),
            Sort => sort(c, self.options),
            Uniq => uniq(c, self.options),
            Cut => cut(c, self.options),
            Tr => tr(c, self.options),
        }
    }
}

type Options<'a> = (Vec<(char, &'a str)>, Vec<&'a str>);
fn opts<'a>(a: &[&'a str], takes: &str, flags: &str) -> Result<Options<'a>> {
    let mut o = vec![];
    let mut f = vec![];
    let mut it = a.iter().copied();
    while let Some(x) = it.next() {
        if x == "--" {
            f.extend(it);
            break;
        }
        if !x.starts_with('-') || x == "-" {
            f.push(x);
            continue;
        }
        if flags.contains('#') && x.as_bytes()[1].is_ascii_digit() {
            o.push(('n', &x[1..]));
            continue;
        }
        for (i, c) in x.char_indices().skip(1) {
            if takes.contains(c) {
                let v = &x[i + c.len_utf8()..];
                o.push((
                    c,
                    if v.is_empty() {
                        it.next().ok_or("missing argument")?
                    } else {
                        v
                    },
                ));
                break;
            }
            if !flags.contains(c) || c == '#' {
                return Err(format!("invalid option -- '{c}'"));
            }
            o.push((c, ""))
        }
    }
    Ok((o, f))
}
// Independent inputs can still produce useful output after a failed open.
// Only skip that operand. Cancellation, invalid options and output failures
// must still stop the command, including before another file is read.
fn read_operand<'a>(c: &mut Context<'a>, cmd: &str, path: &str) -> Result<Option<Cow<'a, [u8]>>> {
    match c.input(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) => {
            check_cancel(c.cancel)?;
            let message = if matches!(cmd, "head" | "tail") {
                let reason = error
                    .rsplit_once(": ")
                    .map_or(error.as_str(), |(_, why)| why);
                format!("{cmd}: cannot open '{path}' for reading: {reason}")
            } else {
                format!("{cmd}: {error}")
            };
            c.error(1, &message);
            Ok(None)
        }
    }
}
fn slice(c: &mut Context, tail: bool, (opts, files): Options<'_>) -> Result<()> {
    let mut count = 10;
    let mut bytes = false;
    let mut sign = None;
    let mut headers = files.len() > 1;
    for (k, v) in opts {
        if k == 'q' || k == 'v' {
            headers = k == 'v';
            continue;
        }
        bytes = k == 'c';
        sign = v.as_bytes().first().copied();
        count = v
            .trim_start_matches(['+', '-'])
            .parse::<usize>()
            .map_err(|_| "invalid count")?;
    }
    let cmd = if tail { "tail" } else { "head" };
    let mut wrote_header = false;
    for p in operands(files) {
        let Some(data) = read_operand(c, cmd, p)? else {
            continue;
        };
        if headers {
            if wrote_header {
                c.emit(b"\n")?
            }
            c.emit(
                format!("==> {} <==\n", if p == "-" { "standard input" } else { p }).as_bytes(),
            )?;
            wrote_header = true;
        }
        let from_start = tail && sign == Some(b'+');
        let n = if from_start {
            count.saturating_sub(1)
        } else {
            count
        };
        let from_end = if tail {
            !from_start
        } else {
            sign == Some(b'-')
        };
        let mut budget = Budget::after_poll(c.cancel);
        let mut add = |n: usize, b: &[u8]| -> Result<usize> {
            budget.tick()?;
            Ok(n + b.len())
        };
        let len = if bytes {
            n.min(data.len())
        } else if from_end {
            lines(&data).rev().take(n).try_fold(0, &mut add)?
        } else {
            lines(&data).take(n).try_fold(0, &mut add)?
        };
        let cut = if from_end { data.len() - len } else { len };
        c.emit(if tail { &data[cut..] } else { &data[..cut] })?
    }
    Ok(())
}
/// Incremental wc in the C locale. Completes words at their first non-blank
/// byte, so an empty chunk, a split word and EOF need no special handling.
#[derive(Default, Debug, Clone)]
pub struct Counts {
    lines: u64,
    words: u64,
    bytes: u64,
    width: u64,
    column: u64,
    in_word: bool,
}
impl Counts {
    pub fn update(&mut self, bytes: &[u8]) -> Result<()> {
        self.bytes = self
            .bytes
            .checked_add(bytes.len() as u64)
            .ok_or("input too large")?;
        for &b in bytes {
            let word = !(b.is_ascii_whitespace() || b == 11);
            if word && !self.in_word {
                self.words += 1;
            }
            self.in_word = word;
            match b {
                b'\n' | b'\r' | 12 => {
                    self.lines += u64::from(b == b'\n');
                    self.width = self.width.max(self.column);
                    self.column = 0;
                }
                b'\t' => self.column = self.column.saturating_add(8 - self.column % 8),
                b' '..=b'~' => self.column = self.column.saturating_add(1),
                _ => (),
            }
        }
        Ok(())
    }
    /// Newline, word, byte and maximum display-column counts so far.
    pub fn totals(&self) -> [u64; 4] {
        [
            self.lines,
            self.words,
            self.bytes,
            self.width.max(self.column),
        ]
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Field {
    Lines,
    Words,
    Chars,
    Bytes,
    Width,
}
impl Counts {
    // A character count depends on the input locale. Only the ordinary
    // path has the environment and complete UTF-8 sequences.
    fn row(&self, chars: u64) -> [u64; 5] {
        let [lines, words, bytes, width] = self.totals();
        [lines, words, chars, bytes, width]
    }
    pub(super) fn field(&self, field: Field) -> u64 {
        self.row(self.bytes)[field as usize]
    }
}

pub(super) struct Wc<'a> {
    pub(super) files: Vec<&'a str>,
    fields: Vec<Field>,
}
impl<'a> Wc<'a> {
    pub(super) fn parse(args: &[&'a str]) -> Result<Self> {
        use Field::*;
        let (opts, files) = opts(args, "", "lwmcL")?;
        let columns = [
            ('l', Lines),
            ('w', Words),
            ('m', Chars),
            ('c', Bytes),
            ('L', Width),
        ];
        let fields = if opts.is_empty() {
            vec![Lines, Words, Bytes]
        } else {
            columns
                .into_iter()
                .filter_map(|(flag, field)| opts.contains(&(flag, "")).then_some(field))
                .collect()
        };
        Ok(Self { files, fields })
    }
    pub(super) fn single(&self) -> Option<(&'a str, Field)> {
        match (self.files.as_slice(), self.fields.as_slice()) {
            (&[path], &[field]) if field != Field::Chars => Some((path, field)),
            _ => None,
        }
    }
    pub(super) fn run(self, c: &mut Context) -> Result<()> {
        let Self { files, fields } = self;
        let named = !files.is_empty();
        let files = operands(files);
        let mut totals = [0u64; 5];
        let mut rows = vec![];
        let mut size = 0;
        let utf8 = fields.contains(&Field::Chars)
            && ["LC_ALL", "LC_CTYPE", "LANG"]
                .iter()
                .find_map(|k| c.req.env.get(*k).filter(|s| !s.is_empty()))
                .is_some_and(|s| s.to_ascii_lowercase().replace('-', "").contains("utf8"));
        for &p in &files {
            let Some(b) = read_operand(c, "wc", p)? else {
                continue;
            };
            size += b.len();
            let mut wc = Counts::default();
            for chunk in b.chunks(16384) {
                check_cancel(c.cancel)?;
                wc.update(chunk)?;
            }
            let chars = if utf8 {
                b.utf8_chunks()
                    .map(|chunk| chunk.valid().chars().count() as u64)
                    .sum()
            } else {
                wc.bytes
            };
            let count = wc.row(chars);
            for (i, n) in count.iter().enumerate() {
                if i == Field::Width as usize {
                    totals[i] = totals[i].max(*n)
                } else {
                    totals[i] += n
                }
            }
            rows.push((p, count))
        }
        if files.len() > 1 {
            rows.push(("total", totals))
        }
        let width = if fields.len() == 1 && files.len() == 1 {
            1
        } else if files.contains(&"-") {
            7
        } else {
            size.to_string().len()
        };
        for (p, count) in rows {
            for (i, &k) in fields.iter().enumerate() {
                if i != 0 {
                    c.emit(b" ")?
                }
                c.emit(format!("{:width$}", count[k as usize]).as_bytes())?
            }
            if named {
                c.emit(b" ")?;
                c.emit(p.as_bytes())?
            }
            c.emit(b"\n")?
        }
        Ok(())
    }
}
// Compare decimal digits directly. Neither rounding to f64 nor an exponent is
// part of sort -n. Trim insignificant zeroes so -u also collapses -0, 0 and .0.
fn decimal(b: &[u8]) -> (bool, &[u8], &[u8]) {
    let b = b.trim_ascii_start();
    let minus = b.starts_with(b"-");
    let b = &b[usize::from(minus)..];
    let end = b.iter().take_while(|c| c.is_ascii_digit()).count();
    let whole = &b[b[..end].iter().take_while(|&&c| c == b'0').count()..end];
    let fraction = b[end..].strip_prefix(b".").unwrap_or_default();
    let fraction = &fraction[..fraction.iter().take_while(|c| c.is_ascii_digit()).count()];
    let fraction = &fraction[..fraction
        .iter()
        .rposition(|&c| c != b'0')
        .map_or(0, |i| i + 1)];
    (
        minus && (!whole.is_empty() || !fraction.is_empty()),
        whole,
        fraction,
    )
}
fn numeric_cmp(left: &[u8], right: &[u8]) -> Ordering {
    let (neg, x, xf) = decimal(left);
    let (other_neg, y, yf) = decimal(right);
    if neg != other_neg {
        return other_neg.cmp(&neg);
    }
    let by_magnitude = (x.len(), x, xf).cmp(&(y.len(), y, yf));
    if neg {
        by_magnitude.reverse()
    } else {
        by_magnitude
    }
}
fn sort(c: &mut Context, (o, files): Options<'_>) -> Result<()> {
    #[derive(Clone, Copy, Default)]
    struct Flags {
        numeric: bool,
        fold: bool,
        trim: bool,
        reverse: bool,
    }
    impl Flags {
        fn add(&mut self, k: char) {
            match k {
                'n' => self.numeric = true,
                'f' => self.fold = true,
                'b' => self.trim = true,
                'r' => self.reverse = true,
                _ => (),
            }
        }
    }
    let mut global = Flags::default();
    let (mut unique, mut stable) = (false, false);
    let (mut output, mut separator) = (None, None);
    for &(k, value) in &o {
        match k {
            'u' => unique = true,
            's' => stable = true,
            'o' if output.is_none() => output = Some(value),
            't' if separator.is_none() => separator = Some(value),
            _ => global.add(k),
        }
    }
    let sep = match separator {
        Some(s) if s.len() == 1 => Some(s.as_bytes()[0]),
        None => None,
        _ => return Err("invalid field separator".into()),
    };
    let mut keys = vec![];
    for &(_, s) in o.iter().filter(|x| x.0 == 'k') {
        let (first, last) = s.split_once(',').unwrap_or((s, ""));
        let idx = |w: &str| {
            w.trim_end_matches(['n', 'r', 'f', 'b'])
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .ok_or("invalid key")
        };
        let mut flags = global;
        for k in s.chars() {
            flags.add(k);
        }
        keys.push((
            idx(first)?,
            if last.is_empty() {
                usize::MAX
            } else {
                idx(last)?
            },
            flags,
        ));
    }
    let mut inputs = vec![];
    let mut size = 0;
    for p in operands(files) {
        let b = c.input(p)?;
        size += b.len() + usize::from(!b.is_empty() && !b.ends_with(b"\n"));
        if size > LIMIT {
            return Err("output limit".into());
        }
        inputs.push(b);
    }
    let mut budget = Budget::after_poll(c.cancel);
    let mut rows = Vec::new();
    for row in inputs.iter().flat_map(|b| lines(b)) {
        budget.tick()?;
        rows.push(body(row));
    }
    fn field(b: &[u8], s: Option<u8>, i: usize, j: usize) -> &[u8] {
        let mut n = 0;
        let mut start = None;
        for (k, &v) in b.iter().enumerate() {
            let is_sep = |x: u8| s.map_or(x.is_ascii_whitespace(), |z| x == z);
            if i == n && start.is_none() && (s.is_some() || !is_sep(v)) {
                start = Some(k)
            }
            if is_sep(v) && (s.is_some() || k > 0 && !is_sep(b[k - 1])) {
                if n == j {
                    return &b[start.unwrap_or(k)..k];
                }
                n += 1;
            }
        }
        &b[start.unwrap_or(b.len())..]
    }
    let cmp = |x: &[u8], y: &[u8], flags: Flags| {
        let (x, y) = if flags.trim {
            (x.trim_ascii_start(), y.trim_ascii_start())
        } else {
            (x, y)
        };
        let ord = if flags.numeric {
            numeric_cmp(x, y)
        } else if flags.fold {
            x.iter()
                .map(u8::to_ascii_lowercase)
                .cmp(y.iter().map(u8::to_ascii_lowercase))
        } else {
            x.cmp(y)
        };
        if flags.reverse { ord.reverse() } else { ord }
    };
    let compare = |x: &&[u8], y: &&[u8]| {
        let ord = if keys.is_empty() {
            cmp(x, y, global)
        } else {
            keys.iter()
                .map(|&(i, j, k)| cmp(field(x, sep, i, j), field(y, sep, i, j), k))
                .find(|v| !v.is_eq())
                .unwrap_or(Ordering::Equal)
        };
        if ord.is_eq() && !stable && !unique {
            if global.reverse { y.cmp(x) } else { x.cmp(y) }
        } else {
            ord
        }
    };
    // Bound the non-interruptible leaf sort. Merge stably, keeping
    // the earlier record for equal keys even across batch boundaries.
    let mut width = 256;
    for run in rows.chunks_mut(width) {
        check_cancel(c.cancel)?;
        run.sort_by(compare);
    }
    let mut scratch = Vec::new();
    while width < rows.len() {
        scratch.clear();
        scratch.reserve(rows.len());
        for run in rows.chunks(width * 2) {
            let (mut left, mut right) = run.split_at(width.min(run.len()));
            while !left.is_empty() && !right.is_empty() {
                budget.tick()?;
                // Long runs (including repeated keys) can be copied as a
                // block. Only the left run may include ties.
                let (side, pivot, ties) = if !compare(&left[0], &right[0]).is_gt() {
                    (&mut left, right[0], true)
                } else {
                    (&mut right, left[0], false)
                };
                let before = |x: &&[u8]| {
                    if ties {
                        !compare(x, &pivot).is_gt()
                    } else {
                        compare(x, &pivot).is_lt()
                    }
                };
                let n = if side.len() >= 8 && before(&side[7]) {
                    check_cancel(c.cancel)?;
                    8 + side[8..].partition_point(before)
                } else {
                    1
                };
                scratch.extend_from_slice(&side[..n]);
                *side = &side[n..];
            }
            for chunk in [left, right].into_iter().flat_map(|run| run.chunks(1024)) {
                check_cancel(c.cancel)?;
                scratch.extend_from_slice(chunk);
            }
        }
        core::mem::swap(&mut rows, &mut scratch);
        width *= 2;
    }
    let mut previous = None;
    let mut out = Vec::with_capacity(size);
    for row in rows {
        budget.tick()?;
        if unique && previous.is_some_and(|prev| compare(&prev, &row).is_eq()) {
            continue;
        }
        previous = Some(row);
        extend(&mut out, row)?;
        extend(&mut out, b"\n")?
    }
    if let Some(p) = output {
        c.write(p, out, 0o644, false)
    } else {
        c.out = out;
        Ok(())
    }
}
fn uniq(c: &mut Context, (o, f): Options<'_>) -> Result<()> {
    let [ignore_case, repeated, unique, count] =
        ['i', 'd', 'u', 'c'].map(|flag| o.iter().any(|x| x.0 == flag));
    if f.len() > 2 {
        return Err("extra operand".into());
    }
    let data = c.input(f.first().unwrap_or(&"-"))?;
    let mut rows = lines(&data).map(body).peekable();
    let mut out = vec![];
    let mut budget = Budget::after_poll(c.cancel);
    while let Some(row) = rows.next() {
        budget.tick()?;
        let mut n = 1;
        while rows
            .next_if(|v| {
                if ignore_case {
                    v.eq_ignore_ascii_case(row)
                } else {
                    *v == row
                }
            })
            .is_some()
        {
            budget.tick()?;
            n += 1
        }
        if (repeated && n == 1) || (unique && n > 1) {
            continue;
        }
        if count {
            extend(&mut out, format!("{n:7} ").as_bytes())?
        }
        extend(&mut out, row)?;
        extend(&mut out, b"\n")?
    }
    if f.len() == 2 && f[1] != "-" {
        c.write(f[1], out, 0o644, false)
    } else {
        c.out = out;
        Ok(())
    }
}
fn cut(c: &mut Context, (o, f): Options<'_>) -> Result<()> {
    let mut delim = b'\t';
    let mut which = None;
    let mut skip = false;
    let mut ranges = vec![];
    for (k, v) in o {
        if k == 'd' {
            if v.len() != 1 {
                return Err("delimiter must be a single byte".into());
            }
            delim = v.as_bytes()[0];
            continue;
        }
        if k == 's' {
            skip = true;
            continue;
        }
        if which.replace(k).is_some() {
            return Err("only one list allowed".into());
        }
        for range in v.split(',') {
            let (l, r) = range.split_once('-').unwrap_or((range, range));
            let parse = |s: &str| s.parse::<usize>().map_err(|_| "invalid range");
            let i = if l.is_empty() { 1 } else { parse(l)? };
            let j = if r.is_empty() { usize::MAX } else { parse(r)? };
            if i == 0 || j < i || l.is_empty() && r.is_empty() {
                return Err("invalid range".into());
            }
            ranges.push(i..=j);
        }
    }
    let fields = which.ok_or("missing list")? == 'f';
    if ranges.len() > 1024 {
        return Err("range limit".into());
    }
    for p in operands(f) {
        let Some(data) = read_operand(c, "cut", p)? else {
            continue;
        };
        let mut budget = Budget::after_poll(c.cancel);
        for row in lines(&data).map(body) {
            budget.tick()?;
            if fields && !row.contains(&delim) {
                if skip {
                    continue;
                }
                c.emit(row)?
            } else {
                let mut first = true;
                for (i, v) in (if fields {
                    Box::new(row.split(|x| *x == delim)) as Box<dyn Iterator<Item = &[u8]>>
                } else {
                    Box::new(row.chunks(1))
                })
                .enumerate()
                {
                    if ranges.iter().any(|r| r.contains(&(i + 1))) {
                        if fields && !first {
                            c.emit(&[delim])?
                        }
                        first = false;
                        c.emit(v)?
                    }
                }
            }
            c.emit(b"\n")?
        }
    }
    Ok(())
}
use alloc::boxed::Box;
fn set(s: &str) -> Result<Vec<u8>> {
    let mut b = s.as_bytes();
    let mut out = vec![];
    while let Some((&v, rest)) = b.split_first() {
        if b.starts_with(b"[:")
            && let Some(end) = b.windows(2).position(|w| w == b":]")
        {
            let class = core::str::from_utf8(&b[2..end]).map_err(|_| "invalid class")?;
            b = &b[end + 2..];
            let test: fn(&u8) -> bool = match class {
                "lower" => u8::is_ascii_lowercase,
                "upper" => u8::is_ascii_uppercase,
                "digit" => u8::is_ascii_digit,
                "alnum" => u8::is_ascii_alphanumeric,
                "alpha" => u8::is_ascii_alphabetic,
                "space" => |x| x.is_ascii_whitespace() || *x == 11,
                "blank" => |x| *x == 32 || *x == 9,
                "punct" => u8::is_ascii_punctuation,
                _ => return Err("invalid character class".into()),
            };
            out.extend((0..=255u8).filter(test));
            continue;
        }
        b = rest;
        match v {
            b'\\' => {
                let (&x, r) = b.split_first().ok_or("unfinished escape")?;
                b = r;
                out.push(match x {
                    b'n' => 10,
                    b't' => 9,
                    b'r' => 13,
                    b'0' => 0,
                    b'b' => 8,
                    b'v' => 11,
                    _ => x,
                })
            }
            b'-' if !out.is_empty() && !b.is_empty() => {
                let a = out.pop().unwrap();
                if b[0] < a {
                    return Err("reversed range".into());
                }
                out.extend(a..=b[0]);
                b = &b[1..]
            }
            _ => out.push(v),
        }
        if out.len() > 4096 {
            return Err("set limit".into());
        }
    }
    Ok(out)
}
fn tr(c: &mut Context, (o, f): Options<'_>) -> Result<()> {
    let has = |k| o.iter().any(|v| v.0 == k);
    let del = has('d');
    let squeeze = has('s');
    if f.is_empty()
        || f.len() > 2
        || (!squeeze && f.len() != if del { 1 } else { 2 })
        || del && squeeze && f.len() != 2
    {
        return Err("invalid operands".into());
    }
    let mut src = set(f[0])?;
    if has('c') || has('C') {
        src = (0..=255).filter(|x| !src.contains(x)).collect()
    }
    let dst = if f.len() == 2 {
        set(f[1])?
    } else {
        src.clone()
    };
    let mut map: [Option<u8>; 256] = core::array::from_fn(|i| Some(i as u8));
    for (i, v) in src.iter().enumerate() {
        map[*v as usize] = if del {
            None
        } else {
            Some(*dst.get(i).or_else(|| dst.last()).ok_or("empty set")?)
        }
    }
    let mut collapse = [false; 256];
    if squeeze {
        for x in dst {
            collapse[x as usize] = true
        }
    }
    for chunk in core::mem::take(&mut c.stdin).chunks(16384) {
        check_cancel(c.cancel)?;
        for &x in chunk {
            if let Some(b) = map[x as usize]
                && (!collapse[b as usize] || c.out.last() != Some(&b))
            {
                c.emit(&[b])?
            }
        }
    }
    Ok(())
}
