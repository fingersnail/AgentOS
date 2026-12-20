//! Evict only completed files. The staging handle belongs to this command.
//! Reopening a file withdraws its old delta after a successful read, so
//! there is always just one publisher for each path.
use super::*;
impl Fs {
    pub(super) fn can_stage(&self) -> bool {
        self.output.is_some()
            && self.new_dirs.is_empty()
            && self.removed.is_empty()
            && self.dirty.is_subset(&self.created)
    }
    // A file has one current version, resident or staged. Replacing it
    // never needs a second file's worth of logical capacity.
    pub(super) fn free_except(&self, path: &str) -> usize {
        let resident: usize = self
            .files
            .iter()
            .filter(|(p, _)| p.as_str() != path)
            .map(|(_, (_, b))| b.len())
            .sum();
        let staged: usize = self
            .staged
            .iter()
            .filter(|(p, _)| p.as_str() != path)
            .map(|(_, (_, b))| b.size() as usize)
            .sum();
        self.workspace
            .unwrap_or(MAX)
            .saturating_sub(resident + staged)
    }
    pub(super) fn space_for(&self, path: &str) -> usize {
        self.free_except(path).min(self.resident_space(path))
    }
    pub(super) fn reserve_file(&mut self, path: &str, n: usize) -> R<()> {
        limited(n, MAX)?;
        if n > self.free_except(path) {
            // A workspace transaction may not leak a prefix of its output.
            if self.workspace.is_some() {
                self.failed = true;
            }
            return Err("MemoryError: workspace limit".into());
        }
        while n > self.resident_space(path) {
            let Some(sink) = self.output.as_ref().filter(|_| self.can_stage()) else {
                return Err("MemoryError: native allocation limit".into());
            };
            let Some(p) = self.closed.iter().find(|s| s.as_str() != path).cloned() else {
                return Err("MemoryError: native allocation limit".into());
            };
            self.closed.remove(&p);
            let (mode, data) = self
                .files
                .remove(&p)
                .ok_or("OSError: missing closed file")?;
            self.dirty.remove(&p);
            let size = data.len();
            let pages = sink
                .stage(&p, mode, Arc::unwrap_or_clone(data))
                .map_err(|msg| {
                    self.failed = true;
                    format!("OSError: {msg}")
                })?;
            if pages.size() != size as u64 {
                self.failed = true;
                return Err("OSError: staged file length".into());
            }
            self.staged.insert(p, (mode, pages));
        }
        Ok(())
    }
    pub(super) fn withdraw(&mut self, path: &str) -> R<()> {
        if self.staged.contains_key(path) {
            self.output
                .as_ref()
                .ok_or("OSError: missing output handle")?
                .discard(path)
                .map_err(|msg| {
                    self.failed = true;
                    format!("OSError: {msg}")
                })?;
            self.staged.remove(path);
        }
        Ok(())
    }
    pub(super) fn restore(&mut self, path: &str) -> R<()> {
        let Some((mode, pages)) = self.staged.get(path).cloned() else {
            return Ok(());
        };
        let n = usize::try_from(pages.size()).map_err(|_| "OverflowError: file size")?;
        self.reserve_file(path, n)?;
        let mut bytes = vec![0; n];
        pages
            .read_exact_at(0, &mut bytes)
            .map_err(|msg| format!("OSError: {msg}"))?;
        self.withdraw(path)?;
        self.files.insert(path.into(), (mode, Arc::new(bytes)));
        self.dirty.insert(path.into());
        self.closed.insert(path.into());
        Ok(())
    }
}
