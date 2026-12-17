//! A single-boot extent allocator. Device contents have no meaning until the
//! in-memory owner table assigns an extent, so old media is never mounted.
use alloc::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
    vec,
    vec::Vec,
};
use iface_block::BlockDevice;
use iface_object::{
    AgentImage, ObjectData, ObjectError, ObjectId, ObjectRecord, ObjectVersion, SwapStore,
};
use iface_platform::Locked;

/// An immutable payload extent. Readers hold the allocation until their I/O finishes.
pub(super) trait SwapBlock: Send + Sync {
    fn read(&self) -> Result<Arc<iface_object::ResidentBlock>, ObjectError>;
}

pub(super) trait BlockSwap: Send + Sync {
    /// Read an owner's context revision without installing or consuming the image.
    fn read_context(
        &self,
        owner: &ObjectVersion,
        context: &ObjectVersion,
    ) -> Result<Option<Arc<ObjectRecord>>, ObjectError>;

    fn save_blocks(
        self: Arc<Self>,
        blocks: &[Arc<iface_object::ResidentBlock>],
    ) -> Result<Vec<Arc<dyn SwapBlock>>, ObjectError>;

    /// Revisions retire independently. A backend may store them without payload-page metadata.
    fn save_records(
        self: Arc<Self>,
        records: &[Arc<iface_object::ResidentBlock>],
    ) -> Result<Vec<Arc<dyn SwapBlock>>, ObjectError>;
}

// Demand reads of adjoining cold heads share at most one 32 KiB window.
// Payload pages have a separate bounded cache so dialogue scans cannot evict it.
const HEAD_READAHEAD: usize = 32 * 1024;
const PAYLOAD_PAGE: usize = 64 * 1024;
const CACHED_PAGES: usize = 4;
// A burst of wakes can fault distinct, just-parked descriptors concurrently.
// Keep at most one sector tag and 256 encoded bytes per slot (32 KiB of data).
// Payloads, decoded objects and extent leases never enter this write cache.
const RECORD_SLOTS: usize = 128;
const SMALL_RECORD: usize = 256;
type RecordHint = (u64, Arc<iface_object::ResidentBlock>);

const MAGIC: &[u8; 8] = b"SWAPIMG1";

#[derive(Clone, Copy)]
struct Extent {
    first: u64,
    blocks: u64,
    bytes: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExtentKind {
    Head,
    Payload,
    Record,
}

struct Allocation {
    extent: Extent,
    readers: usize,
    owned: bool,
}

#[doc(hidden)]
#[derive(Default)]
pub struct Allocator {
    free: BTreeMap<u64, u64>,
    owners: BTreeMap<ObjectId, ImageLocation>,
    // A single small verified row can serve repeated readers of a sleeping
    // sibling. This owns no extent, version lease or payload block.
    last_context: Option<(u64, u64, Arc<ObjectRecord>)>,
    allocations: BTreeMap<u64, Allocation>,
    used_blocks: u64,
    next_sequential: Option<u64>,
    head_window: Option<HeadWindow>,
    // Cache one small immutable revision. The extent holder invalidates this
    // hint before its sector can be allocated to a different record.
    last_record: Option<RecordHint>,
    written: Vec<Option<RecordHint>>,
    payload_pages: VecDeque<(u64, Arc<Vec<u8>>)>,
}

struct ImageLocation {
    first: u64,
    context: core::ops::Range<usize>,
}

struct HeadWindow {
    first: u64,
    images: BTreeSet<u64>,
    data: Arc<Vec<u8>>,
}

impl Allocator {
    fn allocate(&mut self, blocks: u64, payload: bool) -> Option<u64> {
        // Keep small activation records adjacent even when immutable bodies are shared,
        // released or replaced independently. Both ends use the same free-space map.
        let (&first, &length) = if payload {
            self.free
                .iter()
                .rev()
                .find(|(_, length)| **length >= blocks)?
        } else {
            self.free.iter().find(|(_, length)| **length >= blocks)?
        };
        let remaining = length - blocks;
        self.free.remove(&first);
        if remaining != 0 {
            self.free
                .insert(if payload { first } else { first + blocks }, remaining);
        }
        self.used_blocks += blocks;
        Some(if payload { first + remaining } else { first })
    }

