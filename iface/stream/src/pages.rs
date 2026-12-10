mod split;
use super::{ExecuteError, View};
use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use iface_object::{PAGE_SIZE, RegionPage, RegionPages};
use split::SplitWindows;

pub type PrivatePages = BTreeMap<usize, Arc<RegionPage>>;

/// An ordinary contiguous slice cannot have this bit set in its length.
pub const PAGED_VIEW: usize = 1 << (usize::BITS - 1);

/// Sites on one fragment-relative page. The first site owns its descriptor.
#[derive(Debug)]
pub struct ConstantPage(pub Vec<ConstantSite>);

#[derive(Clone, Copy, Debug)]
pub struct ConstantSite {
    pub index: usize,
    pub displacement: u16,
    pub atomic: bool,
}

pub const SHARED_CONSTANT: usize = usize::MAX - 1;
pub const PRIVATE_CONSTANT: usize = usize::MAX;

/// First-level descriptor used by the verified native templates.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct NativeView {
    pub start: usize,
    pub length: usize,
}

/// A diagnostic image receives this scratch area after its two descriptor
/// arrays. Rows count constant reads/writes, indexed reads/writes and an
/// empty timestamp interval, respectively. Each row is ticks, instructions,
/// then completed accesses. An interrupted store contributes no sample.
#[repr(C)]
#[derive(Default)]
pub struct MemoryProfile {
    pub start: u64,
    pub rows: [[u64; 3]; 5],
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn constant_aliases_follow_first_write_and_unrelated_views_keep_their_own_bounds() {
        let regions = [RegionPages::from_bytes(&vec![0; PAGE_SIZE * 2])];
        let mut private = [PrivatePages::new()];
        let offsets = [15, 23, 31, PAGE_SIZE - 2];
        let views = offsets.map(|offset| View::Region {
            buffer: 0,
            offset,
            length: 8,
        });
        let group = |members: &[(usize, u16, bool)]| {
            ConstantPage(
                members
                    .iter()
                    .map(|&(index, displacement, atomic)| ConstantSite {
                        index,
                        displacement,
                        atomic,
                    })
                    .collect(),
            )
        };
        let layout: Arc<[_]> = vec![
            group(&[(0, 0, false), (1, 8, false)]),
            group(&[(2, 16, false)]),
            group(&[(3, 0, false)]),
        ]
        .into();
        let mut pages = PagedInvocation::new(&regions, &mut private, &views).unwrap();
        pages.bind_constants(&layout);
        let shared = pages.descriptors()[0];
        assert_eq!(shared.length, SHARED_CONSTANT);
        assert_eq!(pages.descriptors()[2].start, shared.start);
        assert_eq!(pages.descriptors()[3].length, SHARED_CONSTANT);
        assert_eq!(pages.prepare_write(0, 23, 8), Ok(1));
        assert_eq!(pages.descriptors()[3].length, SHARED_CONSTANT);
        let admitted = pages.descriptors()[0];
        assert_eq!(admitted.length, PRIVATE_CONSTANT);
        assert_ne!(admitted.start, shared.start);
        assert_eq!(pages.descriptors()[2].start, admitted.start);
        // Switching images can make the same descriptors ineligible. In
        // particular an unaligned atomic must fault before write admission.
        let other: Arc<[_]> = vec![
            group(&[(0, 0, false), (1, 7, false)]),
            group(&[(2, 16, true)]),
        ]
        .into();
        pages.bind_constants(&other);
        assert_eq!(pages.descriptors()[0].length, PAGED_VIEW | 8);
        assert_eq!(pages.descriptors()[2].length, PAGED_VIEW | 8);
        assert_eq!(pages.descriptors()[3].length, PAGED_VIEW | 8);
    }

