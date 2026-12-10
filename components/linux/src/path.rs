//! Linux file-view permissions and interpreter dispatch for executable paths.
use super::*;
use iface_environment::{FileEntry, Region};

pub(super) fn path_errno(error: iface_environment::FilePathError) -> i32 {
    use iface_environment::{EnvironmentError, FilePathError::*};
    match error {
        Missing | Environment(EnvironmentError::Unknown) => 2,
        PermissionDenied => 13,
        Busy => 16,
        NotDirectory => 20,
        IsDirectory => 21,
        InvalidPath => 22,
        Environment(EnvironmentError::Exhausted) => 28,
        Environment(EnvironmentError::OutOfMemory) => 12,
        Unsupported => 38,
        NotEmpty => 39,
        Environment(_) => 5,
    }
}

pub(super) fn environment_io_errno(error: iface_environment::EnvironmentError) -> i32 {
    images::ImageError::from(error).errno(5)
}

pub(super) fn file_error(error: iface_environment::FilePathError, fallback: ObjectError) -> ObjectError {
    match error {
        iface_environment::FilePathError::Environment(iface_environment::EnvironmentError::OutOfMemory) => ObjectError::OutOfMemory,
        _ => fallback,
    }
}

fn failed_env(error: iface_environment::EnvironmentError) -> ObjectError {
    use iface_environment::EnvironmentError;
    match error {
        EnvironmentError::Unknown => ObjectError::NotFound,
        EnvironmentError::OutOfMemory => ObjectError::OutOfMemory,
        EnvironmentError::Exhausted => ObjectError::Exhausted,
        EnvironmentError::Busy => ObjectError::Conflict,
        _ => ObjectError::InvalidData,
    }
}

impl Linux {
    pub(super) fn ensure_tmp(&self, env: &ObjectId) -> Result<(), ObjectError> {
        // The provider can supply its own directory and can revoke its declaration.
        // Only provision a default directory when the environment lacks one.
        for (path, mode, local) in [("/tmp", 0o777, true), ("/dev", 0o755, false), ("/dev/shm", 0o777, true)] {
            if self.env.lookup_file(env, path).map_err(failed_env)? != FileEntry::Absent {
                continue;
            }
            match self.env.mkdir(env, path, mode) {
                Ok(()) if local => self.declare_local_dir(env, path)?,
                Ok(()) => (),
                Err(iface_environment::EnvironmentError::Busy) => (),
                Err(error) => return Err(failed_env(error)),
            }
        }
        Ok(())
    }

    fn declare_local_dir(&self, env: &ObjectId, path: &str) -> Result<(), ObjectError> {
        self.env
            .set_local_directory(
                env,
                path,
                Some(iface_environment::LocalDirectory {
                    quota_bytes: self.local_quota,
                }),
            )
            .map_err(|error| file_error(error, ObjectError::InvalidData))
    }

    pub(super) fn tool_local_dirs(&self, env: &ObjectId, workdir: &str) -> Result<(), ObjectError> {
        for (path, mode) in [("/tmp", 0o777), ("/dev/shm", 0o777), (workdir, 0o755)] {
            if !path.starts_with('/') {
                return Err(ObjectError::InvalidData);
            }
            for dir in iface_environment::path_ancestors(path)
                .chain(core::iter::once(path))
                .filter(|p| *p != "/")
            {
                match self.env.lookup_file(env, dir).map_err(failed_env)? {
                    FileEntry::Directory => (),
                    FileEntry::File(_) => return Err(ObjectError::Conflict),
                    FileEntry::Absent => match self.env.mkdir(env, dir, if dir == path { mode } else { 0o755 }) {
                        Ok(()) => (),
                        Err(iface_environment::EnvironmentError::Busy)
                            if self.env.lookup_file(env, dir).map_err(failed_env)? == FileEntry::Directory => (),
                        Err(error) => return Err(failed_env(error)),
                    },
                }
            }
            if self.env.local_directory(env, path).map_err(|error| file_error(error, ObjectError::InvalidData))?.is_none() {
                self.declare_local_dir(env, path)?;
            }
        }
        Ok(())
    }

    pub(super) fn search(&self, env: &ObjectId, path: &str) -> Sys<FileEntry> {
        let entry = self.env.probe_file_path(env, path, None).map_err(path_errno)?;
        if entry == FileEntry::Absent && path == "/dev/pts" {
            return Ok(FileEntry::Directory);
        }
        Ok(entry)
    }

    pub(super) fn observe_path(&self, env: &ObjectId, path: &str) -> Sys<iface_environment::FileObservation> {
        let mut observation = self.env.observe_file_path(env, path).map_err(path_errno)?;
        if observation.entry == FileEntry::Absent && path == "/dev/pts" {
            observation.entry = FileEntry::Directory;
        }
        Ok(observation)
    }

    pub(super) fn mode(&self, env: &ObjectId, path: &str, region: Option<&Region>) -> Sys<u16> {
        let default = match region {
            Some(r) if readonly::is(&r.object.kind) => 0o555,
            Some(_) => 0o777,
            None => 0o755,
        };
        Ok(self
            .env
            .file_mode(env, path)
            .map_err(environment_io_errno)?
            .unwrap_or(default))
    }

