use super::{Registry, Samples};
use alloc::{sync::Arc, vec};
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
use iface_block::{BlockDevice, BlockError, BlockRead, BlockWrite};
use iface_object::{CommitProbe, ObjectData, Objects};
use iface_platform::Clock;

/// Count actual payload reads and requests on the object store's swap device.
/// The result exporter uses a separate scratch disk after the sampling window.
#[derive(Default)]
pub struct StorageTraffic {
    payload_reads: AtomicU64,
    pub(super) sealed_reads: AtomicU64,
    pub(super) device_ops: AtomicU64,
    pub(super) page_copies: AtomicU64,
}

impl CommitProbe for StorageTraffic {
    fn now_ns(&self) -> u64 {
        0
    }

    fn record(&self, _: &'static str, _: u64, _: u64) {}

    fn commit_timing(&self) -> bool {
        false
    }

    fn count(&self, phase: &'static str, units: usize) {
        if phase == "sealed_body_read" {
            self.sealed_reads.fetch_add(units as u64, Relaxed);
        } else if phase == "object_payload_read" {
            self.payload_reads.fetch_add(units as u64, Relaxed);
        }
    }
}

impl StorageTraffic {
    pub fn observe(self: &Arc<Self>, device: Arc<dyn BlockDevice>) -> Arc<dyn BlockDevice> {
        Arc::new(ObservedDevice {
            device,
            traffic: self.clone(),
        })
    }
}

struct ObservedDevice {
    device: Arc<dyn BlockDevice>,
    traffic: Arc<StorageTraffic>,
}

impl BlockDevice for ObservedDevice {
    fn block_size(&self) -> usize {
        self.device.block_size()
    }
    fn block_count(&self) -> u64 {
        self.device.block_count()
    }

    fn read_blocks(&self, first: u64, dst: &mut [u8]) -> Result<(), BlockError> {
        self.traffic.device_ops.fetch_add(1, Relaxed);
        self.device.read_blocks(first, dst)
    }

    fn write_blocks(&self, first: u64, src: &[u8]) -> Result<(), BlockError> {
        self.traffic.device_ops.fetch_add(1, Relaxed);
        self.device.write_blocks(first, src)
    }

    fn read_batch(
        &self,
        reads: &mut [BlockRead<'_>],
        depth: core::num::NonZeroUsize,
    ) -> Result<(), BlockError> {
        self.traffic
            .device_ops
            .fetch_add(reads.len() as u64, Relaxed);
        self.device.read_batch(reads, depth)
    }

    fn write_batch(&self, writes: &[BlockWrite<'_>]) -> Result<(), BlockError> {
        self.traffic
            .device_ops
            .fetch_add(writes.len() as u64, Relaxed);
        self.device.write_batch(writes)
    }
}

pub(super) fn cached_object(r: &Registry) {
    let mut samples = Samples::new(r);
    let objects = r.require::<Arc<dyn Objects>>();
    let clock = r.require::<Arc<dyn Clock>>();
    let traffic = r.require::<Arc<StorageTraffic>>();
    let body = |n: u64| ObjectData {
        bytes: n.to_le_bytes().to_vec(),
        references: vec![],
    };
    let mut head = objects.create("program-result", body(0)).unwrap();
    let before = traffic.payload_reads.load(Relaxed);
    assert_eq!(
        objects.read(&head.id, Some(head.version)).unwrap().revision,
        head
    );
    assert!(traffic.payload_reads.load(Relaxed) > before);
    for n in 0..samples.count as u64 {
        let io = traffic.device_ops.load(Relaxed);
        let start = clock.now_ns();
        let row = objects.read(&head.id, Some(head.version)).unwrap();
        let elapsed = clock.now_ns() - start;
        let device_ops = traffic.device_ops.load(Relaxed) - io;
        assert_eq!(row.revision, head);
        assert_eq!(row.data.bytes.as_slice(), &n.to_le_bytes());
        let before = traffic.payload_reads.load(Relaxed);
        head.version = objects
            .update_if_version(&head.id, head.version, body(n + 1))
            .unwrap();
        samples.push([
            elapsed,
            device_ops,
            traffic.payload_reads.load(Relaxed) - before,
        ]);
    }
    samples.finish("m8-cached-object");
}

impl StorageTraffic {
    pub fn observe_pages(
        self: &Arc<Self>,
        pages: Arc<dyn iface_domain::RegionPageAllocator>,
    ) -> Arc<dyn iface_domain::RegionPageAllocator> {
        Arc::new(ObservedPages {
            pages,
            traffic: self.clone(),
        })
    }
}

struct ObservedPages {
    pages: Arc<dyn iface_domain::RegionPageAllocator>,
    traffic: Arc<StorageTraffic>,
}

impl iface_domain::RegionPageAllocator for ObservedPages {
    fn zeroed(&self) -> Arc<iface_domain::RegionPage> {
        self.pages.zeroed()
    }
    fn page_with_prefix(&self, bytes: &[u8]) -> Result<Arc<iface_domain::RegionPage>, iface_domain::Error> {
        let page = self.pages.page_with_prefix(bytes)?;
        if bytes.len() == iface_domain::PAGE_SIZE {
            self.traffic.page_copies.fetch_add(1, Relaxed);
        }
        Ok(page)
    }
    fn try_duplicate(&self, source: iface_domain::PageSource<'_>) -> Result<Arc<iface_domain::RegionPage>, iface_domain::Error> {
        let page = self.pages.try_duplicate(source)?;
        if matches!(source, iface_domain::PageSource::Working(_)) {
            self.traffic.page_copies.fetch_add(1, Relaxed);
        }
        Ok(page)
    }
    fn read_range(
        &self,
        page: &iface_domain::RegionPage,
        offset: usize,
        dst: &mut [u8],
    ) -> Result<(), iface_domain::Error> {
        self.pages.read_range(page, offset, dst)
    }
    fn write_range(
        &self,
        page: &iface_domain::RegionPage,
        offset: usize,
        src: &[u8],
    ) -> Result<(), iface_domain::Error> {
        if src.len() == iface_domain::PAGE_SIZE {
            self.traffic.page_copies.fetch_add(1, Relaxed);
        }
        self.pages.write_range(page, offset, src)
    }
    fn copy_page(&self, src: &iface_domain::RegionPage, dst: &iface_domain::RegionPage) {
        self.traffic.page_copies.fetch_add(1, Relaxed);
        self.pages.copy_page(src, dst);
    }
}
