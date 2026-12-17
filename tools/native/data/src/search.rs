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
pub(super) fn grep(c: &mut Context, cmd: &str, args: &[&str]) -> Result<()> {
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
                                String::from_utf8(c.input(v)?)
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
    let files = operands(files);
    let multi = has('H') || files.len() > 1 && !has('h');
    let mut found = false;
    let mut error = false;
    for p in files {
        let data = match c.input(p) {
            Ok(b) => b,
            Err(e) => {
                error = true;
                if !has('s') {
                    c.error(2, &format!("{cmd}: {e}"))
                }
                continue;
            }
        };
        let mut count = 0;
        let label = if p == "-" { "(standard input)" } else { p };
        for (i, line) in data.split_inclusive(|b| *b == 10).enumerate() {
            if count == max {
                break;
            }
            let row = line.strip_suffix(b"\n").unwrap_or(line);
            if re.is_match(row) == has('v') {
                continue;
            }
            count += 1;
            if has('q') {
                c.status = 0;
                return Ok(());
            }
            if has('l') || has('L') {
                break;
            }
            if has('c') {
                continue;
            }
            let mut print = |part: &[u8]| -> Result<()> {
                if multi {
                    c.emit(label.as_bytes())?;
                    c.emit(b":")?
                }
                if has('n') {
                    c.emit(format!("{}:", i + 1).as_bytes())?
                }
                c.emit(part)?;
                c.emit(b"\n")
            };
            if has('o') {
                if !has('v') {
                    for m in re.find_iter(row) {
                        if !m.is_empty() {
                            print(m.as_bytes())?
                        }
                    }
                }
            } else {
                print(row)?
            }
        }
        found |= count > 0;
        if has('l') || has('L') {
            if (count > 0) == has('l') {
                c.emit(label.as_bytes())?;
                c.emit(b"\n")?
            }
        } else if has('c') && !has('q') {
            if multi {
                c.emit(label.as_bytes())?;
                c.emit(b":")?
            }
            c.emit(format!("{count}\n").as_bytes())?
        }
    }
    c.status = if error {
        2
    } else if found {
        0
    } else {
        1
    };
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
) -> Result<Option<Vec<u8>>> {
    let mut out = vec![];
    let mut start = None;
    for (i, cap) in re.captures_iter(row).enumerate() {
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
                        String::from_utf8(c.read(v)?).map_err(|_| "invalid script")?
                    } else {
                        v.to_string()
                    });
                    break;
                }
                _ => return Err(format!("invalid option -- '{k}'")),
            }
        }
    }
    if scripts.is_empty() || inplace.is_some() && files.is_empty() {
        return Err("missing expression or file".into());
    }
    let mut ops = vec![];
    for s in scripts {
        edits(&s, ext, &mut ops)?
    }
    let files = operands(files);
    let mut n = 0;
    for (index, p) in files.iter().enumerate() {
        let data = c.input(p)?;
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
            for edit in &mut ops {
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
                        if let Some(v) = substitute(re, to, &row, *global, *nth)? {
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
                return Err("cannot edit standard input".into());
            }
            let mode = c.file(&c.path(p)?).ok_or("missing file")?.mode;
            if !backup.is_empty() {
                c.write(&format!("{p}{backup}"), &data, mode, true)?
            }
            c.write(p, &out, mode, true)?
        } else {
            c.emit(&out)?
        }
        if quit {
            break;
        }
    }
    Ok(())
}
