//! Linux x86-64 file time ABIs. All three calls share the same namespace edit.
use super::*;
use iface_environment::{FileTime, FileTimeEdit};

const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
const AT_EMPTY_PATH: u64 = 0x1000;
const UTIME_NOW: u64 = (1 << 30) - 1;
const UTIME_OMIT: u64 = UTIME_NOW - 1;

impl Process {
    fn file_time_arg(&self, n: u64, addr: u64, now: FileTime) -> Sys<Option<FileTime>> {
        let seconds = self.word(addr)? as i64;
        let nanoseconds = match n {
            132 => 0,
            235 => {
                let micros = self.word(addr.checked_add(8).ok_or(14)?)?;
                if micros >= 1_000_000 {
                    return Err(22);
                }
                micros * 1000
            }
            _ => match self.word(addr.checked_add(8).ok_or(14)?)? {
                UTIME_NOW => return Ok(Some(now)),
                UTIME_OMIT => return Ok(None),
                fraction if fraction < 1_000_000_000 => fraction,
                _ => return Err(22),
            },
        };
        Ok(Some(FileTime {
            seconds,
            nanoseconds: nanoseconds as u32,
        }))
    }

    pub(super) fn utimes(&self, svc: &Linux, n: u64, args: [u64; 6]) -> Sys<()> {
        let [a, b, c, d, _, _] = args;
        let (dir, name, pair, flags) = if n == 280 {
            (a as i32, b, c, d)
        } else {
            (AT_FDCWD, a, b, 0)
        };
        if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
            return Err(22);
        }
        let now = FileTime::from_unix_ns(svc.clock_ns(0)?);
        let (accessed, modified) = if pair == 0 {
            (Some(now), Some(now))
        } else {
            let stride = if n == 132 { 8 } else { 16 };
            (
                self.file_time_arg(n, pair, now)?,
                self.file_time_arg(n, pair.checked_add(stride).ok_or(14)?, now)?,
            )
        };
        if accessed.is_none() && modified.is_none() {
            return Ok(());
        }
        let name = if name == 0 && n == 280 {
            if dir == AT_FDCWD || flags != 0 {
                return Err(22);
            }
            None
        } else {
            let name = self.string(name)?;
            if name.is_empty() {
                if flags & AT_EMPTY_PATH == 0 {
                    return Err(2);
                }
                None
            } else {
                Some(name)
            }
        };
        let edit = FileTimeEdit {
            accessed,
            modified,
            changed: now,
        };
        let cwd = self.cwd.with(|s| s.clone());
        self.files.with(|files| {
            if let Some(name) = name {
                let path = files.path(svc, &self.env, &cwd, dir, &name, FinalLink::follow(flags & 0x100 == 0))?;
                svc.search(&self.env, &path)?;
                files.set_path_times(svc, &self.env, &path, edit)
            } else if dir == AT_FDCWD {
                files.set_path_times(svc, &self.env, &cwd, edit)
            } else {
                files.set_fd_times(svc, &self.env, dir, edit)
            }
        })
    }
}

/// Both ABIs on x86-64 carry signed 64-bit seconds. statx pads each 32-bit
/// nanosecond count to sixteen bytes, as does the timespec written by stat.
pub(super) fn statx(stat: &[u8; 144]) -> [u8; 256] {
    let mut out = [0; 256];
    out[0..4].copy_from_slice(&0x7ffu32.to_le_bytes()); // STATX_BASIC_STATS
    out[4..8].copy_from_slice(&stat[56..60]);
    out[16..20].copy_from_slice(&stat[16..20]);
    out[20..28].copy_from_slice(&stat[28..36]);
    out[28..30].copy_from_slice(&stat[24..26]);
    out[32..40].copy_from_slice(&stat[8..16]);
    out[40..48].copy_from_slice(&stat[48..56]);
    out[48..56].copy_from_slice(&stat[64..72]);
    out[64..80].copy_from_slice(&stat[72..88]);
    out[96..112].copy_from_slice(&stat[104..120]);
    out[112..128].copy_from_slice(&stat[88..104]);
    let rdev = u64::from_le_bytes(stat[40..48].try_into().unwrap());
    out[128..132].copy_from_slice(&((rdev >> 8) as u32 & 0xfff).to_le_bytes());
    out[132..136].copy_from_slice(&((rdev as u32 & 0xff) | ((rdev >> 12) as u32 & !0xff)).to_le_bytes());
    out[140..144].copy_from_slice(&1u32.to_le_bytes()); // st_dev is makedev(0, 1)
    out
}