    fn release(&mut self, mut first: u64, mut blocks: u64) {
        self.used_blocks -= blocks;
        if let Some((&prev, &length)) = self.free.range(..first).next_back()
            && prev + length == first
        {
            self.free.remove(&prev);
            first = prev;
            blocks += length;
        }
        if let Some((&next, &length)) = self.free.range(first..).next()
            && first + blocks == next
        {
            self.free.remove(&next);
            blocks += length;
        }
        self.free.insert(first, blocks);
    }

    fn reserve_batch(&mut self, parts: &[(u64, usize)], kind: ExtentKind) -> Option<Vec<Extent>> {
        let total_blocks = parts
            .iter()
            .try_fold(0u64, |sum, (blocks, _)| sum.checked_add(*blocks))?;
        if total_blocks == 0 {
            return Some(Vec::new());
        }
        let mut extents = Vec::new();
        extents.try_reserve_exact(parts.len()).ok()?;
        let mut first = self.allocate(total_blocks, kind != ExtentKind::Head)?;
        for &(blocks, bytes) in parts {
            let extent = Extent {
                first,
                blocks,
                bytes,
            };
            if kind != ExtentKind::Record {
                self.allocations.insert(
                    first,
                    Allocation {
                        extent,
                        readers: 0,
                        owned: false,
                    },
                );
            }
            extents.push(extent);
            first += blocks;
        }
        Some(extents)
    }

    fn commit(&mut self, owner: ObjectId, extent: Extent, context: core::ops::Range<usize>) {
        self.allocations
            .get_mut(&extent.first)
            .expect("reserved swap extent")
            .owned = true;
        if let Some(old) = self.owners.insert(
            owner,
            ImageLocation {
                first: extent.first,
                context,
            },
        ) {
            self.retire(old.first);
        }
    }

    fn begin_read(&mut self, owner: &ObjectId) -> Option<Extent> {
        let first = self.owners.get(owner)?.first;
        let allocation = self.allocations.get_mut(&first)?;
        allocation.readers += 1;
        Some(allocation.extent)
    }

    fn end_read(&mut self, first: u64) {
        let release = if let Some(allocation) = self.allocations.get_mut(&first) {
            assert!(allocation.readers > 0, "swap reader count underflow");
            allocation.readers -= 1;
            !allocation.owned && allocation.readers == 0
        } else {
            false
        };
        if release {
            self.release_allocation(first);
        }
    }

    fn retire(&mut self, first: u64) {
        let release = if let Some(allocation) = self.allocations.get_mut(&first) {
            allocation.owned = false;
            allocation.readers == 0
        } else {
            false
        };
        if release {
            self.release_allocation(first);
        }
    }

