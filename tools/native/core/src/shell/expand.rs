//! Shell words retain their quoting until field splitting. Only unquoted
//! expansion results split, so escaped spaces and literal empty words survive.
use super::*;

#[derive(Default)]
pub(super) struct Expansion {
    pub(super) status: Option<i32>,
    pub(super) diagnostics: Vec<u8>,
}
#[derive(Default)]
struct Fields {
    current: String,
    words: Vec<String>,
    keep: bool,
    bytes: usize,
}
impl Fields {
    fn end(&mut self) -> Result<()> {
        if self.keep || !self.current.is_empty() {
            if self.words.len() >= MAX_ARGS {
                return Err("field count limit".into());
            }
            self.bytes += self.current.len();
            self.words.push(core::mem::take(&mut self.current));
            self.keep = false;
        }
        Ok(())
    }
    fn add(&mut self, value: &str, split: bool) -> Result<()> {
        if self.bytes + self.current.len() + value.len() > MAX_BYTES {
            return Err("expansion limit".into());
        }
        if split {
            let mut start = 0;
            for (i, _) in value.match_indices([' ', '\t', '\n']) {
                self.current.push_str(&value[start..i]);
                self.end()?;
                start = i + 1;
            }
            self.current.push_str(&value[start..]);
        } else {
            self.current.push_str(value);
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
    ) -> Result<String> {
        let mut fields = self.expand_text(raw, here, false, expansion)?;
        Ok(fields.pop().unwrap_or_default())
    }
    pub(super) fn words(&mut self, raw: &str, expansion: &mut Expansion) -> Result<Vec<String>> {
        let fields = self.expand_text(raw, false, true, expansion)?;
        if raw.contains(['\'', '"', '\\']) || !fields.iter().any(|f| f.contains(['*', '?'])) {
            return Ok(fields);
        }
        let mut out = Vec::new();
        let mut bytes = 0;
        for field in fields {
            let matched = self.glob(&field)?;
            bytes += matched.iter().map(String::len).sum::<usize>();
            if out.len() + matched.len() > MAX_ARGS || bytes > MAX_BYTES {
                return Err("wildcard limit".into());
            }
            out.extend(matched);
        }
        Ok(out)
    }
    fn expand_text(
        &mut self,
        mut raw: &str,
        here: bool,
        fields: bool,
        expansion: &mut Expansion,
    ) -> Result<Vec<String>> {
        let mut quote = None;
        let mut out = Fields::default();
        while !raw.is_empty() {
            if out.bytes + out.current.len() > MAX_BYTES {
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
                out.current.push(c);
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
                    out.current.push(c);
                }
                out.current.push(n);
                continue;
            }
            if c == '`' {
                return Err("backtick substitution unsupported".into());
            }
            if c != '$' {
                out.current.push(c);
                continue;
            }
            let split = fields && quote.is_none();
            if let Some(body) = raw.strip_prefix('(') {
                let i = close(body)?;
                let sub = body[..i].trim();
                let result = if sub.starts_with('<')
                    && matches!(lex(sub, 1)?.as_slice(), [Op("<"), Word(..)])
                {
                    self.substitution(&format!("cat {sub}"))?
                } else {
                    self.substitution(sub)?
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
                out.add(value, split)?;
                raw = &body[i + 1..];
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
                "@" if fields => {
                    for (i, s) in pos.iter().skip(1).enumerate() {
                        if i != 0 {
                            out.end()?
                        }
                        if !split {
                            out.keep = true
                        }
                        out.add(s, split)?;
                    }
                    continue;
                }
                "*" | "@" => {
                    tmp = pos[1..].join(" ");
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
                    out.current.push('$');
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
                out.add(def, split)?;
            } else if let Some(v) = value {
                out.add(v, split)?;
            } else if self.session.nounset {
                self.session.exiting = true;
                return Err(format!("{key}: unbound variable"));
            }
        }
        out.end()?;
        Ok(out.words)
    }
    fn substitution(&mut self, src: &str) -> Result<Output> {
        if self.depth >= 8 || self.left == 0 {
            return Err("substitution depth or budget".into());
        }
        let old = self.session.clone();
        self.depth += 1;
        self.left -= 1;
        self.session.errexit = false;
        let combined = core::mem::replace(&mut self.combined, false);
        let result = self.script(src, &mut Input::default());
        self.combined = combined;
        self.depth -= 1;
        *self.session = old;
        result
    }
}