    pub(super) fn mkdir(&self, env: &ObjectId, path: &str, mode: u64) -> Sys<()> {
        if self.search(env, path)? != FileEntry::Absent {
            return Err(17);
        }
        self.parent_writable(env, path)?;
        self.env
            .mkdir(env, path, (mode & 0o777) as u16)
            .map_err(|e| match e {
                iface_environment::EnvironmentError::Busy => 17,
                iface_environment::EnvironmentError::Unknown => 2,
                iface_environment::EnvironmentError::TypeMismatch => 20,
                iface_environment::EnvironmentError::OutOfMemory => 12,
                _ => 22,
            })
    }
    pub(super) fn parent_writable(&self, env: &ObjectId, path: &str) -> Sys<()> {
        let (parent, _) = path.rsplit_once('/').ok_or(22)?;
        if self.mode(env, if parent.is_empty() { "/" } else { parent }, None)? & 0o200 == 0 {
            return Err(13);
        }
        Ok(())
    }
    pub(super) fn chmod(&self, env: &ObjectId, path: &str, mode: u64) -> Sys<()> {
        match self.search(env, path)? {
            FileEntry::File(b) if matches!(&b.target, Target::Region(r) if readonly::is(&r.object.kind)) =>
            {
                return Err(30);
            }
            FileEntry::Absent => return Err(2),
            _ => (),
        }
        self.env
            .chmod(env, path, (mode & 0o777) as u16)
            .map_err(environment_io_errno)
    }
    pub(super) fn path_program<S: From<String>>(
        &self,
        env: &vfs::JobEnvironment,
        path: &str,
        argv: &mut Vec<S>,
    ) -> Sys<ObjectVersion> {
        let mut name = self.resolve_name(env, "", path, vfs::FinalLink::Follow)?;
        for depth in 0..=4 {
            let FileEntry::File(binding) = self.observe_path(env, &name)?.entry else {
                return Err(2);
            };
            let Target::Region(region) = binding.target else {
                return Err(2);
            };
            if self.mode(env, &name, Some(&region))? & 0o100 == 0 {
                return Err(13);
            }
            let mut header = [0; 256];
            let size = region.length.min(256) as usize;
            let header_start = (readonly::is(&region.object.kind) && self.measure.enabled())
                .then(|| self.clock.now_ns());
            let prefix = self.executable_prefix(&region, &mut header[..size])?;
            if let Some(start) = header_start {
                self.record(
                    "linux.exec.pack_header.ns",
                    None,
                    Some(env),
                    self.clock.now_ns() - start,
                );
            }
            let image = match prefix {
                images::ExecutablePrefix::Cached(program) => return Ok(program),
                images::ExecutablePrefix::Bytes(image) => image,
            };
            if !header.starts_with(b"#!") {
                return self.executable_image(image.ok_or(8)?).map_err(|error| error.errno(8));
            }
            if depth == 4 {
                return Err(40);
            }
            let (interpreter, arg) = shebang(&header[2..size])?;
            let mut args = vec![S::from(String::from(interpreter))];
            if let Some(arg) = arg {
                args.push(String::from(arg).into());
            }
            args.push(name.into());
            args.extend(argv.drain(..).skip(1));
            *argv = args;
            name = self.resolve_name(env, "", interpreter, vfs::FinalLink::Follow)?;
        }
        Err(40)
    }
}

fn shebang(bytes: &[u8]) -> Sys<(&str, Option<&str>)> {
    let end = bytes
        .iter()
        .position(|c| matches!(c, b'\n' | 0))
        .or_else(|| (bytes.len() < 254).then_some(bytes.len()))
        .ok_or(8)?;
    let line = core::str::from_utf8(&bytes[..end])
        .map_err(|_| 8)?
        .trim_matches([' ', '\t']);
    let (name, arg) = line
        .split_once([' ', '\t'])
        .map_or((line, None), |(name, rest)| {
            (name, Some(rest.trim_start_matches([' ', '\t'])))
        });
    if !name.starts_with('/') {
        return Err(8);
    }
    Ok((name, arg))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn directory_allocation_and_file_capacity_have_distinct_errno() {
        use iface_environment::{EnvironmentError, FilePathError};
        assert_eq!(path_errno(FilePathError::Environment(EnvironmentError::OutOfMemory)), 12);
        assert_eq!(path_errno(FilePathError::Environment(EnvironmentError::Exhausted)), 28);
        assert_eq!(environment_io_errno(EnvironmentError::OutOfMemory), 12);
        assert_eq!(environment_io_errno(EnvironmentError::Unknown), 5);
        assert_eq!(mapping::capacity_errno(ObjectError::OutOfMemory), 12);
        assert_eq!(mapping::capacity_errno(ObjectError::Exhausted), 28);
    }

    #[test]
    fn interpreter_line_preserves_a_single_optional_argument_and_cr() {
        assert_eq!(
            shebang(b" /bin/sh\t-x -e \n"),
            Ok(("/bin/sh", Some("-x -e")))
        );
        assert_eq!(shebang(b"/bin/sh\r\n"), Ok(("/bin/sh\r", None)));
        assert_eq!(shebang(b"\n"), Err(8));
    }
}