    #[test]
    fn admission_copies_each_page_once_and_sharing_a_checkpoint_preserves_its_bytes() {
        let published = [RegionPages::from_bytes(&vec![7; PAGE_SIZE + 9])];
        let mut dirty = [PrivatePages::new()];
        let views = [View::Region {
            buffer: 0,
            offset: 9,
            length: PAGE_SIZE,
        }];
        let mut pages = PagedInvocation::new(&published, &mut dirty, &views).unwrap();
        assert_eq!(pages.prepare_write(0, PAGE_SIZE - 1, 8), Ok(2));
        assert_eq!(pages.prepare_write(0, 8, 8), Ok(0));
        assert_eq!(
            pages.prepare_write(0, PAGE_SIZE + 8, 2),
            Err(ExecuteError::InvalidView)
        );
        drop(pages);
        RegionPages::write_page_range(
            Arc::get_mut(dirty[0].get_mut(&0).unwrap()).unwrap(),
            8,
            &[42],
        )
        .unwrap();
        let prior = dirty.clone();
        let mut resumed = PagedInvocation::new(&published, &mut dirty, &views).unwrap();
        assert_eq!(resumed.prepare_write(0, 8, 1), Ok(1));
        assert_eq!(resumed.prepare_write(0, 8, 1), Ok(0));
        drop(resumed);
        assert!(!Arc::ptr_eq(&dirty[0][&0], &prior[0][&0]));
        assert!(Arc::ptr_eq(&dirty[0][&1], &prior[0][&1]));
        let mut b = [0];
        published[0].read_range(8, &mut b).unwrap();
        assert_eq!(b, [7]);
        let resumed = published[0].replacing(&dirty[0]).unwrap();
        resumed.read_range(8, &mut b).unwrap();
        assert_eq!(b, [42]);
    }
}

/// Owns the checked descriptors for one carrier invocation. Page addresses stay
/// pinned across first-write stops. The tables never grow after construction.
pub struct PagedInvocation<'a> {
    published: &'a [RegionPages],
    private: &'a mut [PrivatePages],
    tables: Vec<Vec<usize>>,
    native: Vec<NativeView>,
    views: &'a [View],
    constants: Option<Arc<[ConstantPage]>>,
    split: SplitWindows,
}

/// Published page addresses for one pinned group. All nodes use the same
/// immutable tables. A first store stops before it can modify these pages.
pub struct ReadPageTables<'a> {
    regions: &'a [RegionPages],
}

/// Keeps any constant word spanning two published pages alive with its descriptors.
pub struct PinnedReadViews<'buf> {
    descriptors: alloc::borrow::Cow<'buf, [NativeView]>,
    _split: SplitWindows,
}
/// Independently owned descriptors, usable without caller-provided storage.
pub type ReadViews = PinnedReadViews<'static>;

impl core::ops::Deref for PinnedReadViews<'_> {
    type Target = [NativeView];
    fn deref(&self) -> &[NativeView] {
        &self.descriptors
    }
}

#[cfg(test)]
mod read_storage_tests {
    use super::*;

    #[test]
    fn pinned_node_descriptors_use_fitting_storage_and_fall_back_when_full() {
        let published = [RegionPages::from_bytes(&[7; 32])];
        let tables = ReadPageTables::new(&published);
        let views = [View::Region { buffer: 0, offset: 4, length: 8 }, View::Bounds];
        let mut small = [NativeView::default(); 3];
        let mut fitting = [NativeView::default(); 6];
        let owned = tables.descriptors(&views, &[]).unwrap();
        let fallback = tables.descriptors_in(&views, &[], Some(&mut small)).unwrap();
        let address = fitting.as_ptr();
        let inline = tables.descriptors_in(&views, &[], Some(&mut fitting)).unwrap();
        assert_eq!(inline.as_ptr(), address);
        assert_eq!(inline.len(), 4);
        for (i, expected) in owned.iter().enumerate() {
            for actual in [&fallback[i], &inline[i]] {
                assert_eq!((actual.start, actual.length), (expected.start, expected.length));
            }
        }
        assert!(small.iter().all(|d| d.start == 0 && d.length == 0));
    }
}

impl<'a> ReadPageTables<'a> {
    pub fn new(regions: &'a [RegionPages]) -> Self {
        Self { regions }
    }

    pub fn descriptors(
        &self,
        views: &[View],
        layout: &[ConstantPage],
    ) -> Result<ReadViews, ExecuteError> {
        self.descriptors_in(views, layout, None)
    }

