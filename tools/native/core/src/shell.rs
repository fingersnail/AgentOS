use super::*;
#[derive(PartialEq, Debug)]
enum Token {
    Word(String),
    Op(&'static str),
    Here(String, bool),
}
use Token::*;
// Bodies start after the entire command line. The delimiter undergoes quote
// removal only; any quoted character suppresses expansion in its body.
fn documents<'a>(mut rest: &'a str, tokens: &mut [Token]) -> Result<&'a str> {
    let mut i = 0;
    while i < tokens.len() {
        if !matches!(tokens[i], Op("<<" | "<<-")) {
            i += 1;
            continue;
        }
        let tabs = tokens[i] == Op("<<-");
        let Some(Word(delimiter)) = tokens.get(i + 1) else {
            return Err("missing here-document delimiter".into());
        };
        let mut name = String::new();
        let mut quote = None;
        let mut chars = delimiter.chars();
        while let Some(c) = chars.next() {
            if quote == Some(c) {
                quote = None
            } else if quote.is_none() && matches!(c, '\'' | '"') {
                quote = Some(c)
            } else if c == '\\' && quote != Some('\'') {
                name.push(chars.next().ok_or("invalid delimiter")?)
            } else {
                name.push(c)
            }
        }
        let expand = name == *delimiter;
        let mut body = String::new();
        loop {
            if rest.is_empty() {
                return Err("unterminated here-document".into());
            }
            let (line, next) = rest.split_once('\n').unwrap_or((rest, ""));
            let line = if tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            rest = next;
            if line == name {
                break;
            }
            body.push_str(line);
            body.push('\n');
        }
        tokens[i + 1] = Here(body, expand);
        i += 2;
    }
    Ok(rest)
}
fn lex(src: &str) -> Result<Vec<Token>> {
    let mut rest = src;
    let mut quote = None;
    let mut word = String::new();
    let mut tokens = vec![];
    let mut line = 0;
    while !rest.is_empty() {
        if tokens.len() > 4096 {
            return Err("too many tokens".into());
        }
        let ch = rest.chars().next().unwrap();
        if ch == '\\' && quote != Some('\'') {
            rest = &rest[1..];
            let n = rest.chars().next().ok_or("unfinished escape")?;
            if n != '\n' {
                word.push('\\');
                word.push(n)
            }
            rest = &rest[n.len_utf8()..];
            continue;
        }
        if matches!(ch, '\'' | '"') && (quote.is_none() || quote == Some(ch)) {
            quote = if quote.is_some() { None } else { Some(ch) };
            word.push(ch);
            rest = &rest[1..];
            continue;
        }
        if rest.starts_with("$(") && quote != Some('\'') {
            let i = close(&rest[2..])? + 3;
            word.push_str(&rest[..i]);
            rest = &rest[i..];
            continue;
        }
        if quote.is_none() {
            if word.is_empty() && ch == '#' {
                rest = rest.find('\n').map_or("", |n| &rest[n..]);
                continue;
            }
            let op = [
                "2>&1", "2>>", "2>", "&&", "||", ">>", "<<-", "<<", ";", "|", "<", ">", "\n", "&",
                "(", ")",
            ]
            .into_iter()
            .find(|o| rest.starts_with(o) && (!o.starts_with('2') || word.is_empty()));
            if ch.is_whitespace() || op.is_some() {
                if !word.is_empty() {
                    tokens.push(Word(core::mem::take(&mut word)))
                }
                if let Some(op) = op {
                    tokens.push(Op(if op == "\n" { ";" } else { op }));
                    rest = &rest[op.len()..];
                    if op == "\n" {
                        rest = documents(rest, &mut tokens[line..])?;
                        line = tokens.len();
                    }
                } else {
                    rest = &rest[ch.len_utf8()..]
                }
                continue;
            }
        }
        word.push(ch);
        rest = &rest[ch.len_utf8()..]
    }
    if quote.is_some() {
        return Err("unterminated quote".into());
    }
    if !word.is_empty() {
        tokens.push(Word(word))
    }
    Ok(tokens)
}
fn close(s: &str) -> Result<usize> {
    let mut q = None;
    let mut count = 1;
    let mut escape = false;
    for (i, c) in s.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        if c == '\\' && q != Some('\'') {
            escape = true;
            continue;
        }
        if q == Some(c) {
            q = None;
            continue;
        }
        if q.is_some() {
            continue;
        }
        match c {
            '\'' | '"' => q = Some(c),
            '(' => count += 1,
            ')' => {
                count -= 1;
                if count == 0 {
                    return Ok(i);
                }
            }
            _ => {}
        }
    }
    Err("unclosed substitution".into())
}
pub(crate) fn ident(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .enumerate()
            .all(|(i, c)| c == b'_' || c.is_ascii_alphabetic() || i != 0 && c.is_ascii_digit())
}
impl Context<'_> {
    fn expand(&mut self, raw: &str) -> Result<String> {
        self.expand_text(raw, false)
    }
    fn expand_text(&mut self, mut raw: &str, here: bool) -> Result<String> {
        let mut quote = None;
        let mut out = String::new();
        while !raw.is_empty() {
            let c = raw.chars().next().unwrap();
            raw = &raw[c.len_utf8()..];
            if quote == Some(c) {
                quote = None;
                continue;
            }
            if !here && quote.is_none() && matches!(c, '\'' | '"') {
                quote = Some(c);
                continue;
            }
            if quote == Some('\'') {
                out.push(c);
                continue;
            }
            if c == '\\' {
                let n = raw.chars().next().ok_or("unfinished escape")?;
                if here && n == '\n' {
                    raw = &raw[1..];
                    continue;
                }
                if here && !matches!(n, '$' | '\\' | '`')
                    || quote.is_some() && !matches!(n, '$' | '"' | '\\' | '`')
                {
                    out.push(c)
                }
                out.push(n);
                raw = &raw[n.len_utf8()..];
                continue;
            }
            if c == '`' {
                return Err("backtick substitution unsupported".into());
            }
            if c != '$' {
                out.push(c);
                continue;
            }
            if let Some(body) = raw.strip_prefix('(') {
                let i = close(body)?;
                let old = self.session.clone();
                let result = self.run(&["sh".into(), "-c".into(), body[..i].into()], &[]);
                *self.session = old;
                if result.status != 0 {
                    return Err(String::from_utf8_lossy(&result.stderr).into_owned());
                }
                out.push_str(
                    core::str::from_utf8(&result.stdout)
                        .map_err(|_| "binary substitution")?
                        .trim_end_matches('\n'),
                );
                raw = &body[i + 1..];
            } else if let Some(t) = raw.strip_prefix('?') {
                out.push_str(&self.session.status.to_string());
                raw = t
            } else {
                let key = if let Some(s) = raw.strip_prefix('{') {
                    let (k, t) = s.split_once('}').ok_or("unterminated parameter")?;
                    raw = t;
                    k
                } else {
                    let n = if raw.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                        1
                    } else {
                        raw.bytes()
                            .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_')
                            .count()
                    };
                    let key = &raw[..n];
                    raw = &raw[n..];
                    key
                };
                if key.is_empty() {
                    out.push('$')
                } else if key == "PWD" {
                    out.push_str(&self.session.cwd)
                } else if let Some(v) = self.session.env.get(key) {
                    out.push_str(v)
                } else if !ident(key) && !key.bytes().all(|b| b.is_ascii_digit()) {
                    return Err("unsupported parameter".into());
                }
            }
            if out.len() > MAX_BYTES {
                return Err("expansion limit".into());
            }
        }
        Ok(out)
    }
    fn simple(&mut self, t: &[Token], stdin: &[u8]) -> Result<(Output, bool)> {
        let mut args = vec![];
        let mut input = None;
        let mut dst = None;
        let mut err = None;
        let mut merge = false;
        let mut it = t.iter();
        let mut bytes = 0usize;
        while let Some(a) = it.next() {
            match a {
                Word(w) => {
                    let val = self.expand(w)?;
                    bytes += val.len();
                    if bytes > MAX_BYTES || args.len() >= MAX_ARGS {
                        return Err("argument limit".into());
                    }
                    args.push(val)
                }
                Op("<<" | "<<-") => {
                    let Some(Here(body, expand)) = it.next() else {
                        return Err("missing here-document".into());
                    };
                    input = Some(if *expand {
                        self.expand_text(body, true)?.into_bytes()
                    } else {
                        body.as_bytes().to_vec()
                    });
                }
                Here(..) => return Err("unexpected here-document".into()),
                Op("2>&1") => merge = true,
                Op(op @ (">" | ">>" | "2>" | "2>>" | "<")) => {
                    let Some(Word(w)) = it.next() else {
                        return Err("missing redirect operand".into());
                    };
                    let s = self.expand(w)?;
                    let p = if s == "/dev/null" { s } else { self.path(&s)? };
                    if *op == "<" {
                        input = Some(if p == "/dev/null" {
                            vec![]
                        } else {
                            self.read(&p)?
                        })
                    } else {
                        let append = op.ends_with(">>");
                        if p != "/dev/null" && !append {
                            self.write(&p, &[], false)?
                        }
                        if op.starts_with('2') {
                            err = Some((p, append))
                        } else {
                            dst = Some((p, append))
                        }
                    }
                }
                Op(op) => return Err(format!("unsupported operator {op}")),
            }
        }
        let mut saved = vec![];
        while let Some((k, v)) = args
            .first()
            .and_then(|x| x.split_once('='))
            .filter(|(k, _)| ident(k))
        {
            saved.push((k.to_string(), self.session.env.insert(k.into(), v.into())));
            args.remove(0);
        }
        if args.is_empty() {
            return Ok((Output::default(), false));
        }
        let quit = args[0] == "exit";
        let mut output = self.run(&args, input.as_deref().unwrap_or(stdin));
        for (k, old) in saved.into_iter().rev() {
            match old {
                Some(v) => {
                    self.session.env.insert(k, v);
                }
                None => {
                    self.session.env.remove(&k);
                }
            }
        }
        if merge {
            output.stdout.append(&mut output.stderr)
        }
        for (target, data) in [(dst, &mut output.stdout), (err, &mut output.stderr)] {
            if let Some((p, append)) = target {
                if p != "/dev/null" {
                    self.write(&p, data, append)?
                }
                data.clear()
            }
        }
        Ok((output, quit))
    }
    pub(super) fn script(&mut self, src: &str, stdin: &[u8]) -> Result<Output> {
        let tokens = lex(src)?;
        let mut out = Output::default();
        let mut flow = ";";
        let mut pipe = None;
        let mut branches: Vec<(bool, bool, bool)> = vec![];
        let mut active = true;
        let mut i = 0;
        while i < tokens.len() {
            if tokens[i] == Op(";") {
                i += 1;
                continue;
            }
            if let Word(w) = &tokens[i] {
                match w.as_str() {
                    "if" => {
                        branches.push((active, false, false));
                        i += 1;
                        continue;
                    }
                    "then" => {
                        let b = branches.last_mut().ok_or("unexpected then")?;
                        b.1 = self.session.status == 0;
                        b.2 = true;
                        active = b.0 && b.1;
                        i += 1;
                        continue;
                    }
                    "else" => {
                        let b = branches.last().ok_or("unexpected else")?;
                        active = b.0 && !b.1;
                        i += 1;
                        continue;
                    }
                    "fi" => {
                        let b = branches.pop().ok_or("unexpected fi")?;
                        if !b.2 {
                            return Err("missing then".into());
                        }
                        active = b.0;
                        i += 1;
                        continue;
                    }
                    _ => {}
                }
            }
            let start = i;
            while i < tokens.len() && !matches!(tokens[i], Op(";" | "&&" | "||" | "|")) {
                i += 1
            }
            if start == i {
                return Err("unexpected operator".into());
            }
            let next = match tokens.get(i) {
                Some(Op(op)) => *op,
                _ => ";",
            };
            if next != ";" && i + 1 >= tokens.len() {
                return Err("unfinished pipeline".into());
            }
            if active
                && match flow {
                    "&&" => self.session.status == 0,
                    "||" => self.session.status != 0,
                    _ => true,
                }
            {
                let incoming: Option<Vec<u8>> = pipe.take();
                let (mut r, exit) = self
                    .simple(&tokens[start..i], incoming.as_deref().unwrap_or(stdin))
                    .unwrap_or_else(|e| (Output::error(1, e), false));
                self.session.status = r.status;
                out.status = r.status;
                out.stderr.append(&mut r.stderr);
                if next == "|" {
                    pipe = Some(r.stdout)
                } else {
                    out.stdout.append(&mut r.stdout)
                }
                if exit || r.status == 125 || r.status == 130 {
                    return Ok(out);
                }
                if out.stdout.len() + out.stderr.len() > MAX_BYTES {
                    return Err("output limit".into());
                }
            } else if next == "|" {
                i += 1;
                while i < tokens.len() && !matches!(tokens[i], Op(";" | "&&" | "||")) {
                    i += 1
                }
                flow = match tokens.get(i) {
                    Some(Op(op)) => op,
                    _ => ";",
                };
                i += 1;
                continue;
            }
            flow = next;
            i += 1;
        }
        if !branches.is_empty() {
            return Err("missing fi".into());
        }
        Ok(out)
    }
}
