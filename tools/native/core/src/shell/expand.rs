//! Shell words retain their quoting until field splitting. Only unquoted
//! expansion results split, so escaped spaces and literal empty words survive.
use super::*;

#[derive(Default)]
pub(super) struct Expansion {
    pub(super) status: Option<i32>,
    pub(super) diagnostics: Vec<u8>,
}
#[derive(Default)]
struct Field {
    value: String,
    // A byte mask is needed only for words containing quoted wildcards.
    quoted: Vec<u8>,
}
impl Field {
    fn push(&mut self, ch: char, quoted: bool) {
        if quoted && matches!(ch, '*' | '?') {
            self.quoted.resize(self.value.len() + 1, 0);
            self.quoted[self.value.len()] = 1;
        }
        self.value.push(ch);
    }
}
#[derive(Default)]
struct Fields {
    current: Field,
    words: Vec<Field>,
    keep: bool,
    bytes: usize,
    expanded: usize,
    separators: Option<[bool; 128]>,
    after_white: bool,
}
impl Fields {
    fn present(&self) -> bool {
        self.keep || !self.current.value.is_empty()
    }
    fn end(&mut self) -> Result<()> {
        if self.present() {
            if self.bytes + self.current.value.len() > MAX_BYTES {
                return Err("expansion limit".into());
            }
            if self.words.len() >= MAX_ARGS {
                return Err("field count limit".into());
            }
            self.bytes += self.current.value.len();
            self.words.push(core::mem::take(&mut self.current));
            self.keep = false;
        }
        Ok(())
    }
    fn add(&mut self, value: &str, split: bool, session: &Session) -> Result<()> {
        self.expanded += value.len();
        if self.expanded > MAX_BYTES
            || self.bytes + self.current.value.len() + value.len() > MAX_BYTES
        {
            return Err("expansion limit".into());
        }
        if !split {
            if !value.contains(['*', '?']) {
                self.current.value.push_str(value);
                return Ok(());
            }
            for c in value.chars() {
                self.current.push(c, true);
            }
            return Ok(());
        }
        if self.separators.is_none() {
            let ifs = session.value("IFS").map_or(" \t\n", String::as_str);
            if !ifs.is_ascii() || ifs.len() > MAX_ARGS {
                return Err("unsupported IFS".into());
            }
            let mut sep = [false; 128];
            for b in ifs.bytes() {
                sep[usize::from(b)] = true;
            }
            self.separators = Some(sep);
        }
        // Adjacent IFS whitespace belongs to the same delimiter as a
        // non-whitespace separator, even across adjacent expansions.
        for c in value.chars() {
            if !c.is_ascii()
                || !self
                    .separators
                    .as_ref()
                    .is_some_and(|table| table[c as usize])
            {
                self.current.push(c, false);
            } else if matches!(c, ' ' | '\t' | '\n') {
                self.after_white |= self.present();
                self.end()?;
            } else {
                self.keep |= !self.after_white;
                self.end()?;
                self.after_white = false;
            }
        }
        Ok(())
    }
}

