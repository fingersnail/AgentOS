//! The v1 request contains a finite input stream. Execute interactive
//! statements on the same VM as the startup script. A host driving a live
//! terminal can instead retain Interpreter and submit complete cells.
use super::*;

impl Vm<'_> {
    pub(crate) fn display_result(&mut self, value: V) -> R<()> {
        if value != Nil {
            let text = self.str_value(&value, true)?;
            push(&mut self.fs.out, text.as_bytes())?;
            push(&mut self.fs.out, b"\n")?;
            self.define("_", value);
        }
        Ok(())
    }

    pub(super) fn console_error(&mut self, err: String) -> R<()> {
        // Parsing errors are local to a statement. Process cancellation and
        // exhausted budgets must not be converted to successful EOF.
        if self.interrupted
            || err == "KeyboardInterrupt"
            || err.starts_with("MemoryError")
            || err.starts_with("TimeoutError")
        {
            return Err(err);
        }
        push(&mut self.fs.err, err.as_bytes())?;
        push(&mut self.fs.err, b"\n")
    }

    pub(super) fn console(&mut self, banner: bool) -> R<i32> {
        if banner {
            push(&mut self.fs.err, b"Python 3 (AgentOS native subset)\n")?;
        }
        self.console_echo = true;
        let text = source(&core::mem::take(&mut self.fs.input))?
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        self.charge(text.len().saturating_mul(8))?;
        let mut lines = text.split_inclusive('\n');
        let mut cell = String::new();
        let mut suite = false;
        let mut scan_left = MAX * 4;
        loop {
            self.tick()?;
            push(
                &mut self.fs.err,
                if cell.is_empty() { b">>> " } else { b"... " },
            )?;
            let last = lines.next();
            if let Some(line) = last {
                limited(cell.len().saturating_add(line.len()), MAX / 2)?;
                cell.push_str(line);
                if !line.ends_with('\n') {
                    continue;
                }
                if suite && line != "\n" {
                    continue;
                }
            } else {
                push(&mut self.fs.err, b"\n")?;
                if cell.is_empty() {
                    return Ok(0);
                }
            }
            // Bound repeated tokenization across unfinished expressions.
            scan_left = scan_left
                .checked_sub(cell.len())
                .ok_or("MemoryError: console input limit")?;
            let result = match syntax::interactive(&cell, last.is_none(), &mut suite) {
                Ok(None) => continue,
                Ok(Some(body)) => self.run(&body),
                Err(e) => Err(e),
            };
            cell.clear();
            suite = false;
            match result {
                Ok(Next) => {}
                Ok(_) => self.console_error("SyntaxError: flow outside block".into())?,
                Err(e) if e.starts_with("SystemExit: ") => {
                    return e[12..]
                        .parse::<i32>()
                        .map(|n| n & 255)
                        .map_err(|_| e[12..].into());
                }
                Err(e) => self.console_error(e)?,
            }
        }
    }
}
