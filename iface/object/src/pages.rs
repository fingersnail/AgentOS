use super::{ObjectData, ObjectError, ObjectVersion, Reference, Version};
use alloc::{
    boxed::Box,
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};
pub use iface_domain::ReadOnlyPage;

pub use iface_domain::{PAGE_SIZE, RegionPage, RegionPageAllocator};

#[cfg(test)]
static PAGE_ALLOCATOR_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

// Byte-backed regions can also be created by callers without a kernel registry.
// All kernel regions use the same domain backing service installed at boot.
#[cfg(feature = "domain-page-allocator")]
static PAGE_ALLOCATOR: spin::Once<Arc<dyn RegionPageAllocator>> = spin::Once::new();

#[cfg(feature = "domain-page-allocator")]
pub fn install_region_page_allocator(allocator: Arc<dyn RegionPageAllocator>) {
    PAGE_ALLOCATOR.call_once(|| allocator);
}

#[cfg(not(target_os = "none"))]
struct HostPages;

#[cfg(not(target_os = "none"))]
impl RegionPageAllocator for HostPages {
    fn zeroed(&self) -> Arc<RegionPage> {
        Arc::default()
    }
}

fn allocator() -> &'static dyn RegionPageAllocator {
    #[cfg(feature = "domain-page-allocator")]
    if let Some(allocator) = PAGE_ALLOCATOR.get() {
        return allocator.as_ref();
    }
    #[cfg(target_os = "none")]
    panic!("object region page allocator missing at boot");
    #[cfg(not(target_os = "none"))]
    &HostPages
}

const PAGE_TABLE_BITS: usize = 5;
const OVERLAY_PAGES: usize = 16;
const PAGE_TABLE_WIDTH: usize = 1 << PAGE_TABLE_BITS;

// A byte materialization owns its fallibly allocated pointer array. Existing
// published arrays can be pinned directly without copying their pointers.
#[derive(Clone)]
enum LeafPages {
    Published(Arc<[Arc<ReadOnlyPage>]>),
    Materialized(Arc<Vec<Arc<ReadOnlyPage>>>),
}

impl core::ops::Deref for LeafPages {
    type Target = [Arc<ReadOnlyPage>];

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Published(pages) => pages,
            Self::Materialized(pages) => pages,
        }
    }
}

/// A persistent, fixed-fanout page table. Leaves initially point into the
/// caller's flat page slice; an edit copies only touched leaves and their
/// ancestors. The maximum depth is bounded by the index width.
enum PageNode {
    Branch(Vec<Arc<PageNode>>),
    Leaf {
        pages: LeafPages,
        start: usize,
        len: usize,
    },
}

#[derive(Clone)]
struct PageTable {
    // Small commits share the indexed table. Grouping their pointers bounds
    // lookups and lets consolidation copy each affected ancestor only once.
    replacements: Arc<BTreeMap<usize, Arc<ReadOnlyPage>>>,
    root: Arc<PageNode>,
    height: usize,
    len: usize,
}

impl PageTable {
    fn from_flat(pages: LeafPages) -> Result<Self, ObjectError> {
        let len = pages.len();
        let leaf_count = len.div_ceil(PAGE_TABLE_WIDTH).max(1);
        let mut level = Vec::new();
        level.try_reserve_exact(leaf_count).map_err(|_| ObjectError::OutOfMemory)?;
        for chunk in 0..leaf_count {
            let start = chunk * PAGE_TABLE_WIDTH;
            let node = PageNode::Leaf {
                pages: pages.clone(),
                start,
                len: (len - start).min(PAGE_TABLE_WIDTH),
            };
            level.push(Arc::try_new(node).map_err(|_| ObjectError::OutOfMemory)?);
        }
        let mut height = 0;
        while level.len() > 1 {
            let mut next = Vec::new();
            next.try_reserve_exact(level.len().div_ceil(PAGE_TABLE_WIDTH))
                .map_err(|_| ObjectError::OutOfMemory)?;
            for group in level.chunks(PAGE_TABLE_WIDTH) {
                let mut children = Vec::new();
                children.try_reserve_exact(group.len()).map_err(|_| ObjectError::OutOfMemory)?;
                children.extend_from_slice(group);
                let node = Arc::try_new(PageNode::Branch(children)).map_err(|_| ObjectError::OutOfMemory)?;
                next.push(node);
            }
            level = next;
            height += 1;
        }
        Ok(Self {
            replacements: Arc::try_new(BTreeMap::new()).map_err(|_| ObjectError::OutOfMemory)?,
            root: level.pop().expect("at least one leaf"),
            height,
            len,
        })
    }

