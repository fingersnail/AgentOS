//! A failed page admission can find that a formerly bound target was deleted.
//! Only the activity's view changes. Machine code still reaches the real
//! access PC, including when control flow skips the missing operand entirely.
use super::*;

impl BindingFrame {
    pub(crate) fn after_deletion(
        &self,
        proof: &VerifiedFragment,
        deleted: &[bool],
    ) -> Result<Self, StreamError> {
        let mut bindings = self.bindings.clone();
        let mut missing = self.deleted.clone();
        for binding in &mut bindings {
            if let Target::Region(r) = &binding.target
                && self
                    .objects
                    .binary_search_by(|p| p.object.cmp(&r.object))
                    .ok()
                    .is_some_and(|i| deleted[i])
            {
                missing.push((binding.slot, r.object.clone()));
                binding.target = Target::Open(iface_environment::TargetKind::Region);
            }
        }
        let mut next = Self::new(proof, bindings)?;
        next.deleted = missing;
        next.builtins = self.builtins.clone();
        Ok(next)
    }
}

// Remove buffers in their original pin order, preserving the order and identity
// of every surviving page set and checkpoint revision.
fn filter<T>(values: &mut Vec<T>, removed: &[bool]) -> Result<(), StreamError> {
    if values.len() != removed.len() {
        return Err(StreamError::Conflict);
    }
    let mut index = 0;
    values.retain(|_| {
        let keep = !removed[index];
        index += 1;
        keep
    });
    Ok(())
}

impl Cursor {
    pub(crate) fn discard_deleted(&mut self, removed: &[bool]) -> Result<Vec<usize>, StreamError> {
        let mut counts = alloc::vec![0; removed.len()];
        if let Some(saved) = self.page_checkpoint.as_mut() {
            let saved = Arc::make_mut(saved);
            if saved.dirty.len() != removed.len() {
                return Err(StreamError::Conflict);
            }
            for (i, pages) in saved.dirty.iter().enumerate() {
                if removed[i] {
                    counts[i] += pages.len();
                }
            }
            filter(&mut saved.revisions, removed)?;
            filter(&mut saved.dirty, removed)?;
        }
        if let Some(saved) = self.checkpoint.as_mut() {
            let saved = Arc::make_mut(saved);
            filter(&mut saved.snapshot, removed)?;
            if saved.pages.iter().any(|p| p.buffer >= removed.len()) {
                return Err(StreamError::Conflict);
            }
            saved.pages.retain_mut(|p| {
                if removed[p.buffer] {
                    counts[p.buffer] += 1;
                    false
                } else {
                    p.buffer -= removed[..p.buffer].iter().filter(|&&r| r).count();
                    true
                }
            });
        }
        if let Some(step) = self.atomic.as_mut() {
            step.discard_deleted(removed, &mut counts);
        }
        if removed.iter().all(|r| *r) {
            self.page_checkpoint = None;
            self.checkpoint = None;
        }
        Ok(counts)
    }

    pub(crate) fn publishing_atomics(&self) -> bool {
        self.atomic.as_ref().is_some_and(|p| p.at_boundary())
    }
}
