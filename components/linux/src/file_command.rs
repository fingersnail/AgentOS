//! Model file tools use the same path, leases and logical EOF as shell descriptors.
use super::*;
use iface_harness::{FileCommand, FileOperation};
use vfs::{Files, Lookup};

fn message(errno: i32) -> &'static str {
    match errno {
        2 => "No such file or directory",
        5 => "Input/output error",
        12 => "Cannot allocate memory",
        13 => "Permission denied",
        16 => "Device or resource busy",
        19 => "No such device",
        20 => "Not a directory",
        21 => "Is a directory",
        22 => "Invalid argument",
        27 => "File too large",
        28 => "No space left on device",
        30 => "Read-only file system",
        _ => "Input/output error",
    }
}

fn redirect_error(path: &str, operation: &FileOperation, errno: i32) -> String {
    let line = if matches!(operation, FileOperation::Edit { .. }) {
        6
    } else {
        0
    };
    let reason = if errno == 2 {
        "nonexistent directory"
    } else {
        message(errno)
    };
    format!("sh: line {line}: can't create {path}: {reason}\n")
}

fn replacement(mut data: Vec<u8>, old: &[u8], new: &[u8]) -> Result<Vec<u8>, &'static [u8]> {
    // The shell's command substitution discarded NULs and preserved trailing
    // newlines with a sentinel. A second match may overlap the first one.
    data.retain(|byte| *byte != 0);
    let find = |haystack: &[u8]| haystack.windows(old.len()).position(|part| part == old);
    let start = find(&data).ok_or("fragment not found\n".as_bytes())?;
    if find(&data[start + 1..]).is_some() {
        return Err(b"fragment occurs more than once\n");
    }
    data.splice(start..start + old.len(), new.iter().copied());
    Ok(data)
}

fn file_error(cmd: &FileCommand, writing: bool, errno: i32) -> iface_harness::FileResult {
    let text = if writing {
        redirect_error(&cmd.path, &cmd.operation, errno)
    } else if errno == 21 {
        format!("cat: read error: {}\n", message(errno))
    } else {
        format!("cat: can't open '{}': {}\n", cmd.path, message(errno))
    };
    iface_harness::FileResult::Completed { code: 1, text }
}

impl iface_harness::BoundFiles for Linux {
    fn default_mode(&self, region: Option<&iface_environment::Region>) -> u16 {
        match region {
            Some(r) if readonly::is(&r.object.kind) => 0o555,
            Some(_) => 0o777,
            None => 0o755,
        }
    }

    fn logical_size(&self, region: &iface_environment::Region) -> u64 {
        iface_harness::FileMetadata::committed_len(self, region)
    }

    fn initialize_empty(&self, region: &iface_environment::Region) {
        self.file_view.initialize_empty(region);
    }

    fn readable(
        &self,
        env: &ObjectId,
        path: &str,
        original: &iface_environment::Region,
    ) -> Result<bool, CallError> {
        let path = self.resolve_name(&vfs::JobEnvironment::attach(self, env), "", path, vfs::FinalLink::Follow).map_err(failed)?;
        if !matches!(self.env.lookup_file(env, &path).map_err(failed)?,
            iface_environment::FileEntry::File(ref b) if b.target == iface_environment::Target::Region(original.clone()))
        {
            return Ok(false);
        }
        Ok(matches!(Files::lookup_region(self, env, &path, None),
            Ok(Lookup::Found(file)) if file.backing().as_ref() == original))
    }

