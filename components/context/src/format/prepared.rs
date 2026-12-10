use super::{Body, Head, Manifest, OpenHead, Outputs, PAGE_ENTRIES, Page, Request, Sealed, unpack};
use alloc::{sync::Arc, vec::Vec};
use iface_context::{OpenSegment, ResolvedSegment, Segment, SegmentKind};
use iface_object::{ContentHash, ObjectError, ObjectStore};

#[derive(Clone, Copy)]
pub(crate) struct SealedRow {
    kind: SegmentKind,
    hash: ContentHash,
    pub bytes: usize,
    pub protected: bool,
}

impl SealedRow {
    pub fn segment(self) -> Segment {
        Segment::Sealed {
            kind: self.kind,
            hash: self.hash,
        }
    }
}

type ReadBody<'a> = dyn Fn(ContentHash) -> Result<ResolvedSegment, ObjectError> + 'a;

fn prepare_rows(entries: Vec<Sealed>, read: &ReadBody<'_>) -> Result<Vec<SealedRow>, ObjectError> {
    entries
        .into_iter()
        .map(|entry| {
            let hash = ContentHash(entry.hash);
            let body = read(hash)?.body;
            if body.kind != entry.kind {
                return Err(ObjectError::InvalidData);
            }
            Ok(SealedRow {
                kind: entry.kind,
                hash,
                bytes: body.bytes(),
                protected: body.protected(),
            })
        })
        .collect()
}

fn decoded<T: Send + Sync + 'static>(
    store: &dyn ObjectStore,
    hash: ContentHash,
    share: bool,
    parse: impl Fn(&[u8]) -> Result<T, ObjectError>,
) -> Result<Arc<T>, ObjectError> {
    if share {
        return Ok(store.shared_block(hash)?.decode(parse)?.0);
    }
    Ok(Arc::new(parse(&store.get_block(hash)?)?))
}

struct PreparedPage {
    previous: Option<[u8; 32]>,
    rows: Vec<SealedRow>,
}

/// Completed descriptor pages are immutable across turns. Keep only their
/// metadata here, so old context revisions never pin the decoded payloads.
pub(crate) struct History {
    pages: Vec<Arc<PreparedPage>>,
    recent: Vec<SealedRow>,
    pub count: usize,
    pub bytes: usize,
}

impl History {
    pub fn rows(&self) -> impl Iterator<Item = &SealedRow> {
        self.pages
            .iter()
            .rev()
            .flat_map(|page| &page.rows)
            .chain(&self.recent)
    }
}

impl Head {
    fn prepare(
        self,
        store: &dyn ObjectStore,
        share: bool,
        read: &ReadBody<'_>,
    ) -> Result<(Arc<History>, Body), ObjectError> {
        let recent = prepare_rows(self.page.entries, read)?;
        if recent.len() > PAGE_ENTRIES {
            return Err(ObjectError::InvalidData);
        }
        let mut remaining = self
            .count
            .checked_sub(recent.len())
            .ok_or(ObjectError::InvalidData)?;
        let mut pages = Vec::new();
        let mut previous = self.page.previous;
        while let Some(hash) = previous {
            remaining = remaining
                .checked_sub(PAGE_ENTRIES)
                .ok_or(ObjectError::InvalidData)?;
            let page = decoded(store, ContentHash(hash), share, |bytes| {
                let page: Page = unpack(super::DIRECTORY_BLOCK, bytes)?;
                if page.entries.len() != PAGE_ENTRIES {
                    return Err(ObjectError::InvalidData);
                }
                Ok(PreparedPage {
                    previous: page.previous,
                    rows: prepare_rows(page.entries, read)?,
                })
            })?;
            previous = page.previous;
            pages.push(page);
        }
        if remaining != 0 {
            return Err(ObjectError::InvalidData);
        }
        let history = History {
            recent,
            pages,
            count: self.count,
            bytes: self.sealed_bytes,
        };
        Ok((Arc::new(history), self.open))
    }
}

struct PreparedBase {
    history: Arc<History>,
    open: Body,
    outputs: Outputs,
}

impl Request {
    pub(crate) fn prepare(
        self,
        store: &dyn ObjectStore,
        share: bool,
        read: &ReadBody<'_>,
    ) -> Result<(Arc<History>, OpenSegment), ObjectError> {
        let (history, open) = match self {
            Self::Head(head, _) => head.prepare(store, share, read)?,
            Self::Open(log) => return log.prepared_tail(store, share, read),
            Self::Manifest(Manifest { sealed, open }) => {
                let recent = prepare_rows(sealed, read)?;
                let bytes = recent
                    .iter()
                    .try_fold(0usize, |n, row| n.checked_add(row.bytes))
                    .ok_or(ObjectError::Exhausted)?;
                (
                    Arc::new(History {
                        count: recent.len(),
                        bytes,
                        recent,
                        pages: Vec::new(),
                    }),
                    open,
                )
            }
            _ => return Err(ObjectError::InvalidData),
        };
        Ok((history, open.into()))
    }
}

impl OpenHead {
    fn prepared_tail(
        self,
        store: &dyn ObjectStore,
        share: bool,
        read: &ReadBody<'_>,
    ) -> Result<(Arc<History>, OpenSegment), ObjectError> {
        let base = decoded(store, ContentHash(self.base), share, |bytes| {
            let (head, outputs): (Head, Outputs) = unpack(super::OPEN_BASE, bytes)?;
            let (history, open) = head.prepare(store, share, read)?;
            Ok(PreparedBase {
                history,
                open,
                outputs,
            })
        })?;
        let mut open = base.open.clone();
        self.replay(
            store,
            base.history.count,
            base.history.bytes,
            &mut open,
            &mut base.outputs.clone(),
        )?;
        Ok((base.history.clone(), open.into()))
    }
}