    fn release_allocation(&mut self, first: u64) {
        if let Some(allocation) = self.allocations.remove(&first) {
            if self
                .last_context
                .as_ref()
                .is_some_and(|(address, _, _)| *address == first)
            {
                self.last_context = None;
            }
            if let Some(window) = &mut self.head_window {
                window.images.remove(&first);
            }
            self.payload_pages.retain(|(address, _)| *address != first);
            self.release(first, allocation.extent.blocks);
        }
    }
}

pub struct SwapArea<L> {
    device: Arc<dyn BlockDevice>,
    allocator: L,
}

/// Write aligned source bytes directly and reuse one sector for each unaligned tail.
/// Each logical extent, including an empty one, occupies at least one sector.
pub(super) fn write_separate(
    device: &dyn BlockDevice, mut first: u64, data: &[&[u8]],
) -> Result<(), ObjectError> {
    let block = device.block_size();
    let mut sector = [0u8; 512];
    let mut large = Vec::new();
    let tail = if block <= sector.len() {
        &mut sector[..block]
    } else {
        large.try_reserve_exact(block).map_err(|_| ObjectError::OutOfMemory)?;
        large.resize(block, 0);
        large.as_mut_slice()
    };
    for bytes in data {
        let (aligned, remainder) = bytes.split_at(bytes.len() / block * block);
        if !aligned.is_empty() {
            device.write_blocks(first, aligned).map_err(|_| ObjectError::Storage)?;
            first += (aligned.len() / block) as u64;
        }
        if bytes.is_empty() || !remainder.is_empty() {
            tail[..remainder.len()].copy_from_slice(remainder);
            tail[remainder.len()..].fill(0);
            device.write_blocks(first, tail).map_err(|_| ObjectError::Storage)?;
            first += 1;
        }
    }
    Ok(())
}

impl<L: Locked<Allocator> + Send + Sync> SwapArea<L> {
    pub fn new(
        device: Arc<dyn BlockDevice>,
        lock: impl FnOnce(Allocator) -> L,
    ) -> Result<Self, ObjectError> {
        if device.block_size() == 0 || device.block_count() == 0 {
            return Err(ObjectError::Storage);
        }
        let mut allocator = Allocator::default();
        if allocator.written.try_reserve_exact(RECORD_SLOTS).is_ok() {
            allocator.written.resize(RECORD_SLOTS, None);
        }
        allocator.free.insert(0, device.block_count());
        Ok(Self {
            device,
            allocator: lock(allocator),
        })
    }
    fn read_extent(&self, extent: Extent) -> Result<Vec<u8>, ObjectError> {
        let len = usize::try_from(extent.blocks).ok()
            .and_then(|n| n.checked_mul(self.device.block_size())).ok_or(ObjectError::Exhausted)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(len).map_err(|_| ObjectError::OutOfMemory)?;
        bytes.resize(len, 0);
        self.device
            .read_blocks(extent.first, &mut bytes)
            .map_err(|_| ObjectError::Storage)?;
        bytes.truncate(extent.bytes);
        Ok(bytes)
    }

