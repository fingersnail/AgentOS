//! Newly touched private writable pages can be installed independently in
//! disjoint ranges of one VMA. The VMA lock orders changes of permissions and
//! ownership. Retiring a range under its own lock also invalidates lane caches.
use super::*;
use agent_base::sync::ThreadLock;
use alloc::collections::btree_map::Entry;

// Keep invalidation of a partial VMA edit local without allocating metadata for
// an untouched reservation. Only the page which actually faulted gets a PTE.
const SPAN: u64 = 64 * PAGE;

pub(super) struct PrivateRange {
    pub bounds: Range<u64>,
    frames: ThreadLock<Option<BTreeMap<u64, Frame>>>,
    zero: Arc<RegionPage>,
}

impl PrivateRange {
    pub fn bounds(area: Range<u64>, address: u64) -> Range<u64> {
        let base = address & !(SPAN - 1);
        base.max(area.start)..(base + SPAN).min(area.end)
    }

    pub fn new(bounds: Range<u64>, zero: Arc<RegionPage>) -> Self {
        Self {
            bounds,
            frames: ThreadLock::new(Some(BTreeMap::new())),
            zero,
        }
    }

    pub fn fault(
        &self,
        space: &dyn AddressSpace,
        address: u64,
        access: Access,
        spare: &mut Option<Arc<RegionPage>>,
        allocator: &dyn RegionPageAllocator,
    ) -> Option<Result<Resolution, Error>> {
        let va = address & !(PAGE - 1);
        self.frames.with(|slot| {
            let frames = slot.as_mut()?;
            if access == Access::Execute {
                return Some(Err(Error::Permission));
            }
            let Entry::Vacant(entry) = frames.entry(va) else {
                return Some(Ok(Resolution::Mapped));
            };
            let (frame, resolution) = if access == Access::Write {
                let page = match FaultPages::take_spare(spare, allocator) {
                    Ok(page) => page,
                    Err(error) => return Some(Err(error)),
                };
                (Frame::Exclusive(page), Resolution::FirstWrite)
            } else {
                (Frame::Data(self.zero.clone()), Resolution::Mapped)
            };
            Some(
                frame
                    .map(space, va, Protection::ReadWrite, false)
                    .map(|()| {
                        entry.insert(frame);
                        resolution
                    }),
            )
        })
    }

    pub fn resident(&self, va: u64) -> bool {
        self.frames
            .with(|slot| slot.as_ref().is_some_and(|m| m.contains_key(&va)))
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.frames
            .with(|slot| slot.as_ref().map_or(0, BTreeMap::len))
    }

    pub fn retire(&self) -> BTreeMap<u64, Frame> {
        self.frames
            .with(Option::take)
            .expect("active private range")
    }
}
