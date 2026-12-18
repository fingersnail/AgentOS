//! Optional routes for a dispatcher that can pin an input revision or
//! stage an opened redirection. No filesystem or descriptor access here.
use super::*;
use protocol::Pages;
use text::Field;

/// Borrowed from [Prepared::stream]. The caller resolves paths and checks
/// permissions, revision length and quotas before consuming any input.
pub enum Stream<'a> {
    /// One named file. Pin the path returned by [PageFilter::path].
    Pages(PageFilter<'a>),
    /// Only for direct stdout redirection. A dash denotes stdin.
    /// Pass the authorized bytes and destination budget to
    /// [codec::gunzip_into]. Commit the staged file only on success.
    Gunzip { input: &'a str },
}

/// A single parsed filter bound to its operand. This cannot be retargeted
/// by changing argv after input discovery.
pub struct PageFilter<'a> {
    pub(super) plan: &'a Prepared<'a>,
    pub(super) path: &'a str,
    pub(super) op: Filter<'a>,
}

pub(super) enum Filter<'a> {
    Grep(&'a search::Grep<'a>),
    Wc(Field),
}

// Filesystem failures must propagate to the caller. Treating a failed read
// as EOF could match an incomplete final line or publish partial counts.
enum Fault {
    Read(String),
    Command(String),
}
impl From<String> for Fault {
    fn from(s: String) -> Self {
        Self::Command(s)
    }
}

impl<'a> PageFilter<'a> {
    pub fn path(&self) -> &'a str {
        self.path
    }

    /// Read a pinned revision using one reusable 32 KiB buffer. Returns a
    /// command response (including no match, usage errors and status 130)
    /// or the original storage error. No partial result survives an error.
    pub fn run(&self, pages: &dyn Pages, cancelled: &dyn Fn() -> bool) -> Result<NativeResponse> {
        let cancel = latched(cancelled);
        if cancel() {
            return Ok(failure(130, "cancelled"));
        }
        let mut stdout = Vec::new();
        let result = match self.op {
            Filter::Grep(g) => g.scan_single(
                Some(self.path),
                |consume| read(pages, &cancel, consume),
                &cancel,
                |part| extend(&mut stdout, part),
            ),
            Filter::Wc(field) => {
                let mut counts = Counts::default();
                let value = if field == Field::Bytes {
                    Ok(pages.size())
                } else {
                    read(pages, &cancel, &mut |part| {
                        counts.update(part)?;
                        Ok(true)
                    })
                    .map(|()| counts.field(field))
                };
                value.map(|n| {
                    stdout = format!("{n} {}\n", self.path).into_bytes();
                    0
                })
            }
        };
        if cancel() {
            return Ok(failure(130, "cancelled"));
        }
        match result {
            Ok(status) => Ok(NativeResponse {
                v: 1,
                status,
                stdout,
                ..Default::default()
            }),
            Err(Fault::Read(e)) => Err(e),
            Err(Fault::Command(e)) => Ok(self.plan.error(&e)),
        }
    }
}

fn read(
    pages: &dyn Pages,
    cancel: Cancel,
    consume: &mut search::Chunk<'_>,
) -> core::result::Result<(), Fault> {
    const BLOCK: u64 = 32 * 1024;
    let end = pages.size();
    let mut buf = vec![0; end.min(BLOCK) as usize];
    let mut pos = 0;
    while pos < end {
        check_cancel(cancel)?;
        let n = (end - pos).min(BLOCK) as usize;
        pages
            .read_exact_at(pos, &mut buf[..n])
            .map_err(Fault::Read)?;
        check_cancel(cancel)?;
        if !consume(&buf[..n])? {
            break;
        }
        pos += n as u64;
    }
    Ok(())
}