    fn get(&self, index: usize) -> Option<&Arc<ReadOnlyPage>> {
        if index >= self.len {
            return None;
        }
        if let Some(page) = self.replacements.get(&index) {
            return Some(page);
        }
        let mut node = self.root.as_ref();
        let mut level = self.height;
        loop {
            match node {
                PageNode::Leaf { pages, start, len } => {
                    return pages
                        .get(start + index % PAGE_TABLE_WIDTH)
                        .filter(|_| index % PAGE_TABLE_WIDTH < *len);
                }
                PageNode::Branch(children) => {
                    let slot = (index >> (level * PAGE_TABLE_BITS)) & (PAGE_TABLE_WIDTH - 1);
                    node = children.get(slot)?.as_ref();
                    level -= 1;
                }
            }
        }
    }

    fn replacing(&self, written: &BTreeMap<usize, Arc<ReadOnlyPage>>) -> Self {
        fn update(
            node: &Arc<PageNode>,
            level: usize,
            base: usize,
            table_len: usize,
            written: &BTreeMap<usize, Arc<ReadOnlyPage>>,
        ) -> Arc<PageNode> {
            let span = 1usize
                .checked_shl(((level + 1) * PAGE_TABLE_BITS) as u32)
                .unwrap_or(usize::MAX);
            let end = base.saturating_add(span).min(table_len);
            if written.range(base..end).next().is_none() {
                return node.clone();
            }
            match node.as_ref() {
                PageNode::Leaf { pages, start, len } => {
                    let mut changed = pages[*start..*start + *len].to_vec();
                    for (&index, page) in written.range(base..end) {
                        changed[index - base] = page.clone();
                    }
                    let len = changed.len();
                    Arc::new(PageNode::Leaf {
                        pages: LeafPages::Published(changed.into()),
                        start: 0,
                        len,
                    })
                }
                PageNode::Branch(children) => {
                    let mut changed = children.clone();
                    let child_span = 1usize << (level * PAGE_TABLE_BITS);
                    let mut start = base;
                    while let Some((&index, _)) = written.range(start..end).next() {
                        let slot = (index - base) / child_span;
                        let child_base = base + slot * child_span;
                        changed[slot] =
                            update(&children[slot], level - 1, child_base, table_len, written);
                        start = child_base.saturating_add(child_span).min(end);
                    }
                    Arc::new(PageNode::Branch(changed))
                }
            }
        }

        if written.is_empty() {
            return self.clone();
        }
        let mut replacements = (*self.replacements).clone();
        replacements.extend(written.iter().map(|(&index, page)| (index, page.clone())));
        if replacements.len() <= OVERLAY_PAGES {
            return Self {
                replacements: Arc::new(replacements),
                ..self.clone()
            };
        }
        Self {
            root: update(&self.root, self.height, 0, self.len, &replacements),
            replacements: Arc::default(),
            height: self.height,
            len: self.len,
        }
    }

    fn append_flat(node: &PageNode, out: &mut Vec<Arc<ReadOnlyPage>>) {
        match node {
            PageNode::Branch(children) => {
                for child in children {
                    Self::append_flat(child, out);
                }
            }
            PageNode::Leaf { pages, start, len } => {
                out.extend(pages[*start..*start + *len].iter().cloned());
            }
        }
    }

