//! An idle target admits shared readers, an exclusive writer (including Linux
//! COW mappings), or a cohort of atomic writers. A cohort owns one live image
//! per effective object. Its native callbacks run concurrently. A dirty step
//! freezes only its marked pages under the object operation turn. Dropping the
//! last admission hands the committed head back to ordinary borrowers.
use super::{Manager, Registry, group::Prepared};
use alloc::{collections::BTreeSet, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};
use iface_object::{
    AtomicOperand, AtomicPageAdmission, AtomicPageStep, ByteBacking, BytePin, ChangeKind,
    ObjectError, ObjectId, Objects, PAGE_SIZE, PageRecord, RegionPages, VersionHandle,
};
use iface_platform::Locked;
use spin::{Mutex, RwLock};

pub(crate) struct LiveRegion {
    id: ObjectId,
    len: usize,
    words: Vec<AtomicU64>,
    access: RwLock<()>,
    head: Mutex<(BytePin, PageRecord)>,
    _retained: VersionHandle,
}

impl LiveRegion {
    fn new(pin: &BytePin, mut record: PageRecord, retained: VersionHandle) -> Result<Self, ObjectError> {
        if pin.target != pin.source {
            record.references.clear();
        }
        let len = record.pages.len();
        let mut words = Vec::new();
        words.try_reserve_exact(len.div_ceil(8)).map_err(|_| ObjectError::OutOfMemory)?;
        let mut scratch = [0u8; 256];
        for offset in (0..len).step_by(scratch.len()) {
            let used = (len - offset).min(scratch.len());
            record.pages.read_range(offset, &mut scratch[..used])?;
            for chunk in scratch[..used].chunks(8) {
                let mut padded = [0; 8];
                padded[..chunk.len()].copy_from_slice(chunk);
                words.push(AtomicU64::new(u64::from_le_bytes(padded)));
            }
        }
        Ok(Self {
            id: pin.target.id.try_clone()?,
            len,
            words,
            access: RwLock::new(()),
            head: Mutex::new((pin.clone(), record)),
            _retained: retained,
        })
    }

    pub(crate) fn read_range(
        &self,
        mut offset: usize,
        mut dst: &mut [u8],
    ) -> Result<(), ObjectError> {
        if offset
            .checked_add(dst.len())
            .is_none_or(|end| end > self.len)
        {
            return Err(ObjectError::InvalidData);
        }
        while !dst.is_empty() {
            let within = offset % 8;
            let count = dst.len().min(8 - within);
            let bytes = self.words[offset / 8].load(Ordering::SeqCst).to_le_bytes();
            dst[..count].copy_from_slice(&bytes[within..within + count]);
            dst = &mut dst[count..];
            offset += count;
        }
        Ok(())
    }

    fn freeze(&self, index: usize) -> Result<Arc<iface_object::RegionPage>, ObjectError> {
        let start = index
            .checked_mul(PAGE_SIZE)
            .filter(|start| *start < self.len)
            .ok_or(ObjectError::InvalidData)?;
        let len = (self.len - start).min(PAGE_SIZE);
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(len.next_multiple_of(8)).map_err(|_| ObjectError::OutOfMemory)?;
        for word in &self.words[start / 8..start / 8 + len.div_ceil(8)] {
            bytes.extend_from_slice(&word.load(Ordering::Relaxed).to_le_bytes());
        }
        RegionPages::page_from_bytes(&bytes[..len])
    }
}

struct Step<L: Locked<Registry>> {
    manager: Arc<Manager<L>>,
    regions: Vec<Arc<LiveRegion>>,
    order: Vec<usize>,
    writable: Vec<bool>,
    holder: Option<ObjectId>,
}

impl<L: Locked<Registry>> Drop for Step<L> {
    fn drop(&mut self) {
        for region in &self.regions {
            let (holder, listener, next) = self.manager.registry.with(|r| {
                let (holder, next) = r.borrowed.leave_atomic(&region.id, self.holder.as_ref());
                (holder, r.on_borrow_release.clone(), next)
            });
            if let (Some(holder), Some(listener)) = (holder, listener) {
                listener(&region.id, &holder);
            }
            if let Some(wake) = next {
                wake();
            }
        }
    }
}