impl Context<'_> {
    pub(super) fn scalar(
        &mut self,
        raw: &str,
        here: bool,
        expansion: &mut Expansion,
        stdin: &mut Input<'_>,
    ) -> Result<String> {
        let mut fields = self.expand_text(raw, here, false, expansion, stdin)?;
        Ok(fields.pop().unwrap_or_default().value)
    }
    pub(super) fn words(
        &mut self,
        raw: &str,
        expansion: &mut Expansion,
        stdin: &mut Input<'_>,
    ) -> Result<Vec<String>> {
        let fields = self.expand_text(raw, false, true, expansion, stdin)?;
        let mut out = Vec::new();
        let mut bytes = 0;
        for field in fields {
            if !field.value.contains(['*', '?']) {
                bytes += field.value.len();
                out.push(field.value);
            } else {
                let matched = self.glob_quoted(&field.value, &field.quoted)?;
                bytes += matched.iter().map(String::len).sum::<usize>();
                out.extend(matched);
            }
            if out.len() > MAX_ARGS || bytes > MAX_BYTES {
                return Err("wildcard limit".into());
            }
        }
        Ok(out)
    }
    fn expand_text(
        &mut self,
        mut raw: &str,
        here: bool,
        fields: bool,
        expansion: &mut Expansion,
        stdin: &mut Input<'_>,
    ) -> Result<Vec<Field>> {
        let mut quote = None;
        let mut out = Fields::default();
        while !raw.is_empty() {
            if out.bytes + out.current.value.len() > MAX_BYTES {
                return Err("expansion limit".into());
            }
            let c = raw.chars().next().unwrap();
            raw = &raw[c.len_utf8()..];
            if quote == Some(c) {
                quote = None;
                continue;
            }
            if !here && quote.is_none() && matches!(c, '\'' | '"') {
                quote = Some(c);
                if c != '"' || !fields || !(raw.starts_with("$@\"") || raw.starts_with("${@}\"")) {
                    out.keep = true;
                }
                continue;
            }
            if quote == Some('\'') {
                out.current.push(c, true);
                continue;
            }
            if c == '\\' {
                let n = raw.chars().next().ok_or("unfinished escape")?;
                raw = &raw[n.len_utf8()..];
                if here && n == '\n' {
                    continue;
                }
                if here && !matches!(n, '$' | '\\' | '`')
                    || quote.is_some() && !matches!(n, '$' | '"' | '\\' | '`')
                {
                    out.current.push(c, here || quote.is_some());
                }
                out.current.push(n, true);
                continue;
            }
            let split = fields && quote.is_none();
            let legacy;
            let substitution = if c == '`' {
                let i = backtick_end(raw)?;
                let mut chars = raw[..i].chars().peekable();
                let mut body = String::new();
                while let Some(ch) = chars.next() {
                    if ch == '\\'
                        && let Some(&n) = chars.peek()
                        && (matches!(n, '$' | '`' | '\\') || quote.is_some() && n == '"')
                    {
                        body.push(n);
                        chars.next();
                    } else {
                        body.push(ch);
                    }
                }
                legacy = body;
                raw = &raw[i + 1..];
                Some(legacy.as_str())
            } else if c != '$' {
                out.current.push(c, here || quote.is_some());
                continue;
            } else if let Some(body) = raw.strip_prefix('(') {
                let i = close(body)?;
                raw = &body[i + 1..];
                if let Some(expr) = body[..i]
                    .strip_prefix('(')
                    .and_then(|s| s.strip_suffix(')'))
                {
                    let value = arithmetic::evaluate(expr, self.session).inspect_err(|_| {
                        self.session.exiting = true;
                    })?;
                    out.add(&value.to_string(), split, self.session)?;
                    continue;
                }
                Some(&body[..i])
            } else {
                None
            };
            if let Some(sub) = substitution {
                let sub = sub.trim();
                let result = if c == '$'
                    && sub.starts_with('<')
                    && matches!(lex(sub, 1)?.as_slice(), [Op("<"), Word(..)])
                {
                    self.substitution(&format!("cat {sub}"), stdin)?
                } else {
                    self.substitution(sub, stdin)?
                };
                expansion.status = Some(result.status);
                if expansion.diagnostics.len() + result.stderr.len() > MAX_BYTES {
                    return Err("substitution diagnostics limit".into());
                }
                expansion.diagnostics.extend(result.stderr);
                let value = core::str::from_utf8(&result.stdout)
                    .map_err(|_| "binary substitution")?
                    .trim_end_matches('\n');
                if value.contains('\0') {
                    return Err("binary substitution".into());
                }
                out.add(value, split, self.session)?;
                continue;
            }
            let key = if let Some(s) = raw.strip_prefix('{') {
                let (k, t) = s.split_once('}').ok_or("unterminated parameter")?;
                raw = t;
                k
            } else {
                let n = if raw.as_bytes().first().is_some_and(|b| {
                    b.is_ascii_digit() || matches!(*b, b'?' | b'!' | b'@' | b'*' | b'#')
                }) {
                    1
                } else {
                    raw.bytes()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_')
                        .count()
                };
                let k = &raw[..n];
                raw = &raw[n..];
                k
            };
            let (key, default) = key
                .split_once(":-")
                .map_or((key, None), |(k, v)| (k, Some(v)));
            let pos = &self.session.positional;
            let tmp;
            let value = match key {
                "@" | "*" if fields && (split || key == "@") => {
                    let sep = self
                        .session
                        .value("IFS")
                        .map_or(" ", String::as_str)
                        .get(..1)
                        .unwrap_or("");
                    for (i, s) in pos.iter().skip(1).enumerate() {
                        if i != 0 {
                            if split && !sep.is_empty() {
                                out.add(sep, true, self.session)?;
                            } else {
                                out.end()?;
                            }
                        }
                        if !split {
                            out.keep = true
                        }
                        out.add(s, split, self.session)?;
                    }
                    continue;
                }
                "*" | "@" => {
                    let sep = if key == "*" {
                        self.session
                            .value("IFS")
                            .map_or(" ", |s| &s[..s.chars().next().map_or(0, char::len_utf8)])
                    } else {
                        " "
                    };
                    tmp = pos[1..].join(sep);
                    Some(&tmp)
                }
                "#" => {
                    tmp = (pos.len() - 1).to_string();
                    Some(&tmp)
                }
                "?" => {
                    tmp = self.session.status.to_string();
                    Some(&tmp)
                }
                "!" => {
                    tmp = self
                        .session
                        .last_pid
                        .map(|p| p.to_string())
                        .unwrap_or_default();
                    (!tmp.is_empty()).then_some(&tmp)
                }
                "PWD" => Some(&self.session.cwd),
                "" => {
                    out.current.push('$', false);
                    continue;
                }
                k if k.bytes().all(|b| b.is_ascii_digit()) => {
                    pos.get(k.parse::<usize>().map_err(|_| "invalid argument number")?)
                }
                k if ident(k) => self.session.value(k),
                _ => return Err("unsupported parameter".into()),
            };
            if let Some(def) = default
                && value.is_none_or(|v| v.is_empty())
            {
                if def.contains(['$', '`']) {
                    return Err("nested parameter default unsupported".into());
                }
                out.add(def, split, self.session)?;
            } else if let Some(v) = value {
                out.add(v, split, self.session)?;
            } else if self.session.nounset {
                self.session.exiting = true;
                return Err(format!("{key}: unbound variable"));
            }
        }
        out.end()?;
        Ok(out.words)
    }
    fn substitution(&mut self, src: &str, stdin: &mut Input<'_>) -> Result<Output> {
        if self.depth >= 8 || self.left == 0 {
            return Err("substitution depth or budget".into());
        }
        let old = self.session.clone();
        self.depth += 1;
        self.left -= 1;
        self.session.errexit = false;
        let combined = core::mem::replace(&mut self.combined, false);
        // The child owns a copy of shell variables but inherits the open
        // input description. A read advances the caller's cursor, while
        // an explicit redirect inside the substitution replaces it locally.
        let result = self.script(src, stdin);
        self.combined = combined;
        self.depth -= 1;
        *self.session = old;
        result
    }
}