    fn to_flat(&self) -> Arc<[Arc<ReadOnlyPage>]> {
        let mut pages = Vec::with_capacity(self.len);
        Self::append_flat(&self.root, &mut pages);
        for (&index, page) in self.replacements.iter() {
            pages[index] = page.clone();
        }
        pages.into()
    }
}

struct PublishedViews {
    len: usize,
    table: PageTable,
    flat: spin::Once<Arc<[Arc<ReadOnlyPage>]>>,
    addresses: spin::Once<Box<[usize]>>,
}

/// Immutable for the lifetime of the revision. A writable mapping uses domain
/// COW and passes back only frozen pages from AddressSpace::take_written.
/// The page table is persistent: publishing a small dirty set shares all
/// untouched leaves with earlier revisions instead of copying the whole object.
#[derive(Clone)]
pub struct RegionPages {
    // Existing consumers can request a flat slice. Keep that compatibility
    // view lazy for edited revisions; page publication never needs to build it.
    views: Arc<PublishedViews>,
}

/// An immutable page view can be reused while a reader or mapping owns it.
/// Keeping this handle in a byte store does not keep any physical page alive.
pub struct WeakRegionPages(Weak<PublishedViews>);

impl WeakRegionPages {
    pub fn upgrade(&self) -> Option<RegionPages> {
        self.0.upgrade().map(|views| RegionPages { views })
    }
}

impl RegionPages {
    fn from_table(len: usize, table: PageTable) -> Result<Self, ObjectError> {
        let views = PublishedViews {
            len,
            table,
            flat: spin::Once::new(),
            addresses: spin::Once::new(),
        };
        Ok(Self {
            views: Arc::try_new(views).map_err(|_| ObjectError::OutOfMemory)?,
        })
    }

    pub fn downgrade(&self) -> WeakRegionPages {
        WeakRegionPages(Arc::downgrade(&self.views))
    }