    /// A native group may supply stable space for small descriptor arrays.
    /// Larger nodes use their own storage. Both forms retain split windows
    /// for precisely this pinned invocation.
    pub fn descriptors_in<'buf>(
        &self,
        views: &[View],
        layout: &[ConstantPage],
        scratch: Option<&'buf mut [NativeView]>,
    ) -> Result<PinnedReadViews<'buf>, ExecuteError> {
        let table = |buffer: usize| self.regions[buffer].published_addresses();
        let count = views.len() * 2;
        let mut borrowed = scratch.and_then(|space| space.get_mut(..count));
        let mut owned = Vec::new();
        let native = match borrowed.as_deref_mut() {
            Some(space) => {
                let mut slots = space.iter_mut();
                emit_descriptors(self.regions, table, views, |v| {
                    *slots.next().expect("two descriptors per view") = v;
                })?;
                space
            }
            None => {
                owned = descriptors(self.regions, table, views)?;
                &mut owned[..]
            }
        };
        bind_layout(table, views, native, layout);
        let mut split = SplitWindows::new(views, layout, self.regions, &[]);
        split.bind(table, native);
        let descriptors = match borrowed {
            Some(space) => alloc::borrow::Cow::Borrowed(&*space),
            None => alloc::borrow::Cow::Owned(owned),
        };
        Ok(PinnedReadViews {
            descriptors,
            _split: split,
        })
    }
}

fn descriptors<'a>(
    published: &[RegionPages],
    table: impl Fn(usize) -> &'a [usize],
    views: &[View],
) -> Result<Vec<NativeView>, ExecuteError> {
    let mut native = Vec::with_capacity(views.len() * 2);
    emit_descriptors(published, table, views, |v| native.push(v))?;
    Ok(native)
}

fn emit_descriptors<'a>(
    published: &[RegionPages],
    table: impl Fn(usize) -> &'a [usize],
    views: &[View],
    mut push: impl FnMut(NativeView),
) -> Result<(), ExecuteError> {
    // The first half has the same stride as contiguous views. The second
    // half holds object offsets so a dynamic access can load its page table
    // and origin independently. Both addresses stay pinned across a retry.
    for &view in views {
        push(match view {
            View::Open => NativeView {
                start: 0,
                length: 0,
            },
            View::Bounds => NativeView {
                start: 0,
                length: 1,
            },
            View::Region {
                buffer,
                offset,
                length,
            } => {
                let region = published.get(buffer).ok_or(ExecuteError::InvalidView)?;
                if length >= PAGED_VIEW
                    || offset
                        .checked_add(length)
                        .is_none_or(|end| end > region.len())
                {
                    return Err(ExecuteError::InvalidView);
                }
                NativeView {
                    start: table(buffer).as_ptr().expose_provenance(),
                    length: PAGED_VIEW | length,
                }
            }
        });
    }
    for view in views {
        push(NativeView {
            start: match view {
                View::Region { offset, .. } => *offset,
                _ => 0,
            },
            length: 0,
        });
    }
    Ok(())
}

fn bind_layout<'a>(
    table: impl Fn(usize) -> &'a [usize],
    views: &[View],
    native: &mut [NativeView],
    layout: &[ConstantPage],
) {
    for group in layout.iter() {
        let Some(&ConstantSite {
            index: anchor,
            displacement,
            ..
        }) = group.0.first()
        else {
            continue;
        };
        let Some(&View::Region { buffer, offset, .. }) = views.get(anchor) else {
            continue;
        };
        let page = offset / PAGE_SIZE;
        let fits = group.0.iter().all(|site| {
                matches!(views.get(site.index), Some(&View::Region { buffer: b, offset: o, length })
                    if b == buffer && o / PAGE_SIZE == page
                    && length != 0 && length <= PAGE_SIZE - o % PAGE_SIZE
                    && (!site.atomic || o % 8 == 0)
                    && o.wrapping_sub(usize::from(site.displacement)) == offset.wrapping_sub(usize::from(displacement)))
            });
        if fits {
            let entry = table(buffer)[page];
            native[anchor] = NativeView {
                start: ((entry & !1) + offset % PAGE_SIZE).wrapping_sub(usize::from(displacement)),
                length: if entry & 1 == 0 {
                    SHARED_CONSTANT
                } else {
                    PRIVATE_CONSTANT
                },
            };
        }
    }
}

