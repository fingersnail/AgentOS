use super::{PAGE, Region, rounded};
use alloc::{sync::Arc, vec::Vec};
use core::ops::Range;
use iface_environment::MountedRegionRows;

// Untouched catalog entries need only a base address and an index into the
// immutable mount. Bounded blocks avoid a large contiguous kernel allocation.
const BLOCK: usize = 128;

#[derive(Default)]
pub(super) struct WindowIndex {
    blocks: Vec<Vec<(u64, usize)>>,
    count: usize,
}

impl WindowIndex {
    pub fn push(&mut self, start: u64, row: usize) -> Result<(), i32> {
        if self.count % BLOCK == 0 {
            self.blocks.try_reserve(1).map_err(|_| 12)?;
            let mut block = Vec::new();
            block.try_reserve_exact(BLOCK).map_err(|_| 12)?;
            self.blocks.push(block);
        }
        self.blocks.last_mut().unwrap().push((start, row));
        self.count += 1;
        Ok(())
    }

    fn at(&self, i: usize) -> (u64, usize) { self.blocks[i / BLOCK][i % BLOCK] }

    fn before(&self, addr: u64) -> usize {
        let n = self.blocks.partition_point(|block| block.last().unwrap().0 < addr);
        self.blocks.get(n).map_or(self.count, |block| n * BLOCK + block.partition_point(|w| w.0 < addr))
    }
}

struct Catalog {
    rows: Arc<dyn MountedRegionRows>,
    index: WindowIndex,
}

#[derive(Default)]
pub(super) struct ImageWindows {
    catalog: Option<Arc<Catalog>>,
    // A fault moves its window to the ordinary area map. Unmapping thousands
    // of untouched rows at once needs only one exclusion interval.
    removed: Vec<Range<usize>>,
}

pub(super) struct Window<'a> {
    pub index: usize,
    pub start: u64,
    pub end: u64,
    pub data: u64,
    pub region: &'a Region,
}

impl ImageWindows {
    pub fn new(rows: Option<Arc<dyn MountedRegionRows>>, index: WindowIndex) -> Self {
        let catalog = rows.filter(|_| index.count != 0).map(|rows| Arc::new(Catalog { rows, index }));
        Self { catalog, removed: Vec::new() }
    }

    pub fn fork(&self) -> Result<Self, iface_domain::Error> {
        let mut removed = Vec::new();
        removed.try_reserve_exact(self.removed.len()).map_err(|_| iface_domain::Error::Exhausted)?;
        removed.extend_from_slice(&self.removed);
        Ok(Self { catalog: self.catalog.clone(), removed })
    }

    fn next_visible(&self, i: usize) -> usize {
        let pos = self.removed.partition_point(|r| r.end <= i);
        self.removed.get(pos).filter(|r| r.start <= i).map_or(i, |r| r.end)
    }

