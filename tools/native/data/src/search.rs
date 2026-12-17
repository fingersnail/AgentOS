use super::*;
use regex::bytes::{Regex, RegexBuilder};

/// Translate the operator escapes of POSIX basic expressions. Brackets and
/// escaped literal punctuation must not become operators during translation.
fn basic(s: &str) -> Result<String> {
    let mut out = String::new();
    let mut it = s.chars();
    let mut class = false;
    while let Some(ch) = it.next() {
        if ch == '\\' {
            let n = it.next().ok_or("trailing backslash")?;
            if !class && "+?|(){}".contains(n) {
                out.push(n)
            } else if n == '<' || n == '>' {
                out.push_str(r"\b")
            } else {
                out.push('\\');
                out.push(n)
            }
        } else {
            if ch == '[' {
                class = true
            } else if ch == ']' {
                class = false
            }
            if !class && "+?|(){}".contains(ch) {
                out.push('\\')
            }
            out.push(ch)
        }
    }
    Ok(out)
}
pub(crate) fn regex(pattern: &str, case: bool) -> Result<Regex> {
    RegexBuilder::new(pattern)
        .case_insensitive(case)
        .size_limit(2 * LIMIT)
        .nest_limit(96)
        .build()
        .map_err(|e| format!("invalid regular expression: {e}"))
}
struct Search {
    re: Regex,
    alternatives: Vec<Regex>,
    flags: String,
    max: usize,
    ripgrep: bool,
}
// Split only top-level alternatives for POSIX grep -o. Group and class
// contents are parsed by the regular expression engine.
fn branches(pattern: &str) -> Result<Vec<&str>> {
    let (mut depth, mut class, mut escaped, mut start) = (0usize, 0usize, false, 0);
    let mut parts = vec![];
    for (i, b) in pattern.bytes().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match b {
            b'\\' => escaped = true,
            b'[' => class += 1,
            b']' => class = class.saturating_sub(1),
            _ if class != 0 => (),
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b'|' if depth == 0 => {
                if parts.len() >= 63 {
                    return Err("too many match alternatives".into());
                }
                parts.push(&pattern[start..i]);
                start = i + 1;
            }
            _ => (),
        }
    }
    if !parts.is_empty() {
        parts.push(&pattern[start..])
    }
    Ok(parts)
}
fn parse_search<'a>(
    cmd: &str,
    args: &[&'a str],
    mut read: impl FnMut(&str) -> Result<Vec<u8>>,
) -> Result<(Search, Vec<&'a str>)> {
    let mut patterns = vec![];
    let mut files = vec![];
    let mut flags = String::new();
    let mut max = usize::MAX;
    let mut extended = matches!(cmd, "rg" | "egrep");
    let mut fixed = cmd == "fgrep";
    let mut it = args.iter().copied();
    let mut end = false;
    while let Some(s) = it.next() {
        if !end && s == "--" {
            end = true;
            continue;
        }
        if !end && s.starts_with('-') && s != "-" {
            let opt = match s {
                "--ignore-case" => "i",
                "--invert-match" => "v",
                "--line-number" => "n",
                "--no-filename" | "--no-heading" => "h",
                "--with-filename" => "H",
                "--fixed-strings" => "F",
                "--only-matching" => "o",
                "--quiet" => "q",
                "--count" => "c",
                "--files-with-matches" => "l",
                "--word-regexp" => "w",
                "--line-regexp" => "x",
                "--color=never" | "--color=auto" => continue,
                _ => &s[1..],
            };
            for (idx, k) in opt.char_indices() {
                match k {
                    'E' => extended = true,
                    'F' => fixed = true,
                    'G' => extended = false,
                    'e' | 'm' | 'f' => {
                        let v = if opt.len() > idx + 1 {
                            &opt[idx + 1..]
                        } else {
                            it.next().ok_or("missing option argument")?
                        };
                        if k == 'e' {
                            patterns.push(v.to_string())
                        } else if k == 'm' {
                            max = v.parse().map_err(|_| "invalid max count")?
                        } else {
                            patterns.extend(
                                String::from_utf8(read(v)?)
                                    .map_err(|_| "invalid pattern file")?
                                    .split_terminator('\n')
                                    .map(str::to_string),
                            );
                            flags.push('f')
                        }
                        break;
                    }
                    'i' | 'v' | 'n' | 'h' | 'H' | 'q' | 's' | 'l' | 'L' | 'c' | 'w' | 'x' | 'o'
                    | 'a' => flags.push(k),
                    _ => return Err(format!("invalid option -- '{k}'")),
                }
            }
        } else if patterns.is_empty() && !flags.contains('f') {
            patterns.push(s.to_string())
        } else {
            files.push(s)
        }
    }
    let has = |k| flags.contains(k);
    if patterns.is_empty() && !has('f') {
        return Err("missing pattern".into());
    }
    let mut parts = vec![];
    for p in &patterns {
        for s in p.split('\n') {
            parts.push(if fixed {
                regex::escape(s)
            } else if extended {
                s.to_string()
            } else {
                basic(s)?
            })
        }
    }
    let mut pattern = if parts.is_empty() {
        String::from(r"[^\s\S]")
    } else {
        parts.join("|")
    };
    if has('x') {
        pattern = format!("^(?:{pattern})$")
    } else if has('w') {
        pattern = format!(r"\b(?:{pattern})\b")
    }
    let re = regex(&pattern, has('i'))?;
    let ripgrep = cmd == "rg";
    let mut alternatives = vec![];
    if !ripgrep && has('o') && !has('x') && !has('w') && !has('v') {
        for p in branches(&pattern)? {
            alternatives.push(regex(p, has('i'))?);
        }
    }
    Ok((
        Search {
            re,
            alternatives,
            flags,
            max,
            ripgrep,
        },
        files,
    ))
}
impl Search {
    fn matched_parts(
        &self,
        row: &[u8],
        budget: &mut Budget,
        mut emit: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        if self.alternatives.is_empty() {
            for m in self.re.find_iter(row) {
                budget.tick()?;
                if !m.is_empty() {
                    emit(m.as_bytes())?;
                }
            }
            return Ok(());
        }
        // Use the longest match at the earliest position. Cache the next
        // match so a failed alternative is never rescanned on a long row.
        let mut hits: Vec<_> = self.alternatives.iter().map(|r| r.find(row)).collect();
        while let Some(m) = hits
            .iter()
            .flatten()
            .min_by_key(|m| (m.start(), core::cmp::Reverse(m.end())))
        {
            budget.tick()?;
            let next = if m.is_empty() {
                m.end() + 1
            } else {
                emit(m.as_bytes())?;
                m.end()
            };
            if next >= row.len() {
                break;
            }
            for (hit, r) in hits.iter_mut().zip(&self.alternatives) {
                if hit.is_some_and(|m| m.start() < next) {
                    *hit = r.find_at(row, next)
                }
            }
        }
        Ok(())
    }
    fn scan<I: IntoIterator<Item = B>, B: AsRef<[u8]>>(
        &self,
        label: &str,
        multi: bool,
        chunks: I,
        cancel: Cancel,
        mut emit: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<bool> {
        let has = |k| self.flags.contains(k);
        let mut budget = Budget::new(cancel);
        let mut count = 0;
        let mut n = 0u64;
        let mut line = |row: &[u8]| -> Result<bool> {
            budget.tick()?;
            n = n.checked_add(1).ok_or("too many lines")?;
            if self.re.is_match(row) == has('v') {
                return Ok(true);
            }
            count += 1;
            if has('q') || has('l') || has('L') {
                return Ok(false);
            }
            if !has('c') {
                let mut print = |part: &[u8]| -> Result<()> {
                    if multi {
                        emit(label.as_bytes())?;
                        emit(b":")?
                    }
                    if has('n') {
                        emit(format!("{n}:").as_bytes())?
                    }
                    emit(part)?;
                    emit(b"\n")
                };
                if has('o') {
                    if !has('v') {
                        self.matched_parts(row, &mut budget, print)?
                    }
                } else {
                    print(row)?
                }
            }
            Ok(count < self.max)
        };
        if self.max > 0 {
            records(chunks, cancel, &mut line)?;
        }
        if !has('q') {
            if has('l') || has('L') {
                if (count > 0) == has('l') {
                    emit(label.as_bytes())?;
                    emit(b"\n")?
                }
            } else if has('c') && (!self.ripgrep || count > 0) {
                if multi {
                    emit(label.as_bytes())?;
                    emit(b":")?
                }
                emit(format!("{count}\n").as_bytes())?
            }
        }
        Ok(count > 0)
    }
}
fn records<I: IntoIterator<Item = B>, B: AsRef<[u8]>>(
    chunks: I,
    cancel: Cancel,
    mut line: impl FnMut(&[u8]) -> Result<bool>,
) -> Result<()> {
    let mut partial = Vec::new();
    let mut chunks = chunks.into_iter();
    loop {
        check_cancel(cancel)?;
        let Some(chunk) = chunks.next() else { break };
        for part in chunk.as_ref().split_inclusive(|&b| b == b'\n') {
            let Some(row) = part.strip_suffix(b"\n") else {
                extend(&mut partial, part)?;
                continue;
            };
            if row.len() > LIMIT {
                return Err("record limit".into());
            }
            let more = if partial.is_empty() {
                line(row)?
            } else {
                extend(&mut partial, row)?;
                let more = line(&partial)?;
                partial.clear();
                more
            };
            if !more {
                return Ok(());
            }
        }
    }
    if !partial.is_empty() {
        line(&partial)?;
    }
    Ok(())
}

/// Filter stdin chunks, retaining at most one partial record. A sink error
/// stops the pipeline. No further chunks are pulled after -q, -m or -l
/// finishes. Use execute for named files.
pub fn grep_stream<I: IntoIterator<Item = B>, B: AsRef<[u8]>>(
    argv: &[&str],
    chunks: I,
    emit: impl FnMut(&[u8]) -> Result<()>,
) -> Result<i32> {
    grep_stream_with_cancel(argv, chunks, emit, &|| false)
}
/// Stop requesting chunks after interruption, including for negative matches.
pub fn grep_stream_with_cancel<I: IntoIterator<Item = B>, B: AsRef<[u8]>>(
    argv: &[&str],
    chunks: I,
    emit: impl FnMut(&[u8]) -> Result<()>,
    cancel: Cancel,
) -> Result<i32> {
    let Some((&cmd, args)) = argv.split_first() else {
        return Err("missing command".into());
    };
    if !matches!(tool(cmd), Some(Tool::Grep))
        || argv.len() > 1024
        || argv.iter().any(|s| s.len() > 65536 || s.contains('\0'))
        || argv.iter().map(|s| s.len()).sum::<usize>() > LIMIT
    {
        return Err("invalid grep argv".into());
    }
    let (search, files) =
        parse_search(cmd, args, |_| Err("pattern file needs a workspace".into()))?;
    if !files.is_empty() && files != ["-"] {
        return Err("file input needs a workspace".into());
    }
    let found = search.scan(
        "(standard input)",
        search.flags.contains('H'),
        chunks,
        cancel,
        emit,
    )?;
    Ok(i32::from(!found))
}
pub(super) fn grep(c: &mut Context, cmd: &str, args: &[&str]) -> Result<()> {
    let (search, files) = parse_search(cmd, args, |p| c.input(p).map(Cow::into_owned))?;
    let has = |k| search.flags.contains(k);
    let files = operands(files);
    let multi = has('H') || files.len() > 1 && !has('h');
    let mut found = false;
    let mut error = false;
    for p in files {
        let data = match c.input(p) {
            Ok(b) => b,
            Err(e) => {
                check_cancel(c.cancel)?;
                error = true;
                if !has('s') {
                    c.error(2, &format!("{cmd}: {e}"))
                }
                continue;
            }
        };
        let label = if p == "-" { "(standard input)" } else { p };
        found |= search.scan(label, multi, data.chunks(16384), c.cancel, |b| c.emit(b))?;
        if found && has('q') {
            c.status = 0;
            return Ok(());
        }
    }
    c.status = if error { 2 } else { i32::from(!found) };
    Ok(())
}

enum Address {
    Line(usize),
    Last,
    Pattern(Regex),
}
impl Address {
    fn matches(&self, n: usize, last: bool, row: &[u8]) -> bool {
        match self {
            Self::Line(i) => n == *i,
            Self::Last => last,
            Self::Pattern(re) => re.is_match(row),
        }
    }
    fn parse(s: &mut &str, extended: bool) -> Result<Option<Self>> {
        if let Some(v) = s.strip_prefix('$') {
            *s = v;
            return Ok(Some(Self::Last));
        }
        if let Some(v) = s.strip_prefix('/') {
            *s = v;
            let p = part(s, '/')?;
            return Ok(Some(Self::Pattern(regex(
                &if extended { p } else { basic(&p)? },
                false,
            )?)));
        }
        let n = s.bytes().take_while(u8::is_ascii_digit).count();
        if n == 0 {
            return Ok(None);
        }
        let i = s[..n].parse().map_err(|_| "invalid line number")?;
        *s = &s[n..];
        Ok(Some(Self::Line(i)))
    }
}
fn part(s: &mut &str, sep: char) -> Result<String> {
    let mut v = String::new();
    let mut it = s.char_indices();
    while let Some((i, ch)) = it.next() {
        if ch == sep {
            *s = &s[i + ch.len_utf8()..];
            return Ok(v);
        }
        if ch == '\\' {
            let (_, n) = it.next().ok_or("trailing escape")?;
            if n != sep {
                v.push('\\')
            }
            v.push(n)
        } else {
            v.push(ch)
        }
    }
    Err("unterminated expression".into())
}
enum Action {
    Print,
    Delete,
    Quit,
    Sub {
        re: Regex,
        to: String,
        global: bool,
        print: bool,
        nth: usize,
    },
}
struct Edit {
    start: Option<Address>,
    end: Option<Address>,
    active: bool,
    invert: bool,
    action: Action,
}
fn edits(mut s: &str, extended: bool, ops: &mut Vec<Edit>) -> Result<()> {
    while !s.is_empty() {
        s = s.trim_start_matches([';', '\n', ' ', '\t']);
        if s.is_empty() {
            break;
        }
        let start = Address::parse(&mut s, extended)?;
        let end = if let Some(v) = s.strip_prefix(',') {
            s = v;
            Some(Address::parse(&mut s, extended)?.ok_or("missing address")?)
        } else {
            None
        };
        s = s.trim_start();
        let invert = s.starts_with('!');
        if invert {
            s = s[1..].trim_start()
        }
        let Some(op) = s.chars().next() else {
            return Err("missing command".into());
        };
        s = &s[op.len_utf8()..];
        let action = match op {
            'p' => Action::Print,
            'd' => Action::Delete,
            'q' => Action::Quit,
            's' => {
                let sep = s.chars().next().ok_or("missing separator")?;
                s = &s[sep.len_utf8()..];
                let pat = part(&mut s, sep)?;
                let to = part(&mut s, sep)?;
                let i = s.find([';', '\n']).unwrap_or(s.len());
                let flags = s[..i].trim();
                s = &s[i..];
                if flags.chars().any(|x| !"gpiI0123456789".contains(x)) {
                    return Err("invalid substitution flags".into());
                }
                let digits: String = flags.chars().filter(char::is_ascii_digit).collect();
                let nth = if digits.is_empty() {
                    1
                } else {
                    digits.parse().map_err(|_| "invalid occurrence")?
                };
                let re = regex(
                    &if extended { pat } else { basic(&pat)? },
                    flags.contains(['i', 'I']),
                )?;
                if to.as_bytes().windows(2).any(|w| {
                    w[0] == b'\\'
                        && w[1].is_ascii_digit()
                        && usize::from(w[1] - 48) >= re.captures_len()
                }) {
                    return Err("invalid reference".into());
                }
                Action::Sub {
                    re,
                    to,
                    global: flags.contains('g'),
                    print: flags.contains('p'),
                    nth,
                }
            }
            _ => return Err(format!("unknown command '{op}'")),
        };
        if ops.len() >= 128 {
            return Err("script limit".into());
        }
        ops.push(Edit {
            start,
            end,
            active: false,
            invert,
            action,
        });
        s = s.trim_start_matches([' ', '\t']);
        if !s.is_empty() && !s.starts_with([';', '\n']) {
            return Err("extra characters after command".into());
        }
    }
    Ok(())
}
fn substitute(
    re: &Regex,
    to: &str,
    row: &[u8],
    global: bool,
    nth: usize,
    budget: &mut Budget,
) -> Result<Option<Vec<u8>>> {
    let mut out = vec![];
    let mut start = None;
    for (i, cap) in re.captures_iter(row).enumerate() {
        budget.tick()?;
        if i + 1 < nth {
            continue;
        }
        let m = cap.get(0).unwrap();
        extend(&mut out, &row[start.unwrap_or(0)..m.start()])?;
        let mut it = to.bytes();
        while let Some(b) = it.next() {
            match b {
                b'&' => extend(&mut out, m.as_bytes())?,
                b'\\' => match it.next().ok_or("trailing escape")? {
                    v @ b'0'..=b'9' => {
                        if let Some(p) = cap.get((v - 48) as usize) {
                            extend(&mut out, p.as_bytes())?
                        }
                    }
                    v => extend(
                        &mut out,
                        &[match v {
                            b'n' => 10,
                            b'r' => 13,
                            b't' => 9,
                            _ => v,
                        }],
                    )?,
                },
                _ => extend(&mut out, &[b])?,
            }
        }
        start = Some(m.end());
        if !global {
            break;
        }
    }
    if let Some(i) = start {
        extend(&mut out, &row[i..])?;
        Ok(Some(out))
    } else {
        Ok(None)
    }
}
pub(super) fn sed(c: &mut Context, args: &[&str]) -> Result<()> {
    let mut scripts = vec![];
    let mut files = vec![];
    let mut it = args.iter().copied();
    let (mut quiet, mut ext, mut inplace, mut end) = (false, false, None, false);
    while let Some(x) = it.next() {
        if !end && x == "--" {
            end = true;
            continue;
        }
        if end || !x.starts_with('-') || x == "-" {
            if scripts.is_empty() {
                scripts.push(x.to_string())
            } else {
                files.push(x)
            }
            continue;
        }
        for (i, k) in x.char_indices().skip(1) {
            match k {
                'E' | 'r' => ext = true,
                'n' => quiet = true,
                'i' => {
                    inplace = Some(&x[i + 1..]);
                    break;
                }
                'e' | 'f' => {
                    let v = if i + 1 == x.len() {
                        it.next().ok_or("missing script")?
                    } else {
                        &x[i + 1..]
                    };
                    scripts.push(if k == 'f' {
                        match c.read(v) {
                            Ok(src) => String::from_utf8(src).map_err(|_| "invalid script")?,
                            Err(e) => {
                                c.error(4, &format!("sed: {e}"));
                                return Ok(());
                            }
                        }
                    } else {
                        v.to_string()
                    });
                    break;
                }
                _ => return Err(format!("invalid option -- '{k}'")),
            }
        }
    }
    if scripts.is_empty() {
        return Err("missing expression".into());
    }
    let mut ops = vec![];
    for s in scripts {
        edits(&s, ext, &mut ops)?
    }
    // Compile the program before checking -i operands. A syntax error
    // exits 1, an unreadable input 2, and a fatal script/file error 4.
    if inplace.is_some() && files.is_empty() {
        c.error(4, "sed: no input files");
        return Ok(());
    }
    let files = operands(files);
    let mut n = 0;
    let mut budget = Budget::new(c.cancel);
    for (index, p) in files.iter().enumerate() {
        let data = match c.input(p) {
            Ok(data) => data,
            Err(e) => {
                check_cancel(c.cancel)?;
                c.error(2, &format!("sed: can't read {e}"));
                continue;
            }
        };
        if inplace.is_some() {
            n = 0;
            for op in &mut ops {
                op.active = false
            }
        }
        let mut out = vec![];
        let mut rows = data.split_inclusive(|b| *b == 10).peekable();
        let mut quit = false;
        while let Some(line) = rows.next() {
            let last = rows.peek().is_none() && (inplace.is_some() || index + 1 == files.len());
            n += 1;
            let mut row = line.strip_suffix(b"\n").unwrap_or(line).to_vec();
            let mut deleted = false;
            let emit = |out: &mut Vec<u8>, b: &[u8]| -> Result<()> {
                extend(out, b)?;
                if line.ends_with(b"\n") {
                    extend(out, b"\n")?
                }
                Ok(())
            };
            budget.tick()?;
            for edit in &mut ops {
                budget.tick()?;
                let matched =
                    edit.active || edit.start.as_ref().is_none_or(|a| a.matches(n, last, &row));
                if matched && let Some(stop) = &edit.end {
                    edit.active = match stop {
                        Address::Line(k) => n < *k,
                        Address::Pattern(_) if !edit.active => true,
                        _ => !stop.matches(n, last, &row),
                    };
                }
                if matched == edit.invert {
                    continue;
                }
                match &edit.action {
                    Action::Print => emit(&mut out, &row)?,
                    Action::Delete => {
                        deleted = true;
                        break;
                    }
                    Action::Quit => {
                        quit = true;
                        break;
                    }
                    Action::Sub {
                        re,
                        to,
                        global,
                        print,
                        nth,
                    } => {
                        if let Some(v) = substitute(re, to, &row, *global, *nth, &mut budget)? {
                            row = v;
                            if *print {
                                emit(&mut out, &row)?
                            }
                        }
                    }
                }
            }
            if !deleted && !quiet {
                emit(&mut out, &row)?
            }
            if quit {
                break;
            }
        }
        if let Some(backup) = inplace {
            if *p == "-" {
                c.error(4, "sed: cannot edit standard input");
                return Ok(());
            }
            let mode = c.file(&c.path(p)?).ok_or("missing file")?.mode;
            if !backup.is_empty() {
                c.write(&format!("{p}{backup}"), data.into_owned(), mode, true)?
            }
            c.write(p, out, mode, true)?
        } else {
            c.emit(&out)?
        }
        if quit {
            break;
        }
    }
    Ok(())
}