impl<'a> PagedInvocation<'a> {
    pub fn new(
        published: &'a [RegionPages],
        private: &'a mut [PrivatePages],
        views: &'a [View],
    ) -> Result<Self, ExecuteError> {
        if published.len() != private.len() {
            return Err(ExecuteError::InvalidView);
        }
        let mut tables = Vec::with_capacity(published.len());
        for (region, dirty) in published.iter().zip(private.iter_mut()) {
            let mut table = region.published_addresses().to_vec();
            for (&i, page) in dirty {
                let exclusive = Arc::get_mut(page).is_some();
                *table.get_mut(i).ok_or(ExecuteError::InvalidView)? =
                    page.as_ptr().expose_provenance() | usize::from(exclusive);
            }
            tables.push(table);
        }
        let native = descriptors(published, |b| &tables[b], views)?;
        Ok(Self {
            published,
            private,
            tables,
            native,
            views,
            constants: None,
            split: SplitWindows::default(),
        })
    }

    pub fn views(&self) -> &[View] {
        self.views
    }

    /// Valid only for the duration of the exclusive borrow of the invocation.
    pub fn descriptors(&mut self) -> &[NativeView] {
        &self.native
    }

    /// The publisher supplies the layout of the image it is about to enter.
    /// Public executors accept independent views for every site. Check actual
    /// aliasing and extents before letting machine code share a page base.
    pub fn bind_constants(&mut self, layout: &Arc<[ConstantPage]>) {
        if self
            .constants
            .as_ref()
            .is_some_and(|old| Arc::ptr_eq(old, layout))
        {
            return;
        }
        if let Some(old) = self.constants.take() {
            self.split.flush(&self.tables, self.private);
            for group in old.iter() {
                if let Some(&ConstantSite { index: anchor, .. }) = group.0.first()
                    && let Some(&View::Region { buffer, length, .. }) = self.views.get(anchor)
                {
                    self.native[anchor] = NativeView {
                        start: self.tables[buffer].as_ptr().expose_provenance(),
                        length: PAGED_VIEW | length,
                    };
                }
            }
        }
        bind_layout(|b| &self.tables[b], self.views, &mut self.native, layout);
        self.split = SplitWindows::new(self.views, layout, self.published, self.private);
        self.split.bind(|b| &self.tables[b], &mut self.native);
        self.constants = Some(Arc::clone(layout));
    }

    /// Admit all pages of a single checked store before it changes memory or
    /// exchange registers. A cloned continuation gets its own copy on write.
    pub fn prepare_write(
        &mut self,
        buffer: usize,
        offset: usize,
        width: usize,
    ) -> Result<usize, ExecuteError> {
        let region = self
            .published
            .get(buffer)
            .ok_or(ExecuteError::InvalidView)?;
        let end = offset
            .checked_add(width)
            .filter(|&n| n <= region.len() && n > offset)
            .ok_or(ExecuteError::InvalidView)?;
        let mut copied = 0;
        for i in offset / PAGE_SIZE..=(end - 1) / PAGE_SIZE {
            if self.tables[buffer][i] & 1 != 0 {
                continue;
            }
            let mut page = match self.private[buffer].get(&i) {
                Some(shared) => RegionPages::try_copy_working_page(shared),
                None => region.copy_for_write(i),
            }
            .map_err(|_| ExecuteError::Exhausted)?;
            if Arc::get_mut(&mut page).is_none() {
                return Err(ExecuteError::InvalidView);
            }
            self.tables[buffer][i] = page.as_ptr().expose_provenance() | 1;
            self.private[buffer].insert(i, page);
            // Aliased sites, including read-only ones, must see the replacement
            // when the store resumes. No lookup is needed on subsequent writes.
            if let Some(layout) = &self.constants {
                for group in layout.iter() {
                    if let Some(&ConstantSite {
                        index: anchor,
                        displacement,
                        ..
                    }) = group.0.first()
                        && let Some(&View::Region {
                            buffer: b,
                            offset: o,
                            length,
                        }) = self.views.get(anchor)
                        && b == buffer
                        && o / PAGE_SIZE == i
                        && length <= PAGE_SIZE - o % PAGE_SIZE
                        && self.native[anchor].length == SHARED_CONSTANT
                    {
                        self.native[anchor] = NativeView {
                            start: ((self.tables[b][i] & !1) + o % PAGE_SIZE)
                                .wrapping_sub(usize::from(displacement)),
                            length: PRIVATE_CONSTANT,
                        };
                    }
                }
            }
            copied += 1;
        }
        if copied != 0 {
            self.split.bind(|b| &self.tables[b], &mut self.native);
        }
        Ok(copied)
    }
}

impl Drop for PagedInvocation<'_> {
    fn drop(&mut self) {
        self.split.flush(&self.tables, self.private);
    }
}