    /// Convenience for fixed-size inputs in callers with an infallible allocator.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self::try_from_bytes(bytes).expect("region allocation")
    }

    /// Materialize immutable bytes without publishing a partial region on exhaustion.
    pub fn try_from_bytes(bytes: &[u8]) -> Result<Self, ObjectError> {
        Self::materialize(bytes, Self::sealed_from_bytes)
    }

    fn materialize(
        bytes: &[u8],
        mut seal: impl FnMut(&[u8]) -> Result<Arc<ReadOnlyPage>, ObjectError>,
    ) -> Result<Self, ObjectError> {
        let mut pages = Vec::new();
        pages.try_reserve_exact(bytes.len().div_ceil(PAGE_SIZE))
            .map_err(|_| ObjectError::OutOfMemory)?;
        for chunk in bytes.chunks(PAGE_SIZE) {
            pages.push(seal(chunk)?);
        }
        let pages = Arc::try_new(pages).map_err(|_| ObjectError::OutOfMemory)?;
        Self::from_table(bytes.len(), PageTable::from_flat(LeafPages::Materialized(pages))?)
    }

    pub fn page_from_bytes(bytes: &[u8]) -> Result<Arc<RegionPage>, ObjectError> {
        allocator().page_with_prefix(bytes).map_err(Self::page_error)
    }

    fn page_error(error: iface_domain::Error) -> ObjectError {
        match error {
            iface_domain::Error::Exhausted => ObjectError::OutOfMemory,
            _ => ObjectError::InvalidData,
        }
    }

    pub fn sealed_from_bytes(bytes: &[u8]) -> Result<Arc<ReadOnlyPage>, ObjectError> {
        ReadOnlyPage::try_seal(Self::page_from_bytes(bytes)?).map_err(Self::page_error)
    }

    /// Copy just the page first written by a caller. The source revision stays pinned.
    pub fn copy_for_write(&self, index: usize) -> Result<Arc<RegionPage>, ObjectError> {
        let source = self.page(index).ok_or(ObjectError::InvalidData)?;
        allocator().try_duplicate(iface_domain::PageSource::Frozen(source)).map_err(Self::page_error)
    }

    /// Detach a writable page which is still shared with another working view.
    pub fn copy_working_page(source: &RegionPage) -> Arc<RegionPage> {
        allocator().duplicate(iface_domain::PageSource::Working(source))
    }

    /// Detach a working page without publishing a partial edit on exhaustion.
    pub fn try_copy_working_page(source: &RegionPage) -> Result<Arc<RegionPage>, ObjectError> {
        allocator().try_duplicate(iface_domain::PageSource::Working(source)).map_err(Self::page_error)
    }

    /// Write a range of a private page before handing it to RegionLease::commit.
    pub fn write_page_range(
        page: &mut RegionPage,
        offset: usize,
        src: &[u8],
    ) -> Result<(), ObjectError> {
        allocator()
            .write_range(page, offset, src)
            .map_err(|_| ObjectError::InvalidData)
    }

    /// The final partial page must have zero padding.
    pub fn from_pages(len: usize, pages: Arc<[Arc<ReadOnlyPage>]>) -> Result<Self, ObjectError> {
        if pages.len() != len.div_ceil(PAGE_SIZE) {
            return Err(ObjectError::InvalidData);
        }
        let table = PageTable::from_flat(LeafPages::Published(pages.clone()))?;
        let view = Self::from_table(len, table)?;
        view.views.flat.call_once(|| pages);
        Ok(view)
    }

    pub fn len(&self) -> usize {
        self.views.len
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn pages(&self) -> &Arc<[Arc<ReadOnlyPage>]> {
        self.views.flat.call_once(|| self.views.table.to_flat())
    }

    /// Read-only page addresses are valid while this immutable revision is held.
    /// Cloned views share the table. A changed revision builds its own on first use.
    pub fn published_addresses(&self) -> &[usize] {
        self.views.addresses.call_once(|| {
            self.pages().iter().map(|page| page.as_ptr().expose_provenance()).collect()
        })
    }

    /// Read a page without materializing the compatibility flat slice.
    pub fn page(&self, index: usize) -> Option<&Arc<ReadOnlyPage>> {
        self.views.table.get(index)
    }

    /// Copy a byte range from the immutable revision, including across page boundaries.
    pub fn read_range(&self, mut offset: usize, mut dst: &mut [u8]) -> Result<(), ObjectError> {
        if offset
            .checked_add(dst.len())
            .is_none_or(|end| end > self.len())
        {
            return Err(ObjectError::InvalidData);
        }
        while !dst.is_empty() {
            let within = offset % PAGE_SIZE;
            let n = dst.len().min(PAGE_SIZE - within);
            let (chunk, rest) = dst.split_at_mut(n);
            self.page(offset / PAGE_SIZE)
                .ok_or(ObjectError::InvalidData)?
                .read_range(within, chunk)
                .map_err(|_| ObjectError::InvalidData)?;
            offset += n;
            dst = rest;
        }
        Ok(())
    }

    pub fn try_to_bytes(&self) -> Result<Vec<u8>, ObjectError> {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(self.len()).map_err(|_| ObjectError::OutOfMemory)?;
        bytes.resize(self.len(), 0);
        self.read_range(0, &mut bytes)?;
        Ok(bytes)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        self.try_to_bytes().expect("materialize region bytes")
    }

    /// Page numbers are relative to the start of the object. Preserve the
    /// original length, including when the guest wrote past EOF in the last page.
    pub fn replacing(
        &self,
        written: &BTreeMap<usize, Arc<RegionPage>>,
    ) -> Result<Self, ObjectError> {
        self.replacing_with_metrics(written).map(|(pages, _)| pages)
    }

    /// Replace frozen pages and report the amount of page work performed.
    /// `copied_page_bytes` counts the full payload represented by each changed
    /// page in the new immutable revision, not page-table pointer metadata.
    #[doc(hidden)]
    pub fn replacing_with_metrics(
        &self,
        written: &BTreeMap<usize, Arc<RegionPage>>,
    ) -> Result<(Self, PageUpdateMetrics), ObjectError> {
        if written.is_empty() {
            return Ok((self.clone(), PageUpdateMetrics::default()));
        }
        if written
            .last_key_value()
            .is_some_and(|(&i, _)| i >= self.views.table.len)
        {
            return Err(ObjectError::InvalidData);
        }
        // The caller retains its working Arcs after commit. Snapshot each dirty
        // page once and publish only the sealed copy, including a zero-padded tail.
        let mut frozen = BTreeMap::new();
        for (&index, source) in written {
            let page = Self::try_copy_working_page(source)?;
            let valid = (self.len() - index * PAGE_SIZE).min(PAGE_SIZE);
            for byte in &page.0[valid..] {
                byte.store(0, core::sync::atomic::Ordering::Relaxed);
            }
            let sealed = ReadOnlyPage::try_seal(page).map_err(Self::page_error)?;
            frozen.insert(index, sealed);
        }
        let result = Self::from_table(self.len(), self.views.table.replacing(&frozen))?;
        Ok((
            result,
            PageUpdateMetrics {
                visited_pages: written.len() as u64,
                copied_page_bytes: (written.len() * PAGE_SIZE) as u64,
            },
        ))
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PageUpdateMetrics {
    pub visited_pages: u64,
    pub copied_page_bytes: u64,
}

#[cfg(test)]
mod persistent_page_table_tests {
    use super::*;

    #[test]
    fn failed_materialization_releases_partial_pages_and_allows_retry() {
        let _guard = PAGE_ALLOCATOR_TEST_LOCK.lock().unwrap();
        let bytes = alloc::vec![73; PAGE_SIZE * PAGE_TABLE_WIDTH + 1];
        let mut first = None;
        let result = RegionPages::materialize(&bytes, |chunk| {
            if first.is_some() {
                return Err(ObjectError::OutOfMemory);
            }
            let page = RegionPages::sealed_from_bytes(chunk)?;
            first = Some(Arc::downgrade(&page));
            Ok(page)
        });
        assert!(matches!(result, Err(ObjectError::OutOfMemory)));
        assert!(first.unwrap().upgrade().is_none());
        let retry = RegionPages::try_from_bytes(&bytes).unwrap();
        assert_eq!(retry.to_bytes(), bytes);
        assert_eq!(retry.page(PAGE_TABLE_WIDTH).unwrap().byte(1), 0);
        assert!(RegionPages::try_from_bytes(&[]).unwrap().is_empty());
    }

    #[test]
    fn accumulated_writes_remain_visible_across_consolidation() {
        let _guard = PAGE_ALLOCATOR_TEST_LOCK.lock().unwrap();
        let zero = RegionPages::sealed_from_bytes(&[]).unwrap();
        let base = RegionPages::from_pages(128 * PAGE_SIZE, alloc::vec![zero.clone(); 128].into())
            .unwrap();
        let mut head = base.clone();
        let mut previous = base.clone();
        for i in 0..=OVERLAY_PAGES {
            let page = RegionPages::page_from_bytes(&[i as u8 + 1]).unwrap();
            previous = head.clone();
            head = head.replacing(&BTreeMap::from([(i * 3, page)])).unwrap();
        }
        for i in 0..=OVERLAY_PAGES {
            let mut byte = [0];
            head.read_range(i * 3 * PAGE_SIZE, &mut byte).unwrap();
            assert_eq!(byte, [i as u8 + 1]);
            assert!(Arc::ptr_eq(head.page(i * 3).unwrap(), &head.pages()[i * 3]));
        }
        assert!(Arc::ptr_eq(
            previous.page(OVERLAY_PAGES * 3).unwrap(),
            &zero
        ));
        assert!(Arc::ptr_eq(base.page(0).unwrap(), &zero));
    }

    #[test]
    fn replacing_pages_shares_untouched_leaves_and_reports_dirty_work() {
        let _allocator_guard = PAGE_ALLOCATOR_TEST_LOCK.lock().unwrap();
        let original_page = RegionPages::sealed_from_bytes(b"old").unwrap();
        let base = RegionPages::from_pages(
            PAGE_SIZE * 4097,
            alloc::vec![original_page.clone(); 4097].into(),
        )
        .unwrap();
        let first = RegionPages::page_from_bytes(b"first").unwrap();
        let last = RegionPages::page_from_bytes(b"last").unwrap();
        let written = BTreeMap::from([(31, first.clone()), (4096, last.clone())]);

        let (next, metrics) = base.replacing_with_metrics(&written).unwrap();

        assert!(base.views.addresses.get().is_none());
        assert!(next.views.addresses.get().is_none());
        let old = base.published_addresses();
        assert_eq!(base.clone().published_addresses().as_ptr(), old.as_ptr());
        let new = next.published_addresses();
        assert_eq!(old[30], new[30]);
        assert_ne!(old[31], new[31]);
        assert_eq!(new[31], next.page(31).unwrap().as_ptr().expose_provenance());
        assert_eq!(metrics.visited_pages, 2);
        assert_eq!(metrics.copied_page_bytes, 2 * PAGE_SIZE as u64);
        assert!(Arc::ptr_eq(base.page(31).unwrap(), &original_page));
        assert_eq!(next.page(31).unwrap().byte(0), b'f');
        assert_ne!(next.page(4096).unwrap().as_ptr(), last.as_ptr());
        assert!(Arc::ptr_eq(next.page(4095).unwrap(), &original_page));
        assert_eq!(next.pages().len(), 4097);
        assert!(Arc::ptr_eq(&next.pages()[4096], next.page(4096).unwrap()));
    }
}

#[cfg(all(test, feature = "domain-page-allocator"))]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn first_load_and_dirty_tail_use_distinct_allocator_pages() {
        let _allocator_guard = super::PAGE_ALLOCATOR_TEST_LOCK.lock().unwrap();
        struct CountingPages(AtomicUsize);
        impl RegionPageAllocator for CountingPages {
            fn zeroed(&self) -> Arc<RegionPage> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Arc::default()
            }
        }

        let allocations = Arc::new(CountingPages(AtomicUsize::new(0)));
        install_region_page_allocator(allocations.clone());
        let original = RegionPages::from_bytes(b"abc");
        let dirty = RegionPages::page_from_bytes(b"abcdef").unwrap();
        let clean = original
            .replacing(&BTreeMap::from([(0, dirty.clone())]))
            .unwrap();

        assert_eq!(allocations.0.load(Ordering::Relaxed), 3);
        assert_ne!(dirty.as_ptr(), clean.pages()[0].as_ptr());
        assert_eq!(clean.to_bytes(), b"abc");
        assert_eq!(clean.pages()[0].byte(3), 0);
        assert_eq!(dirty.0[3].load(Ordering::Relaxed), b'd');
    }
}