    fn write_extents(&self, data: &[&[u8]], kind: ExtentKind) -> Result<Vec<Extent>, ObjectError> {
        if data.is_empty() {
            return Ok(Vec::new());
        }
        let block_size = self.device.block_size();
        let mut parts = Vec::new();
        parts.try_reserve_exact(data.len()).map_err(|_| ObjectError::OutOfMemory)?;
        for bytes in data {
            let blocks = u64::try_from(bytes.len().max(1).div_ceil(block_size))
                .map_err(|_| ObjectError::Exhausted)?;
            parts.push((blocks, bytes.len()));
        }
        let total_blocks = parts
            .iter()
            .try_fold(0u64, |sum, (blocks, _)| sum.checked_add(*blocks))
            .ok_or(ObjectError::Exhausted)?;
        let total_len = usize::try_from(total_blocks)
            .ok()
            .and_then(|blocks| blocks.checked_mul(block_size))
            .ok_or(ObjectError::Exhausted)?;
        let extents = self
            .allocator
            .with(|allocator| allocator.reserve_batch(&parts, kind))
            .ok_or(ObjectError::Exhausted)?;
        let first = extents.first().ok_or(ObjectError::Storage)?.first;
        let mut padded = Vec::new();
        let written = if let [bytes] = data && bytes.len() == total_len {
            self.device.write_blocks(first, bytes).map_err(|_| ObjectError::Storage)
        } else if padded.try_reserve_exact(total_len).is_ok() {
            padded.resize(total_len, 0);
            let mut cursor = 0;
            for (bytes, extent) in data.iter().zip(&extents) {
                padded[cursor..cursor + bytes.len()].copy_from_slice(bytes);
                cursor += extent.blocks as usize * block_size;
            }
            self.device.write_blocks(first, &padded).map_err(|_| ObjectError::Storage)
        } else {
            write_separate(&*self.device, first, data)
        };
        if let Err(error) = written {
            self.allocator.with(|allocator| {
                for extent in &extents {
                    if kind == ExtentKind::Record {
                        allocator.release(extent.first, extent.blocks);
                    } else {
                        allocator.release_allocation(extent.first);
                    }
                }
            });
            return Err(error);
        }
        Ok(extents)
    }
}

impl<L: Locked<Allocator> + Send + Sync> SwapArea<L> {
    fn read_context_data(
        &self,
        extent: Extent,
        range: core::ops::Range<usize>,
        owner_version: u64,
        revision: &ObjectVersion,
    ) -> Result<Option<Arc<ObjectRecord>>, ObjectError> {
        // Check the durable revision pair and context ID. Read only sectors
        // containing the header or the requested row, coalescing overlap.
        let sector = self.device.block_size();
        let header_len = MAGIC.len() + 2 * 8 + 4 + revision.id.kind.len() + 16;
        if header_len > range.start || range.end > extent.bytes {
            return Ok(None);
        }
        let header_blocks = header_len.div_ceil(sector);
        let first = range.start / sector;
        let end = range.end.div_ceil(sector);
        let prefix_blocks = if first <= header_blocks {
            end
        } else {
            header_blocks
        };
        let mut prefix = vec![0; prefix_blocks * sector];
        self.device
            .read_blocks(extent.first, &mut prefix)
            .map_err(|_| ObjectError::Storage)?;
        let mut header = &prefix[..header_len];
        if crate::row::take(&mut header, MAGIC.len())? != MAGIC
            || u64::from_le_bytes(crate::row::field(&mut header)?) != owner_version
            || u64::from_le_bytes(crate::row::field(&mut header)?) != revision.version
            || crate::row::read_id(&mut header)? != revision.id
        {
            return Ok(None);
        }
        let separate;
        let mut row = if first <= header_blocks {
            &prefix[range.clone()]
        } else {
            let mut bytes = vec![0; (end - first) * sector];
            self.device
                .read_blocks(extent.first + first as u64, &mut bytes)
                .map_err(|_| ObjectError::Storage)?;
            separate = bytes;
            &separate[range.start - first * sector..range.end - first * sector]
        };
        let data = decode_data(&mut row)?;
        if !row.is_empty() {
            return Err(ObjectError::Storage);
        }
        Ok(Some(Arc::new(ObjectRecord {
            revision: revision.clone(),
            data,
        })))
    }
}

impl<L: Locked<Allocator> + Send + Sync> SwapStore for SwapArea<L> {
    fn write_images(&self, images: &[&AgentImage]) -> Result<Vec<usize>, ObjectError> {
        if images.is_empty() {
            return Ok(Vec::new());
        }
        let encoded = images
            .iter()
            .map(|image| encode(image))
            .collect::<Result<Vec<_>, _>>()?;
        let data: Vec<_> = encoded.iter().map(|(bytes, _)| bytes.as_slice()).collect();
        let extents = self.write_extents(&data, ExtentKind::Head)?;
        let block_size = self.device.block_size();
        self.allocator.with(|allocator| {
            for ((image, extent), (_, range)) in images.iter().zip(&extents).zip(&encoded) {
                allocator.commit(image.agent.revision.id.clone(), *extent, range.clone());
            }
        });
        extents
            .iter()
            .map(|extent| {
                usize::try_from(extent.blocks)
                    .ok()
                    .and_then(|blocks| blocks.checked_mul(block_size))
                    .ok_or(ObjectError::Exhausted)
            })
            .collect()
    }

