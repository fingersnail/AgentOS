use super::*;
#[derive(PartialEq, Debug, Clone)]
enum Token {
    Word(String),
    Op(&'static str),
    Here(String, bool),
}
use Token::*;

/// A saved shell turn owns the parsed input, command budget and output.
/// Suspending never replays side effects or borrows a worker's stack.
pub struct Script {
    session: Session,
    tokens: Vec<Token>,
    cursor: Cursor,
    fuel: usize,
}
pub enum Step {
    Done(Session, Output),
    Sleep { script: Script, nanoseconds: u64 },
}
struct Cursor {
    out: Output,
    published: usize,
    flow: &'static str,
    branches: Vec<(bool, bool, bool)>,
    active: bool,
    index: usize,
}
impl Default for Cursor {
    fn default() -> Self {
        Self {
            out: Output::default(),
            published: 0,
            flow: ";",
            branches: vec![],
            active: true,
            index: 0,
        }
    }
}
impl Script {
    pub fn new(session: Session, source: &str) -> Result<Self> {
        if source.len() > MAX_BYTES || source.contains('\0') {
            return Err("invalid shell input".into());
        }
        Ok(Self {
            session,
            tokens: lex(source)?,
            cursor: Cursor::default(),
            fuel: 4096,
        })
    }
    /// Hand the activity owner only the bytes since the previous suspension.
    /// Removing bytes never replenishes the script's output budget.
    pub fn take_output(&mut self) -> Output {
        let out = core::mem::take(&mut self.cursor.out);
        self.cursor.published += out.stdout.len() + out.stderr.len();
        self.cursor.out.status = out.status;
        out
    }
    pub fn advance(mut self, fs: &mut dyn Workspace) -> Step {
        let mut ctx = Context {
            fs,
            session: &mut self.session,
            left: self.fuel,
            depth: 1,
            delay: None,
        };
        let out = ctx.resume_block(&self.tokens, b"", Some(&mut self.cursor));
        self.fuel = ctx.left;
        if let Some(nanoseconds) = ctx.delay.filter(|n| *n > 0) {
            return Step::Sleep {
                script: self,
                nanoseconds,
            };
        }
        let out = out.unwrap_or_else(|e| Output::error(1, e));
        self.session.status = out.status;
        Step::Done(self.session, out)
    }
}

pub(super) fn duration(args: &[String]) -> Result<u64> {
    if args.is_empty() {
        return Err("sleep: missing operand".into());
    }
    fn parse(s: &str) -> Option<u64> {
        let (v, unit) = match s.as_bytes().last()? {
            b's' => (&s[..s.len() - 1], 1u64),
            b'm' => (&s[..s.len() - 1], 60),
            b'h' => (&s[..s.len() - 1], 3600),
            b'd' => (&s[..s.len() - 1], 86400),
            _ => (s, 1),
        };
        let (whole, fraction) = v.split_once('.').unwrap_or((v, ""));
        if (whole.is_empty() && fraction.is_empty())
            || fraction.len() > 9
            || !whole
                .bytes()
                .chain(fraction.bytes())
                .all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let seconds = if whole.is_empty() {
            0
        } else {
            whole.parse::<u64>().ok()?
        };
        let nanos = if fraction.is_empty() {
            0
        } else {
            fraction.parse::<u64>().ok()? * 10u64.pow(9 - fraction.len() as u32)
        };
        seconds
            .checked_mul(1_000_000_000)?
            .checked_add(nanos)?
            .checked_mul(unit)
    }
    args.iter()
        .try_fold(0u64, |sum, v| sum.checked_add(parse(v)?))
        .ok_or_else(|| "sleep: invalid interval".into())
}
#[derive(Clone)]
enum Sink {
    Stdout,
    Stderr,
    File(String, bool),
}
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
                "2>&1", "1>&2", ">&2", "2>>", "2>", "&&", "||", ">>", "<<-", "<<", ";", "|", "<",
                ">", "\n", "&", "(", ")",
            ]
            .into_iter()
            .find(|o| rest.starts_with(o) && (!o.starts_with(['2', '1']) || word.is_empty()));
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
                // Bash's redirection-only substitution reads the named file.
                // The same redirection outside a substitution emits no bytes.
                let sub = body[..i].trim();
                let result =
                    if sub.starts_with('<') && matches!(lex(sub)?.as_slice(), [Op("<"), Word(_)]) {
                        self.run(&["sh".into(), "-c".into(), format!("cat {sub}")], &[])
                    } else {
                        self.run(&["sh".into(), "-c".into(), sub.into()], &[])
                    };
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
            } else if let Some(t) = raw.strip_prefix('!') {
                if let Some(pid) = self.session.last_pid {
                    out.push_str(&pid.to_string());
                } else if self.session.nounset {
                    return Err("!: unbound variable".into());
                }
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
                let (key, default) = key
                    .split_once(":-")
                    .map_or((key, None), |(k, v)| (k, Some(v)));
                if let Some(def) = default
                    && self.session.env.get(key).is_none_or(|v| v.is_empty())
                {
                    if def.contains(['$', '`']) {
                        return Err("nested parameter default unsupported".into());
                    }
                    out.push_str(def);
                } else if key.is_empty() {
                    out.push('$')
                } else if key == "PWD" {
                    out.push_str(&self.session.cwd)
                } else if let Some(v) = self.session.env.get(key) {
                    out.push_str(v)
                } else if !ident(key) && !key.bytes().all(|b| b.is_ascii_digit()) {
                    return Err("unsupported parameter".into());
                } else if self.session.nounset {
                    return Err(format!("{key}: unbound variable"));
                }
            }
            if out.len() > MAX_BYTES {
                return Err("expansion limit".into());
            }
        }
        Ok(out)
    }
    fn simple(&mut self, t: &[Token], stdin: &[u8], resumable: bool) -> Result<(Output, bool)> {
        let mut args = vec![];
        let mut input = None;
        let mut dst = Sink::Stdout;
        let mut err = Sink::Stderr;
        let mut it = t.iter();
        let mut bytes = 0usize;
        while let Some(a) = it.next() {
            match a {
                Word(w) => {
                    let val = self.expand(w)?;
                    let values = if !w.contains(['\'', '"', '\\'])
                        && val.contains(['*', '?'])
                        && !val.contains('=')
                    {
                        self.glob(&val)?
                    } else {
                        vec![val]
                    };
                    bytes += values.iter().map(String::len).sum::<usize>();
                    if bytes > MAX_BYTES || args.len() + values.len() > MAX_ARGS {
                        return Err("argument limit".into());
                    }
                    args.extend(values)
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
                Op("2>&1") => err = dst.clone(),
                Op("1>&2" | ">&2") => dst = err.clone(),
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
                            err = Sink::File(p, append)
                        } else {
                            dst = Sink::File(p, append)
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
        if resumable {
            self.delay = Some(0);
        }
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
        let mut written = None;
        let stdout = core::mem::take(&mut output.stdout);
        let stderr = core::mem::take(&mut output.stderr);
        for (target, mut data) in [(dst, stdout), (err, stderr)] {
            match target {
                Sink::Stdout => output.stdout.append(&mut data),
                Sink::Stderr => output.stderr.append(&mut data),
                Sink::File(p, append) if p != "/dev/null" => {
                    self.write(&p, &data, append || written.as_ref() == Some(&p))?;
                    written = Some(p);
                }
                _ => {}
            }
        }
        Ok((output, quit))
    }
    pub(super) fn script(&mut self, src: &str, stdin: &[u8]) -> Result<Output> {
        self.block(&lex(src)?, stdin)
    }
    // Loop bodies reuse the parsed tokens and share the same fuel and output
    // limits as their parent. An empty body must consume fuel too.
    fn for_loop(&mut self, t: &[Token], stdin: &[u8], run: bool) -> Result<(usize, Output)> {
        let [Word(_), Word(key), Word(kw), ..] = t else {
            return Err("invalid for loop".into());
        };
        if !ident(key) || kw != "in" {
            return Err("expected for NAME in".into());
        }
        let mut i = 3;
        let mut words = vec![];
        let mut bytes = 0;
        while let Some(Word(w)) = t.get(i) {
            if run {
                let value = self.expand(w)?;
                let values = if w.contains(['\'', '"', '\\']) {
                    vec![value]
                } else {
                    self.glob(&value)?
                };
                bytes += values.iter().map(String::len).sum::<usize>();
                if bytes > MAX_BYTES || words.len() + values.len() > MAX_ARGS {
                    return Err("loop argument limit".into());
                }
                words.extend(values);
            }
            i += 1;
        }
        while t.get(i) == Some(&Op(";")) {
            i += 1
        }
        if !matches!(t.get(i),Some(Word(w)) if w=="do") {
            return Err("missing do".into());
        }
        i += 1;
        let start = i;
        let mut depth = 1;
        while i < t.len() {
            if (i == start || t[i - 1] == Op(";"))
                && let Word(w) = &t[i]
            {
                if w == "for" {
                    depth += 1
                }
                if w == "done" {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
            }
            i += 1;
        }
        if i == t.len() {
            return Err("missing done".into());
        }
        let mut out = Output::default();
        for value in words {
            if self.left == 0 || self.depth >= 8 {
                return Err("loop limit".into());
            }
            self.left -= 1;
            if self.fs.cancelled() {
                return Ok((i + 1, Output::error(130, "cancelled")));
            }
            self.session.env.insert(key.clone(), value);
            self.depth += 1;
            let part = self.block(&t[start..i], stdin);
            self.depth -= 1;
            let mut part = part?;
            out.stdout.append(&mut part.stdout);
            out.stderr.append(&mut part.stderr);
            if out.stdout.len() + out.stderr.len() > MAX_BYTES {
                return Err("output limit".into());
            }
            out.status = part.status;
            if self.session.errexit && out.status != 0 {
                break;
            }
        }
        Ok((i + 1, out))
    }
    fn block(&mut self, tokens: &[Token], stdin: &[u8]) -> Result<Output> {
        self.resume_block(tokens, stdin, None)
    }
    fn resume_block(
        &mut self,
        tokens: &[Token],
        stdin: &[u8],
        mut resume: Option<&mut Cursor>,
    ) -> Result<Output> {
        let Cursor {
            mut out,
            published,
            mut flow,
            mut branches,
            mut active,
            index: mut i,
        } = resume
            .as_deref_mut()
            .map(core::mem::take)
            .unwrap_or_default();
        let mut pipe = None;
        let mut pipe_error = 0;
        while i < tokens.len() {
            if self.fs.cancelled() || self.fs.interrupted() {
                out.status = 130;
                return Ok(out);
            }
            if self.session.env.len() > MAX_ARGS
                || self
                    .session
                    .env
                    .iter()
                    .map(|(k, v)| k.len() + v.len())
                    .sum::<usize>()
                    > MAX_BYTES
            {
                return Err("environment limit".into());
            }
            if tokens[i] == Op(";") {
                i += 1;
                continue;
            }
            if let Word(w) = &tokens[i] {
                match w.as_str() {
                    "for" => {
                        let run = active
                            && match flow {
                                "&&" => self.session.status == 0,
                                "||" => self.session.status != 0,
                                _ => true,
                            };
                        let (taken, mut part) = self.for_loop(&tokens[i..], stdin, run)?;
                        i += taken;
                        if run {
                            self.session.status = part.status;
                            out.status = part.status;
                            out.stdout.append(&mut part.stdout);
                            out.stderr.append(&mut part.stderr);
                            if published + out.stdout.len() + out.stderr.len() > MAX_BYTES {
                                return Err("output limit".into());
                            }
                            if self.session.errexit && out.status != 0 {
                                return Ok(out);
                            }
                        }
                        flow = ";";
                        continue;
                    }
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
                        if !b.2 {
                            return Err("unexpected else".into());
                        }
                        active = b.0 && !b.1;
                        branches.last_mut().unwrap().1 = true;
                        i += 1;
                        continue;
                    }
                    "fi" => {
                        let b = branches.pop().ok_or("unexpected fi")?;
                        if !b.2 {
                            return Err("missing then".into());
                        }
                        active = b.0;
                        if active && !b.1 {
                            self.session.status = 0;
                            out.status = 0;
                        }
                        i += 1;
                        continue;
                    }
                    _ => {}
                }
            }
            let start = i;
            while i < tokens.len() && !matches!(tokens[i], Op(";" | "&&" | "||" | "|" | "&")) {
                i += 1
            }
            if start == i {
                return Err("unexpected operator".into());
            }
            let next = match tokens.get(i) {
                Some(Op(op)) => *op,
                _ => ";",
            };
            if !matches!(next, ";" | "&") && i + 1 >= tokens.len() {
                return Err("unfinished pipeline".into());
            }
            if next == "&" {
                if flow != ";" || self.depth != 1 || resume.is_none() {
                    return Err("background compound list unsupported".into());
                }
                if active {
                    let Word(name) = &tokens[start] else {
                        return Err("missing background command".into());
                    };
                    self.left = self.left.checked_sub(1).ok_or("command limit")?;
                    let child = Script {
                        session: self.session.clone(),
                        tokens: tokens[start..i].to_vec(),
                        cursor: Cursor::default(),
                        fuel: self.left,
                    };
                    self.session.last_pid = Some(self.fs.spawn(name, child)?);
                    self.session.status = 0;
                    out.status = 0;
                }
                i += 1;
                continue;
            }
            if active
                && match flow {
                    "&&" => self.session.status == 0,
                    "||" => self.session.status != 0,
                    _ => true,
                }
            {
                let incoming: Option<Vec<u8>> = pipe.take();
                let isolated = (next == "|" || flow == "|").then(|| self.session.clone());
                let (mut r, exit) = self
                    .simple(
                        &tokens[start..i],
                        incoming.as_deref().unwrap_or(stdin),
                        resume.is_some() && isolated.is_none(),
                    )
                    .unwrap_or_else(|e| (Output::error(1, e), false));
                let delay = self.delay.take().filter(|n| *n > 0 && r.status == 0);
                let exit = exit && isolated.is_none();
                if let Some(old) = isolated {
                    *self.session = old;
                }
                if next == "|" && r.status != 0 {
                    pipe_error = r.status;
                }
                if next != "|" {
                    if r.status == 0 && self.session.pipefail {
                        r.status = pipe_error;
                    }
                    pipe_error = 0;
                }
                self.session.status = r.status;
                out.status = r.status;
                out.stderr.append(&mut r.stderr);
                if next == "|" {
                    pipe = Some(r.stdout)
                } else {
                    out.stdout.append(&mut r.stdout)
                }
                if published + out.stdout.len() + out.stderr.len() > MAX_BYTES {
                    return Err("output limit".into());
                }
                if exit
                    || self.left == 0
                    || self.fs.cancelled()
                    || (self.session.errexit
                        && r.status != 0
                        && next == ";"
                        && branches.last().is_none_or(|b| b.2))
                {
                    return Ok(out);
                }
                if let (Some(owner), Some(ns)) = (resume.as_deref_mut(), delay) {
                    *owner = Cursor {
                        out,
                        published,
                        flow: next,
                        branches,
                        active,
                        index: i + 1,
                    };
                    self.delay = Some(ns);
                    return Ok(Output::default());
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
