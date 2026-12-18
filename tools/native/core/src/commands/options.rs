//! Parse interpreter flags and the matching set builtin in one place.
use super::*;

#[derive(Default)]
pub(super) struct Options {
    errexit: bool,
    nounset: bool,
    pipefail: bool,
    auto_export: bool,
    command: bool,
    input: bool,
}
impl Options {
    fn flag(&mut self, flags: &str, args: &mut &[String], startup: bool) -> Result<()> {
        let on = flags.starts_with('-');
        if flags.len() < 2 || !on && !flags.starts_with('+') {
            return Err("expected shell option".into());
        }
        for c in flags[1..].chars() {
            match c {
                'a' => self.auto_export = on,
                'e' => self.errexit = on,
                'u' => self.nounset = on,
                'o' => {
                    let Some((name, rest)) = args.split_first() else {
                        return Err("expected option name".into());
                    };
                    *args = rest;
                    match name.as_str() {
                        "allexport" => self.auto_export = on,
                        "nounset" => self.nounset = on,
                        "errexit" => self.errexit = on,
                        "pipefail" => self.pipefail = on,
                        _ => return Err("unsupported shell option".into()),
                    }
                }
                'c' if startup && on => self.command = true,
                's' if startup && on => self.input = true,
                _ => return Err("unsupported shell option".into()),
            }
        }
        Ok(())
    }
    pub(super) fn apply(&self, s: &mut Session) {
        s.auto_export = self.auto_export;
        s.errexit = self.errexit;
        s.nounset = self.nounset;
        s.pipefail = self.pipefail;
    }
}
impl Context<'_> {
    pub(super) fn set_options(&mut self, mut args: &[String]) -> Result<()> {
        if args.is_empty() {
            return Err("set: expected options".into());
        }
        let mut opts = Options {
            errexit: self.session.errexit,
            nounset: self.session.nounset,
            pipefail: self.session.pipefail,
            auto_export: self.session.auto_export,
            ..Default::default()
        };
        while let Some((flags, rest)) = args.split_first() {
            args = rest;
            if flags == "--" {
                self.session.positional.truncate(1);
                self.session.positional.extend_from_slice(args);
                break;
            }
            opts.flag(flags, &mut args, false)?;
        }
        opts.apply(self.session);
        Ok(())
    }

    pub(super) fn interpreter(
        &mut self,
        cmd: &str,
        mut args: &[String],
        stdin: &mut Input<'_>,
    ) -> Result<Output> {
        let mut opts = Options::default();
        while let Some((arg, rest)) = args.split_first() {
            if arg == "--" || arg == "-" {
                args = rest;
                break;
            }
            if !arg.starts_with(['-', '+']) {
                break;
            }
            args = rest;
            if let Err(e) = opts.flag(arg, &mut args, true) {
                return Ok(Output::error(2, e));
            }
        }
        if opts.command {
            let Some((source, rest)) = args.split_first() else {
                return Ok(Output::error(2, "-c requires a command"));
            };
            let (zero, args) = rest
                .split_first()
                .map_or((cmd, &[][..]), |(k, a)| (k.as_str(), a));
            return self.subshell(zero, args, source, stdin, opts);
        }
        if !opts.input
            && let Some((file, rest)) = args.split_first()
        {
            return self.script_file(
                file,
                self.file_target(file, Open::Read)?,
                rest,
                stdin,
                Some(opts),
            );
        }
        let bytes = stdin.take();
        if bytes.contains(&0) {
            return Ok(Output::error(126, "binary script rejected"));
        }
        self.subshell(
            cmd,
            args,
            core::str::from_utf8(&bytes).map_err(|_| "invalid script")?,
            &mut Input::default(),
            opts,
        )
    }
}
