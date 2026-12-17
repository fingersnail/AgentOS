//! Report the committed length and permissions without reading file contents.
use super::*;

impl Context<'_> {
    pub(super) fn stat_files(&self, args: &[String]) -> Result<Output> {
        let (fmt, paths) = match args {
            [flag, fmt, tail @ ..] if matches!(flag.as_str(), "-c" | "--format") => {
                (fmt.as_str(), tail)
            }
            [flag, tail @ ..] => (
                flag.strip_prefix("--format=")
                    .or_else(|| flag.strip_prefix("-c").filter(|s| !s.is_empty()))
                    .ok_or("stat: expected -c FORMAT")?,
                tail,
            ),
            _ => return Err("stat: expected -c FORMAT FILE...".into()),
        };
        let paths = match paths {
            [s, tail @ ..] if s == "--" => tail,
            [s, ..] if s.starts_with('-') && s != "-" => {
                return Err("stat: unsupported option".into());
            }
            paths => paths,
        };
        if paths.is_empty() {
            return Err("stat: missing operand".into());
        }
        let mut output = Output::default();
        for path in paths {
            if self.fs.cancelled() || self.fs.interrupted() {
                return Ok(Output::error(130, "cancelled"));
            }
            let info = self.path(path).and_then(|p| self.info(&p)).and_then(|s| {
                if !s.dir && path.ends_with('/') {
                    Err(format!("{path}: Not a directory"))
                } else {
                    Ok(s)
                }
            });
            let st = match info {
                Ok(st) => st,
                Err(e) => {
                    output.status = 1;
                    output
                        .stderr
                        .extend_from_slice(format!("stat: {e}\n").as_bytes());
                    if output.stderr.len() + output.stdout.len() > MAX_BYTES {
                        return Err("stat: output limit".into());
                    }
                    continue;
                }
            };
            // Directory size follows the same single-block convention as ls.
            let size = if st.dir { 4096 } else { st.len }.to_string();
            let mode = format!("{:o}", st.mode & 0o7777);
            let kind = if st.dir {
                "directory"
            } else if st.len == 0 {
                "regular empty file"
            } else {
                "regular file"
            };
            let mut bytes = fmt.as_bytes().iter();
            while let Some(&b) = bytes.next() {
                if b == b'%' {
                    let value = match bytes.next() {
                        Some(b'%') => "%",
                        Some(b's') => size.as_str(),
                        Some(b'a') => mode.as_str(),
                        Some(b'n') => path.as_str(),
                        Some(b'F') => kind,
                        _ => return Err("stat: unsupported format".into()),
                    };
                    output.stdout.extend_from_slice(value.as_bytes());
                } else {
                    output.stdout.push(b);
                }
                if output.stdout.len() + output.stderr.len() >= MAX_BYTES {
                    return Err("stat: output limit".into());
                }
            }
            output.stdout.push(b'\n');
        }
        Ok(output)
    }
}
