//! A shell can read both local names and its environment. Only the latter
//! crosses an interpreter or package boundary. Temporary command assignments
//! shadow either kind without changing the parent's export attributes.
use super::*;

impl Session {
    pub(super) fn restore_env(&mut self, saved: Vec<(&str, Option<String>)>) {
        for (name, old) in saved.into_iter().rev() {
            if let Some(v) = old {
                self.env.insert(name.into(), v);
            } else {
                self.env.remove(name);
            }
        }
    }
    pub(super) fn value(&self, name: &str) -> Option<&String> {
        self.env.get(name).or_else(|| self.locals.get(name))
    }

    pub(super) fn assign(&mut self, name: &str, value: String) -> Result<()> {
        let exported =
            self.auto_export || self.env.contains_key(name) || self.declared.contains(name);
        self.bind(name, Some(value), exported)
    }
    // Reject the binding that crosses the limit before mutating a persistent
    // session. A failed assignment must leave room to run the next command.
    fn bind(&mut self, name: &str, value: Option<String>, exported: bool) -> Result<()> {
        let existing = self.value(name);
        let new = existing.is_none() && !self.declared.contains(name);
        let added = if new { name.len() } else { 0 } + value.as_ref().map_or(0, String::len);
        if self.variable_count() + usize::from(new) > MAX_ARGS
            || self.variable_bytes() + added > MAX_BYTES + existing.map_or(0, String::len)
        {
            return Err("environment limit".into());
        }
        self.unset(name);
        match (exported, value) {
            (true, Some(v)) => {
                self.env.insert(name.into(), v);
            }
            (false, Some(v)) => {
                self.locals.insert(name.into(), v);
            }
            (true, None) => {
                self.declared.insert(name.into());
            }
            (false, None) => {}
        }
        Ok(())
    }
    pub(super) fn unset(&mut self, name: &str) {
        self.env.remove(name);
        self.locals.remove(name);
        self.declared.remove(name);
    }

    pub(super) fn export_vars(&mut self, args: &[String]) -> Result<()> {
        let (remove, args) = match args {
            [flag, args @ ..] if flag == "-n" => (true, args),
            [flag, args @ ..] if flag == "--" => (false, args),
            _ => (false, args),
        };
        if args.is_empty() {
            return Err("export: expected variables".into());
        }
        for arg in args {
            let (name, value) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
            if !shell::ident(name) {
                return Err("export: invalid name".into());
            }
            let value = value
                .map(String::from)
                .or_else(|| self.value(name).cloned());
            self.bind(name, value, !remove)?;
        }
        Ok(())
    }
    fn variable_count(&self) -> usize {
        self.env.len() + self.locals.len() + self.declared.len()
    }
    fn variable_bytes(&self) -> usize {
        self.env
            .iter()
            .chain(&self.locals)
            .map(|(k, v)| k.len() + v.len())
            .sum::<usize>()
            + self.declared.iter().map(String::len).sum::<usize>()
    }
    pub(super) fn check_variables(&self) -> Result<()> {
        if self.variable_count() > MAX_ARGS || self.variable_bytes() > MAX_BYTES {
            return Err("environment limit".into());
        }
        Ok(())
    }
}