    fn execute(
        &self,
        caller: &CallContext,
        env: &ObjectId,
        cmd: &FileCommand,
    ) -> Result<iface_harness::FileResult, CallError> {
        use iface_harness::{FileBytes, FileResult, FileSlice};
        let input = cmd.operation.write_input();
        let writing = input.is_some();
        let path = match self.resolve_name(&vfs::JobEnvironment::attach(self, env), "", &cmd.path, vfs::FinalLink::Follow) {
            Ok(path) => path,
            Err(errno) => return Ok(file_error(cmd, writing, errno)),
        };
        let file = match Files::lookup_region(self, env, &path, input.map(|(_, mode)| mode)) {
            Ok(Lookup::Found(file)) => file,
            Ok(Lookup::Missing(slot, _)) => return Ok(FileResult::Missing { path, slot }),
            Err(errno) => return Ok(file_error(cmd, writing, errno)),
        };
        file.with_transfer(|| {
            let backing = file.backing();
            let replacement_bytes;
            let bytes = match input {
                Some((data, _)) => data,
                None => {
                    let source = self.mapper.bound_file_snapshot(&backing.object)?;
                    let length =
                        usize::try_from(file.committed.load(Ordering::Acquire)).map_err(failed)?;
                    let FileOperation::Edit { old, new } = &cmd.operation else {
                        return Ok(FileResult::Read(FileSlice {
                            region: backing.as_ref().clone(),
                            length,
                            source: Arc::new(source),
                        }));
                    };
                    if old.is_empty() {
                        return Err(CallError::InvalidArguments);
                    }
                    let mut previous = Vec::new();
                    previous.try_reserve_exact(length).map_err(failed)?;
                    previous.resize(length, 0);
                    source.read(
                        usize::try_from(backing.offset).map_err(failed)?,
                        &mut previous,
                    )?;
                    replacement_bytes = match replacement(previous, old.as_bytes(), new.as_bytes())
                    {
                        Ok(data) => data,
                        Err(reason) => {
                            return Ok(FileResult::Completed {
                                code: 1,
                                text: String::from_utf8_lossy(reason).into_owned(),
                            });
                        }
                    };
                    match Files::lookup_region(self, env, &path, Some(0o666)) {
                        Ok(Lookup::Found(dest)) if dest.backing() == backing => {}
                        Ok(_) => return Err(failed("file binding changed")),
                        Err(errno) => return Ok(file_error(cmd, true, errno)),
                    }
                    &replacement_bytes
                }
            };
            let mut regions = mapping::Regions::empty(self.mapper.clone());
            regions.owner = Some(caller.activity.clone());
            regions.file_env = Some(env.clone());
            // The file transfer lock covers both the logical EOF check and
            // the suffix write. No read access to the prefix is necessary.
            let append = if let FileOperation::Append { max_len, .. } = &cmd.operation {
                let Some(end) = regions.file_size(&file).checked_add(bytes.len() as u64)
                    .filter(|n| n <= max_len) else {
                    return Ok(file_error(cmd, true, 27));
                };
                if file.local.is_none() && end > backing.length {
                    return Ok(file_error(cmd, true, 28));
                }
                true
            } else {
                false
            };
            if !append && let Err(errno) = file.truncate_in(&mut regions, None, 0) {
                return Ok(file_error(cmd, true, errno));
            }
            let written = file.write_in(&mut regions, None, &mut 0, append, bytes);
            let target = regions.file_backing(&file).object.clone();
            if regions.held(&target) {
                regions
                    .publish_files(vec![target])
                    .map_err(failed)?;
            }
            Ok(FileResult::Completed {
                code: i64::from(written != Ok(bytes.len())),
                text: String::new(),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{FileOperation, replacement};
    #[test]
    fn explicit_mode_only_changes_native_creation_requests() {
        assert_eq!(FileOperation::Read.write_input(), None);
        assert_eq!(FileOperation::Write("x".into()).write_input(), Some((&b"x"[..], 0o666)));
        let op = FileOperation::WriteWithMode { bytes: alloc::vec![0, 255], create_mode: 0o1640 };
        assert_eq!(op.write_input(), Some((&[0, 255][..], 0o640)));
        let op = FileOperation::Append { bytes: alloc::vec![1], create_mode: 0o200, max_len: 9 };
        assert_eq!(op.write_input(), Some((&[1][..], 0o200)));
    }
    #[test]
    fn edit_preserves_newlines_and_matches_overlapping_literal_bytes() {
        assert_eq!(
            replacement(b"[a]\0\n\n".to_vec(), b"[a]", b"$b"),
            Ok(b"$b\n\n".to_vec())
        );
        assert_eq!(
            replacement(b"ababa".to_vec(), b"aba", b"x"),
            Err(&b"fragment occurs more than once\n"[..])
        );
        assert_eq!(
            replacement(b"one".to_vec(), b"two", b""),
            Err(&b"fragment not found\n"[..])
        );
    }
}
