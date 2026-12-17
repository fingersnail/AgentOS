//! Single-operand filters can consume a pinned revision. Pulling chunks
//! lazily keeps -q and -m from reading the remainder of a large file.
use super::*;
use wagent_native_data::{Counts, grep_stream_with_cancel};

const BLOCK: usize = 32 * 1024;

fn count(pages: &dyn Pages, flag: &str, stop: &dyn Fn() -> bool) -> Result<u64> {
    if flag == "-c" {
        return Ok(pages.size());
    }
    let mut counts = Counts::default();
    let mut bytes = vec![0; BLOCK];
    let mut pos = 0;
    while pos < pages.size() {
        if stop() {
            return Err("cancelled".into());
        }
        let n = (pages.size() - pos).min(BLOCK as u64) as usize;
        pages.read_exact_at(pos, &mut bytes[..n])?;
        counts.update(&bytes[..n])?;
        pos += n as u64;
    }
    let [lines, words, _, width] = counts.totals();
    Ok(match flag {
        "-l" => lines,
        "-w" => words,
        "-L" => width,
        _ => return Err("invalid wc flag".into()),
    })
}

fn grep(pages: &dyn Pages, argv: &[&str], stop: &dyn Fn() -> bool) -> Result<Output> {
    let mut pos = 0;
    let mut fault = None;
    let chunks = core::iter::from_fn(|| {
        if fault.is_some() || pos >= pages.size() || stop() {
            return None;
        }
        let n = (pages.size() - pos).min(BLOCK as u64) as usize;
        let mut chunk = vec![0; n];
        if let Err(e) = pages.read_exact_at(pos, &mut chunk) {
            fault = Some(e);
            return None;
        }
        pos += n as u64;
        Some(chunk)
    });
    let mut stdout = Vec::new();
    let result = grep_stream_with_cancel(
        argv,
        chunks,
        |part| {
            if part.len() > MAX_BYTES - stdout.len() {
                return Err("output limit".into());
            }
            stdout.extend_from_slice(part);
            Ok(())
        },
        stop,
    );
    // A read fault must not turn a partial final line into a successful match.
    if let Some(e) = fault {
        return Err(e);
    }
    match result {
        Ok(status) => Ok(Output {
            status,
            stdout,
            ..Output::default()
        }),
        Err(e) => Ok(Output::error(2, format!("{}: {e}", argv[0]))),
    }
}

impl Context<'_> {
    pub(super) fn filter_revision(
        &self,
        cmd: &str,
        args: &[String],
        files: &[&str],
    ) -> Result<Option<Output>> {
        let &[file] = files else {
            return Ok(None);
        };
        if file == "-" || file.is_empty() || args.last().map(String::as_str) != Some(file) {
            return Ok(None);
        }
        let options = &args[..args.len() - 1];
        match cmd {
            "wc" if options.len() == 1
                && matches!(options[0].as_str(), "-l" | "-c" | "-w" | "-L") =>
            {
                ()
            }
            // Preserve named-input semantics. File labels and external
            // patterns need the ordinary workspace-aware package parser.
            "grep" | "egrep" | "fgrep" | "rg"
                if !options.iter().any(|arg| {
                    matches!(arg.as_str(), "--with-filename" | "--files-with-matches")
                        || (!arg.starts_with("--")
                            && arg.starts_with('-')
                            && arg.contains(['l', 'L', 'H', 'f']))
                }) =>
            {
                ()
            }
            _ => return Ok(None),
        }
        let p = self.path(file)?;
        let Some(st) = self.fs.stat(&p)? else {
            return Ok(None);
        };
        if st.dir || st.mode & 0o400 == 0 {
            return Ok(None);
        }
        let Some(pages) = self.fs.snapshot(&p)? else {
            return Ok(None);
        };
        if pages.size() != st.len as u64 {
            return Err("file length changed".into());
        }
        let stop = || self.fs.cancelled() || self.fs.interrupted();
        let result = if cmd == "wc" {
            count(pages.as_ref(), &options[0], &stop)
                .map(|n| Output::bytes(format!("{n} {file}\n").into_bytes()))
        } else {
            let mut argv = vec![cmd];
            argv.extend(options.iter().map(String::as_str));
            grep(pages.as_ref(), &argv, &stop)
        };
        if stop() {
            return Ok(Some(Output::error(130, "cancelled")));
        }
        result.map(Some)
    }
}

#[test]
fn partial_filter_input_fault_is_not_eof() {
    struct Fault;
    impl Pages for Fault {
        fn size(&self) -> u64 {
            33000
        }
        fn read_exact_at(&self, pos: u64, data: &mut [u8]) -> Result<()> {
            if pos > 0 {
                return Err("cancelled".into());
            }
            data.fill(b'a');
            Ok(())
        }
    }
    assert_eq!(
        grep(&Fault, &["grep", "-q", "a"], &|| false).unwrap_err(),
        "cancelled"
    );
}
