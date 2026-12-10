use super::*;

#[derive(Clone, Copy)]
pub(crate) enum FinalLink {
    Follow,
    Keep,
    Reject,
    CreateExclusive,
    CreateDirectory,
}

impl FinalLink {
    pub(crate) fn follow(yes: bool) -> Self {
        if yes { Self::Follow } else { Self::Keep }
    }
}

pub(crate) struct JobEnvironment {
    pub(crate) id: ObjectId,
    state: Option<iface_environment::FileLinkState>,
}

impl core::ops::Deref for JobEnvironment {
    type Target = ObjectId;

    fn deref(&self) -> &ObjectId { &self.id }
}

impl JobEnvironment {
    pub(crate) fn attach(svc: &Linux, env: &ObjectId) -> Self {
        Self { id: env.clone(), state: svc.env.file_link_state(env) }
    }

    pub(crate) fn links(&self, svc: &Linux) -> Sys<Option<Arc<BTreeMap<String, iface_environment::FileSymlink>>>> {
        if self.state.as_ref().is_some_and(|state| state.known_empty()) {
            Ok(None)
        } else {
            svc.env.file_symlinks(&self.id).map_err(|_| 5)
        }
    }
}

impl Linux {
    pub(crate) fn resolve_name(
        &self, env: &JobEnvironment, base: &str, path: &str, last: FinalLink,
    ) -> Sys<String> {
        let links = env.links(self)?;
        if links.is_none() && !matches!(last, FinalLink::CreateDirectory) {
            return Ok(normalize(if path.starts_with('/') { "" } else { base }, path));
        }
        // The immutable view pins all link payloads during this traversal.
        // Work from the containing directory when a relative target replaces
        // a component. In particular, do not cancel a ".." across a link.
        let mut resolved = if path.starts_with('/') { String::new() } else {
            String::from(base.trim_end_matches('/'))
        };
        let mut pending = Vec::new();
        let mut followed = 0;
        push_components(&mut pending, path, last);
        while let Some(part) = pending.pop() {
            if matches!(part, "." | "..") {
                let dir = if resolved.is_empty() { "/" } else { &resolved };
                match self.search(env, dir)? {
                    FileEntry::Directory if self.mode(env, dir, None)? & 0o100 != 0 => (),
                    FileEntry::Directory => return Err(13),
                    FileEntry::Absent => return Err(2),
                    FileEntry::File(_) => return Err(20),
                }
                if part == ".." { resolved.truncate(resolved.rfind('/').unwrap_or(0)); }
                continue;
            }
            let parent = resolved.len();
            resolved.push('/');
            resolved.push_str(part);
            if resolved.len() > 4095 { return Err(36); }
            let Some(link) = links.as_ref().and_then(|links| links.get(&resolved)) else { continue };
            // Check traversal permissions even when an absolute target will
            // discard the path prefix.
            self.search(env, &resolved)?;
            if pending.is_empty() {
                match last {
                    FinalLink::Keep => break,
                    FinalLink::Reject => return Err(40),
                    FinalLink::CreateExclusive | FinalLink::CreateDirectory => return Err(17),
                    FinalLink::Follow => (),
                }
            }
            followed += 1;
            if followed > 40 { return Err(40); }
            let target = core::str::from_utf8(&link.target).map_err(|_| 2)?;
            resolved.truncate(if target.starts_with('/') { 0 } else { parent });
            push_components(&mut pending, target, FinalLink::Follow);
        }
        if resolved.is_empty() { resolved.push('/'); }
        Ok(resolved)
    }
}

fn push_components<'a>(pending: &mut Vec<&'a str>, path: &'a str, last: FinalLink) {
    // mkdir may create the directory named by a trailing slash. An explicit
    // dot and a slash in a symlink target still require an existing directory.
    if path.ends_with('/') && !matches!(last, FinalLink::CreateDirectory) { pending.push("."); }
    pending.extend(path.rsplit('/').filter(|part| !part.is_empty()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mkdir_trailing_slash_preserves_explicit_directory_lookups() {
        let mut components = Vec::new();
        push_components(&mut components, "parent/new///", FinalLink::CreateDirectory);
        assert_eq!(components, ["new", "parent"]);
        components.clear();
        push_components(&mut components, "missing/./", FinalLink::CreateDirectory);
        assert_eq!(components, [".", "missing"]);
        components.clear();
        push_components(&mut components, "target/", FinalLink::Follow);
        assert_eq!(components, [".", "target"]);
    }
}