    fn read_image(&self, owner: &ObjectId) -> Result<Option<AgentImage>, ObjectError> {
        let sector = self.device.block_size();
        let plan = self.allocator.with(|a| {
            let extent = a.begin_read(owner)?;
            let sequential = a.next_sequential == Some(extent.first);
            let mut end = extent.first + extent.blocks;
            a.next_sequential = Some(end);
            let cached = a
                .head_window
                .as_ref()
                .filter(|w| w.images.contains(&extent.first))
                .map(|w| (w.data.clone(), (extent.first - w.first) as usize * sector));
            let mut neighbors = Vec::new();
            if cached.is_none() && sequential {
                let max_blocks = (HEAD_READAHEAD / sector) as u64;
                while let Some(next) = a.allocations.get_mut(&end) {
                    let available = max_blocks.saturating_sub(end - extent.first);
                    if !next.owned || next.extent.blocks > available {
                        break;
                    }
                    next.readers += 1;
                    neighbors.push(end);
                    end += next.extent.blocks;
                }
            }
            Some((extent, end, cached, neighbors))
        });
        let Some((extent, end, cached, neighbors)) = plan else {
            return Ok(None);
        };
        let result = if let Some((data, offset)) = cached {
            decode(owner, &data[offset..offset + extent.bytes])
        } else if neighbors.is_empty() {
            self.read_extent(extent)
                .and_then(|bytes| decode(owner, &bytes))
        } else {
            let blocks = end - extent.first;
            match self.read_extent(Extent {
                first: extent.first,
                blocks,
                bytes: blocks as usize * sector,
            }) {
                Ok(bytes) => {
                    let data = Arc::new(bytes);
                    let result = decode(owner, &data[..extent.bytes]);
                    self.allocator.with(|a| {
                        a.head_window = Some(HeadWindow {
                            first: extent.first,
                            images: neighbors.iter().copied().collect(),
                            data,
                        })
                    });
                    result
                }
                // An error in speculative neighbors must not hide a readable requested image.
                Err(_) => self
                    .read_extent(extent)
                    .and_then(|bytes| decode(owner, &bytes)),
            }
        };
        self.allocator.with(|a| {
            a.end_read(extent.first);
            for address in neighbors {
                a.end_read(address);
            }
        });
        result.map(Some)
    }

    fn remove_image(&self, owner: &ObjectId) -> Result<(), ObjectError> {
        self.allocator.with(|allocator| {
            if let Some(head) = allocator.owners.remove(owner) {
                allocator.retire(head.first);
            }
        });
        Ok(())
    }

    fn used_bytes(&self) -> usize {
        self.allocator
            .with(|allocator| allocator.used_blocks as usize * self.device.block_size())
    }
}

// The last Arc owns the sector range. Even a concurrent delete cannot
// return the range to the allocator while a version read is in flight.
struct RecordExtent<L: Locked<Allocator>> {
    area: Arc<SwapArea<L>>,
    extent: Extent,
}

impl<L: Locked<Allocator> + Send + Sync> SwapBlock for RecordExtent<L> {
    fn read(&self) -> Result<Arc<iface_object::ResidentBlock>, ObjectError> {
        let first = self.extent.first;
        if let Some(bytes) = self.area.allocator.with(|a| {
            a.written
                .get(first as usize % RECORD_SLOTS)
                .and_then(Option::as_ref)
                .filter(|(key, _)| *key == first)
                .or_else(|| a.last_record.as_ref().filter(|(key, _)| *key == first))
                .map(|(_, v)| v.clone())
        }) {
            return Ok(bytes);
        }
        let bytes = iface_object::ResidentBlock::from_owned(self.area.read_extent(self.extent)?)?;
        if bytes.len() <= 4096 {
            self.area
                .allocator
                .with(|a| a.last_record = Some((first, bytes.clone())));
        }
        Ok(bytes)
    }
}

impl<L: Locked<Allocator>> Drop for RecordExtent<L> {
    fn drop(&mut self) {
        self.area.allocator.with(|a| {
            let sector = self.extent.first;
            if let Some(slot) = a.written.get_mut(sector as usize % RECORD_SLOTS)
                && slot.as_ref().is_some_and(|(first, _)| *first == sector)
            {
                *slot = None;
            }
            if a.last_record
                .as_ref()
                .is_some_and(|(first, _)| *first == self.extent.first)
            {
                a.last_record = None;
            }
            a.release(self.extent.first, self.extent.blocks);
        });
    }
}

struct BlockExtent<L: Locked<Allocator>> {
    area: Arc<SwapArea<L>>,
    extent: Extent,
}

struct BlockSlice<L: Locked<Allocator>> {
    page: Arc<BlockExtent<L>>,
    offset: usize,
    len: usize,
}

impl<L: Locked<Allocator> + Send + Sync> SwapBlock for BlockSlice<L> {
    fn read(&self) -> Result<Arc<iface_object::ResidentBlock>, ObjectError> {
        let area = &self.page.area;
        let extent = self.page.extent;
        let cached = area.allocator.with(|a| {
            let index = a
                .payload_pages
                .iter()
                .position(|(first, _)| *first == extent.first)?;
            let (first, page) = a.payload_pages.remove(index)?;
            a.payload_pages.push_back((first, page.clone()));
            Some(page)
        });
        let bytes = match cached {
            Some(bytes) => bytes,
            None => {
                let bytes = Arc::new(area.read_extent(extent)?);
                if extent.bytes <= PAYLOAD_PAGE {
                    area.allocator.with(|a| {
                        a.payload_pages.retain(|(first, _)| *first != extent.first);
                        if a.payload_pages.len() == CACHED_PAGES {
                            a.payload_pages.pop_front();
                        }
                        a.payload_pages.push_back((extent.first, bytes.clone()));
                    });
                }
                bytes
            }
        };
        iface_object::ResidentBlock::try_copy(&bytes[self.offset..self.offset + self.len])
    }
}

impl<L: Locked<Allocator>> Drop for BlockExtent<L> {
    fn drop(&mut self) {
        self.area
            .allocator
            .with(|allocator| allocator.release_allocation(self.extent.first));
    }
}

impl<L: Locked<Allocator> + Send + Sync + 'static> BlockSwap for SwapArea<L> {
    fn read_context(
        &self,
        owner: &ObjectVersion,
        revision: &ObjectVersion,
    ) -> Result<Option<Arc<ObjectRecord>>, ObjectError> {
        let plan = self.allocator.with(|a| {
            let range = a.owners.get(&owner.id)?.context.clone();
            let extent = a.begin_read(&owner.id)?;
            let cached = a.last_context.as_ref().and_then(|(first, version, row)| {
                (*first == extent.first && *version == owner.version && row.revision == *revision)
                    .then(|| row.clone())
            });
            Some((extent, range, cached))
        });
        let Some((extent, range, cached)) = plan else {
            return Ok(None);
        };
        let read = match cached {
            Some(row) => Ok(Some(row)),
            None => self.read_context_data(extent, range.clone(), owner.version, revision),
        };
        self.allocator.with(|a| {
            let current = a
                .owners
                .get(&owner.id)
                .is_some_and(|h| h.first == extent.first);
            if current
                && range.len() <= 4096
                && let Ok(Some(row)) = &read
            {
                a.last_context = Some((extent.first, owner.version, row.clone()));
            }
            a.end_read(extent.first);
            if current { read } else { Ok(None) }
        })
    }

