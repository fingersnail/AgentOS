//! A constant word crossing disjoint pages can still use one native load or
//! store when all overlapping accesses name exactly those bytes. The window
//! lives with the pins. Other alias patterns keep their normal paged encoding.
use super::*;
use core::sync::atomic::Ordering::Relaxed;

#[derive(Default)]
pub(super) struct SplitWindows(Vec<Window>);

struct Window {
    buffer: usize,
    offset: usize,
    len: usize,
    bytes: [u8; 16],
    anchors: Vec<(usize, u16)>,
}

fn split(view: View) -> Option<(usize, usize, usize)> {
    let View::Region {
        buffer,
        offset,
        length,
    } = view
    else {
        return None;
    };
    (length <= 16 && length > PAGE_SIZE - offset % PAGE_SIZE).then_some((buffer, offset, length))
}

impl SplitWindows {
    pub(super) fn new(
        views: &[View],
        layout: &[ConstantPage],
        published: &[RegionPages],
        private: &[PrivatePages],
    ) -> Self {
        if !layout.iter().any(|g| {
            g.0.first()
                .and_then(|s| views.get(s.index))
                .copied()
                .and_then(split)
                .is_some()
        }) {
            return Self::default();
        }
        let mut eligible = alloc::vec![None; views.len()];
        for group in layout {
            let Some(first) = group.0.first() else {
                continue;
            };
            let Some(&view) = views.get(first.index) else {
                continue;
            };
            if split(view).is_some()
                && group.0.iter().all(|s| {
                    !s.atomic
                        && s.displacement == first.displacement
                        && views.get(s.index) == Some(&view)
                })
            {
                for s in &group.0 {
                    eligible[s.index] = Some((first.index, first.displacement));
                }
            }
        }
        if eligible.iter().all(Option::is_none) {
            return Self::default();
        }
        // Include dynamic and differently-sized views in the overlap check.
        let mut ranges: Vec<_> = views
            .iter()
            .enumerate()
            .filter_map(|(i, &v)| match v {
                View::Region {
                    buffer,
                    offset,
                    length,
                } if length > 0 => Some((buffer, offset, offset + length, i)),
                _ => None,
            })
            .collect();
        ranges.sort_unstable();
        let mut windows = Vec::new();
        let mut rest = ranges.as_slice();
        while let Some(&(buffer, start, end, _)) = rest.first() {
            let mut limit = end;
            let mut count = 1;
            while count < rest.len() && rest[count].0 == buffer && rest[count].1 < limit {
                limit = limit.max(rest[count].2);
                count += 1;
            }
            let (overlap, tail) = rest.split_at(count);
            rest = tail;
            if !overlap
                .iter()
                .all(|&(_, lo, hi, i)| lo == start && hi == end && eligible[i].is_some())
            {
                continue;
            }
            let mut anchors: Vec<_> = overlap
                .iter()
                .filter_map(|&(_, _, _, i)| eligible[i])
                .collect();
            anchors.sort_unstable();
            anchors.dedup();
            let mut bytes = [0; 16];
            for (i, byte) in bytes[..end - start].iter_mut().enumerate() {
                let pos = start + i;
                let page = pos / PAGE_SIZE;
                let offset = pos % PAGE_SIZE;
                *byte = match private.get(buffer).and_then(|dirty| dirty.get(&page)) {
                    Some(src) => src.0[offset].load(Relaxed),
                    None => published[buffer].pages()[page].byte(offset),
                };
            }
            windows.push(Window {
                buffer,
                offset: start,
                len: end - start,
                bytes,
                anchors,
            });
        }
        Self(windows)
    }

    pub(super) fn bind<'a>(&mut self, table: impl Fn(usize) -> &'a [usize], native: &mut [NativeView]) {
        for w in &mut self.0 {
            let first = w.offset / PAGE_SIZE;
            let pages = table(w.buffer);
            let private = (pages[first] & pages[first + 1]) & 1 != 0;
            let ptr = w.bytes.as_mut_ptr().expose_provenance();
            for &(i, displacement) in &w.anchors {
                native[i] = NativeView {
                    start: ptr.wrapping_sub(usize::from(displacement)),
                    length: if private {
                        PRIVATE_CONSTANT
                    } else {
                        SHARED_CONSTANT
                    },
                };
            }
        }
    }

    pub(super) fn flush(&self, tables: &[Vec<usize>], dirty: &[PrivatePages]) {
        for w in &self.0 {
            let first = w.offset / PAGE_SIZE;
            // No store can have executed before both pages became private.
            if tables[w.buffer][first] & tables[w.buffer][first + 1] & 1 == 0 {
                continue;
            }
            for (i, &byte) in w.bytes[..w.len].iter().enumerate() {
                let pos = w.offset + i;
                dirty[w.buffer][&(pos / PAGE_SIZE)].0[pos % PAGE_SIZE].store(byte, Relaxed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn word(offset: usize) -> View {
        View::Region {
            buffer: 0,
            offset,
            length: 8,
        }
    }

    fn layout() -> Arc<[ConstantPage]> {
        vec![ConstantPage(
            (0..2)
                .map(|index| ConstantSite {
                    index,
                    displacement: 0,
                    atomic: false,
                })
                .collect(),
        )]
        .into()
    }

    #[test]
    fn split_aliases_share_one_word_and_flush_into_private_pages_only() {
        let offset = PAGE_SIZE - 3;
        let views = [word(offset), word(offset)];
        let published = [RegionPages::from_bytes(&vec![3; PAGE_SIZE * 2])];
        let mut dirty = [PrivatePages::new()];
        let layout = layout();
        let mut p = PagedInvocation::new(&published, &mut dirty, &views).unwrap();
        p.bind_constants(&layout);
        assert_eq!(p.split.0.len(), 1);
        assert_eq!(&p.split.0[0].bytes[..8], &[3; 8]);
        let anchor = p.descriptors()[0].start;
        assert_eq!(p.prepare_write(0, offset, 1), Ok(1));
        assert_eq!(p.descriptors()[0].start, anchor);
        assert_eq!(p.descriptors()[0].length, SHARED_CONSTANT);
        assert_eq!(p.prepare_write(0, offset, 8), Ok(1));
        assert_eq!(p.descriptors()[0].length, PRIVATE_CONSTANT);
        p.split.0[0].bytes[..8].copy_from_slice(b"12345678");
        drop(p);
        for (i, expected) in b"12345678".iter().copied().enumerate() {
            let pos = offset + i;
            assert_eq!(
                dirty[0][&(pos / PAGE_SIZE)].0[pos % PAGE_SIZE].load(Relaxed),
                expected
            );
            assert_eq!(
                published[0].pages()[pos / PAGE_SIZE].byte(pos % PAGE_SIZE),
                3
            );
        }
        let mut resumed = PagedInvocation::new(&published, &mut dirty, &views).unwrap();
        resumed.bind_constants(&layout);
        assert_eq!(&resumed.split.0[0].bytes[..8], b"12345678");
    }

    #[test]
    fn overlapping_unbound_site_requires_the_page_table_even_for_an_exact_alias() {
        let offset = PAGE_SIZE - 3;
        let published = [RegionPages::from_bytes(&vec![3; PAGE_SIZE * 2])];
        for alias in [offset, offset + 1, offset - 1] {
            let views = [word(offset), word(offset), word(alias)];
            let rd = ReadPageTables::new(&published)
                .descriptors(&views, &layout())
                .unwrap();
            assert!(rd._split.0.is_empty());
            assert_eq!(rd[0].length, PAGED_VIEW | 8);
        }
    }
}