#[derive(Clone)]
pub struct PageRecord {
    pub pages: RegionPages,
    pub references: Vec<Reference>,
}

impl PageRecord {
    pub fn try_clone(&self) -> Result<Self, ObjectError> {
        Ok(Self {
            pages: self.pages.clone(),
            references: ObjectData::try_copy_references(&self.references)?,
        })
    }

    pub fn into_data(self) -> ObjectData {
        ObjectData {
            bytes: self.pages.to_bytes(),
            references: self.references,
        }
    }
}

/// One input to [`Objects::commit_page_leases`](crate::Objects::commit_page_leases).
/// Missing page indices retain their source. Empty maps leave the target at its
/// current revision and can also confirm an earlier submission.
pub struct LeaseWrite<'a> {
    pub lease: &'a mut dyn RegionLease,
    pub pages: &'a BTreeMap<usize, Arc<RegionPage>>,
}

/// One store-owned page table in a group append. Dirty indices are strictly increasing.
pub struct PageReplacement<'a> {
    pub target: &'a ObjectVersion,
    pub source: &'a ObjectVersion,
    pub data: &'a PageRecord,
    pub dirty: &'a [usize],
}

pub enum AtomicPageAdmission {
    Granted(Arc<dyn AtomicPageStep>),
    Contended(crate::BytePin),
}

