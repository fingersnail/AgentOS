use super::*;
use core::cmp::Ordering;
fn lines(b: &[u8]) -> impl DoubleEndedIterator<Item = &[u8]> {
    b.split_inclusive(|x| *x == 10)
}
fn body(b: &[u8]) -> &[u8] {
    b.strip_suffix(b"\n").unwrap_or(b)
}
fn opts<'a>(
    a: &[&'a str],
    takes: &str,
    flags: &str,
) -> Result<(Vec<(char, &'a str)>, Vec<&'a str>)> {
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
fn slice(c: &mut Context, tail: bool, a: &[&str]) -> Result<()> {
    let (opts, files) = opts(a, "nc", "#qv")?;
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
    for (i, p) in operands(files).into_iter().enumerate() {
        let data = c.input(p)?;
        if headers {
            if i > 0 {
                c.emit(b"\n")?
            }
            c.emit(format!("==> {} <==\n", if p == "-" { "standard input" } else { p }).as_bytes())?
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
        let len = if bytes {
            n.min(data.len())
        } else if from_end {
            lines(&data).rev().take(n).map(<[u8]>::len).sum()
        } else {
            lines(&data).take(n).map(<[u8]>::len).sum()
        };
        let cut = if from_end { data.len() - len } else { len };
        c.emit(if tail { &data[cut..] } else { &data[..cut] })?
    }
    Ok(())
}
fn wc(c: &mut Context, a: &[&str]) -> Result<()> {
    let (o, files) = opts(a, "", "cwlmL")?;
    let mask = if o.is_empty() {
        "lwc".to_string()
    } else {
        o.into_iter().map(|(f, _)| f).collect()
    };
    let named = !files.is_empty();
    let files = operands(files);
    let mut totals = [0usize; 5];
    let mut rows = vec![];
    let mut size = 0;
    for &p in &files {
        let b = c.input(p)?;
        size += b.len();
        let count = [
            b.iter().filter(|v| **v == 10).count(),
            b.split(|v| v.is_ascii_whitespace() || *v == 11)
                .filter(|x| !x.is_empty())
                .count(),
            String::from_utf8_lossy(&b).chars().count(),
            b.len(),
            lines(&b).map(|s| body(s).len()).max().unwrap_or(0),
        ];
        for (i, n) in count.iter().enumerate() {
            if i == 4 {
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
    let fields: Vec<_> = "lwmcL"
        .chars()
        .enumerate()
        .filter(|(_, ch)| mask.contains(*ch))
        .map(|(i, _)| i)
        .collect();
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
            c.emit(format!("{:width$}", count[k]).as_bytes())?
        }
        if named {
            c.emit(b" ")?;
            c.emit(p.as_bytes())?
        }
        c.emit(b"\n")?
    }
    Ok(())
}
fn number(b: &[u8]) -> f64 {
    let b = b.trim_ascii_start();
    let mut i = usize::from(b.starts_with(b"-"));
    let mut dot = false;
    while i < b.len() {
        if b[i] == b'.' && !dot {
            dot = true
        } else if !b[i].is_ascii_digit() {
            break;
        }
        i += 1
    }
    core::str::from_utf8(&b[..i])
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.)
}
fn sort(c: &mut Context, a: &[&str]) -> Result<()> {
    let (o, files) = opts(a, "tko", "nrufbs")?;
    let has = |k| o.iter().any(|t| t.0 == k);
    let get = |k| o.iter().find(|t| t.0 == k).map(|t| t.1);
    let sep = match get('t') {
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
        keys.push((
            idx(first)?,
            if last.is_empty() {
                usize::MAX
            } else {
                idx(last)?
            },
            s,
        ));
    }
    let mut data = vec![];
    for p in operands(files) {
        let b = c.input(p)?;
        extend(&mut data, &b)?;
        if !b.is_empty() && !b.ends_with(b"\n") {
            extend(&mut data, b"\n")?
        }
    }
    let mut rows: Vec<_> = lines(&data).map(body).collect();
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
    let cmp = |x: &[u8], y: &[u8], modifiers: &str| {
        let flag = |k| has(k) || modifiers.contains(k);
        let (x, y) = if flag('b') {
            (x.trim_ascii_start(), y.trim_ascii_start())
        } else {
            (x, y)
        };
        let ord = if flag('n') {
            number(x).partial_cmp(&number(y)).unwrap_or(Ordering::Equal)
        } else if flag('f') {
            x.iter()
                .map(u8::to_ascii_lowercase)
                .cmp(y.iter().map(u8::to_ascii_lowercase))
        } else {
            x.cmp(y)
        };
        if flag('r') { ord.reverse() } else { ord }
    };
    let compare = |x: &&[u8], y: &&[u8]| {
        let ord = if keys.is_empty() {
            cmp(x, y, "")
        } else {
            keys.iter()
                .map(|&(i, j, k)| cmp(field(x, sep, i, j), field(y, sep, i, j), k))
                .find(|v| !v.is_eq())
                .unwrap_or(Ordering::Equal)
        };
        if ord.is_eq() && !has('s') && !has('u') {
            if has('r') { y.cmp(x) } else { x.cmp(y) }
        } else {
            ord
        }
    };
    rows.sort_by(compare);
    if has('u') {
        rows.dedup_by(|x, y| compare(x, y).is_eq())
    }
    let mut out = vec![];
    for row in rows {
        extend(&mut out, row)?;
        extend(&mut out, b"\n")?
    }
    if let Some(p) = get('o') {
        c.write(p, &out, 0o644, false)
    } else {
        c.emit(&out)
    }
}
fn uniq(c: &mut Context, a: &[&str]) -> Result<()> {
    let (o, f) = opts(a, "", "cdiu")?;
    let has = |k| o.iter().any(|v| v.0 == k);
    if f.len() > 2 {
        return Err("extra operand".into());
    }
    let data = c.input(f.first().unwrap_or(&"-"))?;
    let mut rows = lines(&data).map(body).peekable();
    let mut out = vec![];
    while let Some(row) = rows.next() {
        let mut n = 1;
        while rows
            .next_if(|v| {
                if has('i') {
                    v.eq_ignore_ascii_case(row)
                } else {
                    *v == row
                }
            })
            .is_some()
        {
            n += 1
        }
        if (has('d') && n == 1) || (has('u') && n > 1) {
            continue;
        }
        if has('c') {
            extend(&mut out, format!("{n:7} ").as_bytes())?
        }
        extend(&mut out, row)?;
        extend(&mut out, b"\n")?
    }
    if f.len() == 2 && f[1] != "-" {
        c.write(f[1], &out, 0o644, false)
    } else {
        c.emit(&out)
    }
}
fn cut(c: &mut Context, a: &[&str]) -> Result<()> {
    let (o, f) = opts(a, "bcfd", "s")?;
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
        let data = c.input(p)?;
        for row in lines(&data).map(body) {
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
fn tr(c: &mut Context, a: &[&str]) -> Result<()> {
    let (o, f) = opts(a, "", "cdsC")?;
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
    for x in core::mem::take(&mut c.stdin) {
        if let Some(b) = map[x as usize]
            && (!collapse[b as usize] || c.out.last() != Some(&b))
        {
            c.emit(&[b])?
        }
    }
    Ok(())
}
pub(super) fn run(c: &mut Context, name: &str, a: &[&str]) -> Result<()> {
    match name {
        "head" | "tail" => slice(c, name == "tail", a),
        "wc" => wc(c, a),
        "sort" => sort(c, a),
        "uniq" => uniq(c, a),
        "cut" => cut(c, a),
        "tr" => tr(c, a),
        _ => Err("unsupported command".into()),
    }
}