impl<L: Locked<Registry> + Send + Sync + 'static> AtomicPageStep for Step<L> {
    fn byte_len(&self, operand: usize) -> usize {
        self.regions[operand].len
    }

    fn with_operands(&self, run: &mut dyn FnMut(&[AtomicOperand<'_>])) {
        if let [region] = self.regions.as_slice() {
            let _guard = region.access.read();
            run(&[AtomicOperand::new(&region.words, self.writable[0])]);
            return;
        }
        let _guards: Vec<_> = self
            .order
            .iter()
            .map(|&i| self.regions[i].access.read())
            .collect();
        let operands: Vec<_> = self
            .regions
            .iter()
            .zip(&self.writable)
            .map(|(r, &write)| AtomicOperand::new(&r.words, write))
            .collect();
        run(&operands);
    }

    fn publish(&self, written: &[BTreeSet<usize>]) -> Result<(), ObjectError> {
        if written.len() != self.regions.len() {
            return Err(ObjectError::InvalidData);
        }
        if written
            .iter()
            .zip(&self.writable)
            .any(|(pages, &write)| !write && !pages.is_empty())
        {
            return Err(ObjectError::Unsupported);
        }
        let dirty: Vec<_> = self
            .order
            .iter()
            .copied()
            .filter(|&i| !written[i].is_empty())
            .collect();
        if dirty.is_empty() {
            return Ok(());
        }
        let manager = self.manager.as_ref();
        manager.mutate(|record| {
            manager.ordered_backing(dirty.iter().map(|&i| &self.regions[i].id), || {
                let guards: Vec<_> = dirty
                    .iter()
                    .map(|&i| self.regions[i].access.write())
                    .collect();
                let mut prepared = Vec::with_capacity(dirty.len());
                for &slot in &dirty {
                    let region = &self.regions[slot];
                    let (pin, old) = region.head.lock().clone();
                    let mut pages = alloc::collections::BTreeMap::new();
                    for &index in &written[slot] {
                        pages.insert(index, region.freeze(index)?);
                    }
                    let mut next = pin.target.clone();
                    next.version = next.version.checked_add(1).ok_or(ObjectError::Exhausted)?;
                    prepared.push(Prepared {
                        slot,
                        source: pin.source,
                        target: pin.target,
                        next,
                        data: PageRecord {
                            pages: old.pages.replacing(&pages)?,
                            references: old.references,
                        },
                        dirty: pages.keys().copied().collect(),
                        provider: manager.provider(&region.id.kind)?,
                    });
                }
                drop(guards);
                if let [one] = prepared.as_mut_slice() {
                    let backing = one
                        .provider
                        .byte_backing(&one.target, &one.source)
                        .ok_or(ObjectError::Unsupported)?;
                    one.next.version = match backing {
                        ByteBacking::Volatile(v) => v.publish_pages(&one.target, &one.data)?,
                        ByteBacking::Stored(s) => {
                            s.replace_dirty_pages(&one.target, &one.source, &one.data, &one.dirty)?
                        }
                    };
                    manager.note_change(
                        one.provider.as_ref(),
                        ChangeKind::Updated,
                        one.next.clone(),
                        record,
                    );
                } else {
                    manager.stage_lease_group(&prepared, record)?;
                }
                for p in prepared {
                    let mut head = self.regions[p.slot].head.lock();
                    *head = (
                        BytePin {
                            target: p.next.clone(),
                            source: p.next,
                            write: true,
                        },
                        p.data,
                    );
                }
                Ok(())
            })
        })
    }
}

struct LiveRead<L: Locked<Registry>> {
    _admission: Step<L>,
    revision: iface_object::ObjectVersion,
    pages: RegionPages,
}

impl<L: Locked<Registry> + Send + Sync> iface_object::RegionLease for LiveRead<L> {
    fn revision(&self) -> &iface_object::ObjectVersion {
        &self.revision
    }
    fn view(&self) -> &RegionPages {
        &self.pages
    }
    fn commit(
        &mut self,
        written: &alloc::collections::BTreeMap<usize, Arc<iface_object::RegionPage>>,
    ) -> Result<iface_object::Version, ObjectError> {
        if written.is_empty() {
            Ok(self.revision.version)
        } else {
            Err(ObjectError::Unsupported)
        }
    }
}

impl<L: Locked<Registry> + Send + Sync + 'static> Manager<L> {
    // A read-only current borrow may sample a live cohort between native entries.
    // It holds a detached snapshot for its lifetime; region_pages(revision) always
    // returns that revision's committed bytes, even for the same target version.
    pub(super) fn borrow_live_read(
        self: &Arc<Self>,
        pin: &BytePin,
        holder: Option<&ObjectId>,
    ) -> Result<Option<alloc::boxed::Box<dyn iface_object::RegionLease>>, ObjectError> {
        let region = self.registry.with(|r| {
            let Some(live) = r.borrowed.live_region(&pin.target.id) else {
                return Ok(None);
            };
            if !r.borrowed.atomic_available(pin, holder) {
                return Err(ObjectError::Conflict);
            }
            r.borrowed.join_atomic(&pin.target.id, live.clone(), holder);
            Ok(Some(live))
        })?;
        let Some(region) = region else {
            return Ok(None);
        };
        let step = Step {
            manager: self.clone(),
            regions: alloc::vec![region.clone()],
            order: alloc::vec![0],
            writable: alloc::vec![false],
            holder: holder.cloned(),
        };
        let pages = self.ordered_backing([&pin.target.id], || {
            let guard = region.access.write();
            let head = region.head.lock();
            if head.0.target != pin.target || head.0.source != pin.source {
                return Err(ObjectError::Conflict);
            }
            drop(head);
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(region.len).map_err(|_| ObjectError::OutOfMemory)?;
            bytes.resize(region.len, 0);
            region.read_range(0, &mut bytes)?;
            drop(guard);
            RegionPages::try_from_bytes(&bytes)
        })?;
        Ok(Some(alloc::boxed::Box::new(LiveRead {
            _admission: step,
            revision: pin.target.clone(),
            pages,
        })))
    }

    pub(crate) fn atomic_pages(
        self: Arc<Self>,
        pins: &[BytePin],
        holder: Option<&ObjectId>,
    ) -> Result<AtomicPageAdmission, ObjectError> {
        if !pins.iter().any(|p| p.write) {
            return Err(ObjectError::Unsupported);
        }
        let mut order: Vec<_> = (0..pins.len()).collect();
        order.sort_unstable_by_key(|&i| &pins[i].target.id);
        if order
            .windows(2)
            .any(|w| pins[w[0]].target.id == pins[w[1]].target.id)
        {
            return Err(ObjectError::InvalidData);
        }
        self.ordered_backing(pins.iter().map(|p| &p.target.id), || {
            let mut regions = Vec::with_capacity(pins.len());
            for pin in pins {
                let id = &pin.target.id;
                let state = self.registry.with(|r| {
                    r.borrowed
                        .atomic_available(pin, holder)
                        .then(|| r.borrowed.live_region(id))
                });
                let Some(existing) = state else {
                    return Ok(AtomicPageAdmission::Contended(pin.clone()));
                };
                if let Some(region) = existing {
                    let matches = {
                        let head = region.head.lock();
                        head.0.target == pin.target && head.0.source == pin.source
                    };
                    if !matches {
                        return Ok(AtomicPageAdmission::Contended(pin.clone()));
                    }
                    regions.push(region);
                } else {
                    let provider = self.provider(&id.kind)?;
                    let version = match provider
                        .byte_backing(&pin.target, &pin.source)
                        .ok_or(ObjectError::Unsupported)?
                    {
                        ByteBacking::Volatile(memory) => memory.latest_version(id)?,
                        ByteBacking::Stored(store) => store.latest_version(id)?,
                    };
                    if version != pin.target.version {
                        return Ok(AtomicPageAdmission::Contended(pin.clone()));
                    }
                    let record = self.page_record(&pin.source)?;
                    let retained = self.retain_version(&pin.target)?;
                    let live = LiveRegion::new(pin, record, retained)?;
                    regions.push(Arc::try_new(live).map_err(|_| ObjectError::OutOfMemory)?);
                }
            }
            // Ordinary admission does not take an object operation turn, so
            // recheck the complete set before installing any of the reservations.
            if let Some(pin) = self.registry.with(|r| {
                if let Some(pin) = pins
                    .iter()
                    .find(|pin| !r.borrowed.atomic_available(pin, holder))
                {
                    return Some(pin.clone());
                }
                for (pin, region) in pins.iter().zip(&regions) {
                    r.borrowed
                        .join_atomic(&pin.target.id, region.clone(), holder);
                }
                None
            }) {
                return Ok(AtomicPageAdmission::Contended(pin));
            }
            Ok(AtomicPageAdmission::Granted(Arc::new(Step {
                manager: self.clone(),
                regions,
                order,
                writable: pins.iter().map(|p| p.write).collect(),
                holder: holder.cloned(),
            })))
        })
    }
}