    fn window(&self, i: usize) -> Option<Window<'_>> {
        let catalog = self.catalog.as_ref()?;
        if i >= catalog.index.count { return None; }
        let (start, row) = catalog.index.at(i);
        let (_, region) = catalog.rows.row(row);
        let data = start + region.offset % PAGE;
        // Layout checked both address arithmetic and the user address limit.
        let end = rounded(data + region.length).unwrap();
        Some(Window { index: i, start, end, data, region })
    }

    pub fn at(&self, addr: u64) -> Option<Window<'_>> {
        let catalog = self.catalog.as_ref()?;
        let i = catalog.index.before(addr.saturating_add(1)).checked_sub(1)?;
        if self.next_visible(i) != i { return None; }
        self.window(i).filter(|w| addr < w.end)
    }

    pub fn next_start(&self, from: u64) -> Option<u64> {
        let catalog = self.catalog.as_ref()?;
        self.window(self.next_visible(catalog.index.before(from))).map(|w| w.start)
    }

    pub fn intersects(&self, range: &Range<u64>) -> bool {
        range.start < range.end && (self.at(range.start).is_some()
            || self.next_start(range.start).is_some_and(|start| start < range.end))
    }

    pub fn visit(&self, range: &Range<u64>, mut f: impl FnMut(&Region)) {
        let Some(catalog) = self.catalog.as_ref() else { return };
        let mut i = self.at(range.start).map_or_else(|| catalog.index.before(range.start), |w| w.index);
        loop {
            let Some(w) = self.window(self.next_visible(i)) else { break };
            if w.start >= range.end { break; }
            f(w.region);
            i = w.index + 1;
        }
    }

    pub fn remove_starts(&mut self, range: &Range<u64>) -> Result<(), i32> {
        let Some(catalog) = self.catalog.as_ref() else { return Ok(()) };
        self.remove(catalog.index.before(range.start)..catalog.index.before(range.end))
    }

    pub fn reserve_removal(&mut self, range: &Range<u64>) -> Result<(), i32> {
        if self.intersects(range) {
            self.removed.try_reserve(1).map_err(|_| 12)?;
        }
        Ok(())
    }

    pub fn remove(&mut self, mut range: Range<usize>) -> Result<(), i32> {
        if range.is_empty() { return Ok(()); }
        let lo = self.removed.partition_point(|r| r.end < range.start);
        let hi = self.removed.partition_point(|r| r.start <= range.end);
        if lo < hi {
            range.start = range.start.min(self.removed[lo].start);
            range.end = range.end.max(self.removed[hi - 1].end);
            self.removed[lo] = range;
            self.removed.drain(lo + 1..hi);
        } else {
            self.removed.try_reserve(1).map_err(|_| 12)?;
            self.removed.insert(lo, range);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iface_object::ObjectId;

    struct Rows(Region);

    impl MountedRegionRows for Rows {
        fn len(&self) -> usize { BLOCK * 2 + 3 }
        fn row(&self, i: usize) -> (u32, &Region) { (i as u32, &self.0) }
    }

    #[test]
    fn untapped_windows_keep_guards_fork_independence_and_unmap_across_blocks() {
        let rows = Arc::new(Rows(Region {
            object: ObjectId { kind: "linux-tool-volume-file".into(), random: 7 },
            offset: 11, length: PAGE,
        }));
        let start = |i: usize| (i as u64 + 1) * 4 * PAGE;
        let mut index = WindowIndex::default();
        for i in 0..rows.len() { index.push(start(i), i).unwrap(); }
        let mut image = ImageWindows::new(Some(rows), index);
        let w = image.at(start(BLOCK) + PAGE).unwrap();
        assert_eq!((w.index, w.data, w.end), (BLOCK, start(BLOCK) + 11, start(BLOCK) + 2 * PAGE));
        let mut fork = image.fork().unwrap();
        fork.remove(BLOCK..BLOCK + 1).unwrap();
        fork.remove_starts(&(start(2)..start(BLOCK))).unwrap();
        fork.remove_starts(&(start(BLOCK + 1)..start(2 * BLOCK))).unwrap();
        assert_eq!(fork.removed.as_slice(), &[2..2 * BLOCK]);
        assert_eq!(fork.next_start(start(2)), Some(start(2 * BLOCK)));
        assert!(!fork.intersects(&(start(1) + 2 * PAGE..start(2 * BLOCK))));
        assert!(image.intersects(&(start(BLOCK) + PAGE..start(BLOCK) + 2 * PAGE)));
        assert!(!image.intersects(&(start(BLOCK) + 2 * PAGE..start(BLOCK + 1))));
        let mut entries = 0;
        fork.visit(&(start(0) + 1..start(2 * BLOCK + 2)), |_| entries += 1);
        assert_eq!(entries, 4);
        image.remove_starts(&(0..u64::MAX)).unwrap();
        assert!(image.next_start(0).is_none());
        assert!(fork.at(start(0)).is_some());
    }
}