/// An admitted operand. A read pin exposes loads, including newly visible atomic
/// writes by its peers. Only a write pin exposes read/modify/write operations.
#[derive(Clone, Copy)]
pub struct AtomicOperand<'a> {
    words: &'a [core::sync::atomic::AtomicU64],
    write: bool,
}

impl<'a> AtomicOperand<'a> {
    pub fn new(words: &'a [core::sync::atomic::AtomicU64], write: bool) -> Self {
        Self { words, write }
    }

    pub fn load(self, index: usize) -> Option<u64> {
        self.words
            .get(index)
            .map(|word| word.load(core::sync::atomic::Ordering::SeqCst))
    }

    pub fn writable(self) -> Option<&'a [core::sync::atomic::AtomicU64]> {
        self.write.then_some(self.words)
    }

    /// Pure atomic native templates only accept write operands. Keep a single
    /// region on the stack, including the common one-counter case.
    pub fn with_writable<R>(
        ops: &[Self],
        run: impl FnOnce(&[&'a [core::sync::atomic::AtomicU64]]) -> R,
    ) -> Option<R> {
        if let [one] = ops {
            return Some(run(&[one.writable()?]));
        }
        let words = ops
            .iter()
            .map(|op| op.writable())
            .collect::<Option<Vec<_>>>()?;
        Some(run(&words))
    }
}

/// Active steps share their current backing. Publication freezes only marked
/// pages. Committed revisions retain their independent page contents.
pub trait AtomicPageStep: Send + Sync {
    fn byte_len(&self, operand: usize) -> usize;
    fn with_operands(&self, run: &mut dyn FnMut(&[AtomicOperand<'_>]));
    fn publish(
        &self,
        written: &[alloc::collections::BTreeSet<usize>],
    ) -> Result<(), crate::ObjectError>;
}

/// A frame-owned credential for repeated reads of one bound region. Revoke or
/// drop it when the holder parks, waits, cancels or finishes. Already admitted
/// accesses keep their ordinary scoped read semantics until they leave.
pub trait RegionReadCredential: core::any::Any + Send + Sync {
    fn revoke(&self);
}

pub trait RegionLease: Send {
    /// The coordinator recognizes leases it issued before preparing a group.
    /// Providers that only support individual publication use the default.
    #[doc(hidden)]
    fn group_member(&mut self) -> Option<&mut dyn core::any::Any> {
        None
    }
    fn revision(&self) -> &ObjectVersion;
    fn view(&self) -> &RegionPages;
    /// Grow this writer's private view, zeroing the new bytes. Individual and
    /// group commits publish the new extent together with dirty pages, even
    /// when no page was written. Dropping an uncommitted lease discards it.
    fn grow(&mut self, capacity: usize) -> Result<(), ObjectError> {
        match capacity.cmp(&self.view().len()) {
            core::cmp::Ordering::Equal => Ok(()),
            core::cmp::Ordering::Less => Err(ObjectError::InvalidData),
            core::cmp::Ordering::Greater => Err(ObjectError::Unsupported),
        }
    }
    /// Publish frozen dirty pages and staged growth at a sync point.
    fn commit(
        &mut self,
        written: &BTreeMap<usize, Arc<RegionPage>>,
    ) -> Result<Version, ObjectError>;
    /// Dropping the lease has the same effect. Unsubmitted domain pages belong to the caller.
    fn release(self: Box<Self>) {}
}