    fn save_records(
        self: Arc<Self>,
        records: &[Arc<iface_object::ResidentBlock>],
    ) -> Result<Vec<Arc<dyn SwapBlock>>, ObjectError> {
        let data: Vec<&[u8]> = records.iter().map(|record| &record[..]).collect();
        Ok(self
            .write_extents(&data, ExtentKind::Record)?
            .into_iter()
            .zip(data)
            .map(|(extent, bytes)| {
                // Install only after successful I/O, before publishing the extent.
                // A right-sized copy prevents a small slice retaining a larger
                // allocation. Cache allocation failure falls back to normal I/O.
                if bytes.len() <= SMALL_RECORD
                    && let Ok(copy) = iface_object::ResidentBlock::try_copy(bytes)
                {
                    let first = extent.first;
                    self.allocator.with(|a| {
                        if let Some(slot) = a.written.get_mut(first as usize % RECORD_SLOTS) {
                            *slot = Some((first, copy));
                        }
                    });
                }
                Arc::new(RecordExtent {
                    area: self.clone(),
                    extent,
                }) as Arc<dyn SwapBlock>
            })
            .collect())
    }

    fn save_blocks(
        self: Arc<Self>,
        blocks: &[Arc<iface_object::ResidentBlock>],
    ) -> Result<Vec<Arc<dyn SwapBlock>>, ObjectError> {
        let mut pages: Vec<Vec<u8>> = Vec::new();
        let mut slices = Vec::with_capacity(blocks.len());
        for block in blocks {
            if pages
                .last()
                .is_none_or(|p| p.len().saturating_add(block.len()) > PAYLOAD_PAGE)
            {
                pages.push(Vec::new());
            }
            let index = pages.len() - 1;
            let page = &mut pages[index];
            slices.push((index, page.len(), block.len()));
            page.extend_from_slice(block);
        }
        let data: Vec<_> = pages.iter().map(Vec::as_slice).collect();
        let extents: Vec<_> = self
            .write_extents(&data, ExtentKind::Payload)?
            .into_iter()
            .map(|extent| {
                Arc::new(BlockExtent {
                    area: self.clone(),
                    extent,
                })
            })
            .collect();
        Ok(slices
            .into_iter()
            .map(|(index, offset, len)| {
                Arc::new(BlockSlice {
                    page: extents[index].clone(),
                    offset,
                    len,
                }) as Arc<dyn SwapBlock>
            })
            .collect())
    }
}

pub(super) fn encode_data(out: &mut Vec<u8>, data: &ObjectData) -> Result<(), ObjectError> {
    encode_bytes(out, &data.bytes, [&[], &data.references])
}

pub(super) fn encode_bytes(
    out: &mut Vec<u8>,
    bytes: &[u8],
    references: [&[iface_object::Reference]; 2],
) -> Result<(), ObjectError> {
    let len = u64::try_from(bytes.len()).map_err(|_| ObjectError::Exhausted)?;
    out.extend_from_slice(&len.to_le_bytes());
    crate::row::push_refs(out, references)?;
    out.extend_from_slice(bytes);
    Ok(())
}

fn encode(image: &AgentImage) -> Result<(Vec<u8>, core::ops::Range<usize>), ObjectError> {
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&image.agent.revision.version.to_le_bytes());
    out.extend_from_slice(&image.context.revision.version.to_le_bytes());
    crate::row::push_id(&mut out, &image.context.revision.id)?;
    encode_data(&mut out, &image.agent.data)?;
    let start = out.len();
    encode_data(&mut out, &image.context.data)?;
    let context = start..out.len();
    let count = u32::try_from(image.blocks.len()).map_err(|_| ObjectError::Exhausted)?;
    out.extend_from_slice(&count.to_le_bytes());
    for (hash, bytes) in &image.blocks {
        out.extend_from_slice(&hash.0);
        let len = u64::try_from(bytes.len()).map_err(|_| ObjectError::Exhausted)?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(bytes);
    }
    Ok((out, context))
}

pub(super) fn decode_data(input: &mut &[u8]) -> Result<ObjectData, ObjectError> {
    let len = u64::from_le_bytes(crate::row::field(input)?) as usize;
    let references = crate::row::read_refs(input)?;
    let bytes = crate::row::take(input, len)?.to_vec();
    Ok(ObjectData { bytes, references })
}

fn decode(owner: &ObjectId, input: &[u8]) -> Result<AgentImage, ObjectError> {
    let mut rest = input;
    if crate::row::take(&mut rest, MAGIC.len())? != MAGIC {
        return Err(ObjectError::Storage);
    }
    let agent_version = u64::from_le_bytes(crate::row::field(&mut rest)?);
    let context_version = u64::from_le_bytes(crate::row::field(&mut rest)?);
    let context_id = crate::row::read_id(&mut rest)?;
    let agent_data = decode_data(&mut rest)?;
    let context_data = decode_data(&mut rest)?;
    let count = u32::from_le_bytes(crate::row::field(&mut rest)?) as usize;
    if count > rest.len() / 40 {
        return Err(ObjectError::Storage);
    }
    let mut blocks = Vec::with_capacity(count);
    for _ in 0..count {
        let hash = iface_object::ContentHash(crate::row::field(&mut rest)?);
        let len = u64::from_le_bytes(crate::row::field(&mut rest)?) as usize;
        blocks.push((hash, crate::row::take(&mut rest, len)?.to_vec()));
    }
    if !rest.is_empty() {
        return Err(ObjectError::Storage);
    }
    Ok(AgentImage::new(
        ObjectRecord {
            revision: ObjectVersion {
                id: owner.clone(),
                version: agent_version,
            },
            data: agent_data,
        },
        ObjectRecord {
            revision: ObjectVersion {
                id: context_id,
                version: context_version,
            },
            data: context_data,
        },
    )
    .with_blocks(blocks))
}
