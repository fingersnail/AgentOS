//! Transitional PCI virtio BAR0, split rings, MSI-X and INTx on QEMU pc.
//! Queue descriptors are constructed here from bounded ranges of pinned DMA
//! slots. No caller supplies a physical address or can edit a submitted slot.
use crate::{
    machine::{in8, out8},
    memory::Pages,
    sync::{InstallSlot, ThreadLock},
};
use alloc::{boxed::Box, vec, vec::Vec};
use core::{
    arch::asm,
    mem, ptr,
    sync::atomic::{AtomicBool, AtomicU64, Ordering, fence},
};
use iface_platform::{Interrupt, Locked};

mod msix;
use msix::{Msix, Route};

/// Split-ring notification thresholds in the trailing entry of each ring.
pub const EVENT_IDX: u32 = 1 << 29;
/// Legacy virtio-blk keeps its configured writeback mode at DRIVER_OK.
pub const BLK_CONFIG_WCE: u32 = 1 << 11;

unsafe fn in16(port: u16) -> u16 {
    let value;
    unsafe { asm!("in ax, dx", in("dx") port, out("ax") value, options(nostack)) };
    value
}
unsafe fn in32(port: u16) -> u32 {
    let value;
    unsafe { asm!("in eax, dx", in("dx") port, out("eax") value, options(nostack)) };
    value
}
unsafe fn out16(port: u16, value: u16) {
    unsafe { asm!("out dx, ax", in("dx") port, in("ax") value, options(nostack)) }
}
unsafe fn out32(port: u16, value: u32) {
    unsafe { asm!("out dx, eax", in("dx") port, in("eax") value, options(nostack)) }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Kind {
    Ethernet,
    Block,
}
// Per-open IDs index interrupt vectors and MSI-X windows, independently of BDF.
static PCI: ThreadLock<[Option<crate::pci::Address>; 32]> = ThreadLock::new([None; 32]);
static IRQ_DEVICES: [InstallSlot<&'static Device>; 32] = [const { InstallSlot::new() }; 32];
static IRQ_VECTORS: ThreadLock<u64> = ThreadLock::new(0);

pub struct Device {
    kind: Kind,
    port: u16,
    route: Route,
    legacy_reads: AtomicU64,
    generation: AtomicU64,
    service: InstallSlot<Box<dyn Fn() + Send + Sync>>,
    pending: AtomicBool,
    features: u32,
}

impl Device {
    pub fn open(kind: Kind, wanted: u32) -> Option<&'static Self> {
        Self::open_index(kind, 0, wanted)
    }

    /// Select a device of this kind in ascending PCI slot order. The ordinal
    /// stays the same even after other drivers have claimed preceding slots.
    pub fn open_index(kind: Kind, index: usize, wanted: u32) -> Option<&'static Self> {
        let pci_id = ((0x1000 + kind as u32) << 16) | 0x1af4;
        let (port, route) = PCI.with(|claimed| unsafe {
            let address = crate::pci::devices()
                .iter()
                .filter(|dev| dev.id == pci_id)
                .nth(index)?
                .address;
            if claimed.contains(&Some(address)) {
                return None;
            }
            let preferred = usize::from(address.slot());
            let slot = if claimed[preferred].is_none() {
                preferred
            } else {
                claimed.iter().position(Option::is_none)?
            };
            let crate::pci::Bar::Io(bar) = address.bar(0)? else {
                return None;
            };
            if !(0x100..=0xffc0).contains(&bar) {
                return None;
            }
            let line = address.read(0x3c) as u8;
            address.update16(4, |cmd| (cmd | 7) & !(1 << 10));
            let port = (bar & !3) as u16;
            out8(port + 18, 0);
            while in8(port + 18) != 0 {
                core::hint::spin_loop();
            }
            let route = if let Some(msix) = Msix::install(address, slot, port, kind) {
                Route::Message(msix)
            } else if (1..16).contains(&line) {
                Route::Pin(line)
            } else {
                return None;
            };
            claimed[slot] = Some(address);
            Some((port, route))
        })?;
        let features = unsafe {
            out8(port + 18, 1);
            out8(port + 18, 3);
            // Only features understood by this transport and its two drivers.
            let allowed = match kind {
                Kind::Ethernet => (1 << 5) | EVENT_IDX,
                Kind::Block => (1 << 9) | (1 << 5) | BLK_CONFIG_WCE | EVENT_IDX,
            };
            let chosen = in32(port) & wanted & allowed;
            out32(port + 4, chosen);
            chosen
        };
        let device: &'static Self = Box::leak(Box::new(Self {
            kind,
            port,
            route,
            legacy_reads: AtomicU64::new(0),
            features,
            generation: AtomicU64::new(0),
            service: InstallSlot::new(),
            pending: AtomicBool::new(false),
        }));
        let vector = device.route.vector();
        if matches!(kind, Kind::Ethernet) {
            crate::apic::network_vector(vector);
        }
        IRQ_VECTORS.with(|vectors| {
            assert!(IRQ_DEVICES.iter().any(|slot| slot.install(device)));
            let bit = 1u64 << (vector - 0x50);
            if *vectors & bit == 0 {
                crate::apic::install_handler(vector, crate::apic::Handler::Virtio)
                    .expect("PCI vector");
                crate::apic::observe_vectors([vector], service_irq).expect("PCI completion carrier");
                if let Route::Pin(line) = device.route {
                    crate::ioapic::route(line, vector, true);
                }
                *vectors |= bit;
            }
        });
        Some(device)
    }

    pub fn features(&self) -> u32 {
        self.features
    }
    pub fn config(&self, byte: u16) -> u8 {
        assert!(byte < 32);
        let base = if matches!(self.route, Route::Message(_)) {
            24
        } else {
            20
        };
        unsafe { in8(self.port + base + byte) }
    }
    /// Read the legacy PCI device status without acknowledging an interrupt.
    pub fn driver_ready(&self) -> bool {
        const DRIVER_OK: u8 = 4;
        const NEEDS_RESET: u8 = 64;
        const FAILED: u8 = 128;
        let status = unsafe { in8(self.port + 18) };
        status & (DRIVER_OK | NEEDS_RESET | FAILED) == DRIVER_OK
    }
    pub fn ready(&self) {
        unsafe { out8(self.port + 18, 7) }
        if let Route::Message(msix) = &self.route {
            msix.unmask();
        }
    }
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
    pub fn trace_id(&self) -> u16 {
        self.port
    }
    pub fn on_completion(&self, service: Box<dyn Fn() + Send + Sync>) {
        assert!(
            self.service.install(service),
            "completion service already installed"
        );
    }

    fn route_completion(&self, cpu: u32) {
        self.route.set_cpu(cpu);
    }

    pub fn queue(&'static self, number: u16, chain: usize, max_slots: usize) -> Option<Queue> {
        self.queue_with_buffers(number, chain, max_slots, 1)
    }
    pub fn queue_with_buffers(
        &'static self,
        number: u16,
        chain: usize,
        max_slots: usize,
        pages_per_slot: usize,
    ) -> Option<Queue> {
        let stride = pages_per_slot.checked_mul(4096)?;
        if stride == 0 || stride > u32::MAX as usize {
            return None;
        }
        PCI.with(|_| unsafe {
            out16(self.port + 14, number);
            let size = usize::from(in16(self.port + 12));
            if size == 0
                || !size.is_power_of_two()
                || chain == 0
                || size < chain
                || max_slots == 0
                || in32(self.port + 8) != 0
            {
                return None;
            }
            if matches!(self.route, Route::Message(_)) {
                out16(self.port + 22, 0);
                if in16(self.port + 22) != 0 {
                    return None;
                }
            }
            let slots = max_slots.min(size / chain);
            let available = 16 * size;
            let used = (available + 6 + 2 * size).next_multiple_of(4096);
            let rings = Pages::allocate((used + 6 + 8 * size).div_ceil(4096))?;
            let data = Pages::allocate(slots.checked_mul(pages_per_slot)?)?;
            let address = rings.address();
            let buffers = data.address();
            // Device is installed for the entire boot. Keep both allocations
            // pinned even if an installer drops its software queue handle.
            mem::forget(rings);
            mem::forget(data);
            out32(self.port + 8, (address >> 12) as u32);
            Some(Queue {
                device: self,
                number,
                size,
                chain,
                address,
                buffers,
                stride,
                available,
                used,
                next_avail: 0,
                published_avail: 0,
                notified_avail: 0,
                next_used: 0,
                polling: false,
                affinity: Default::default(),
                owners: vec![SlotOwner::Free; slots],
            })
        })
    }
}

pub(crate) fn handle_irq(irq: Interrupt) {
    let entered = crate::timing::now();
    let block_entered = crate::block_trace::stamp();
    for device in devices_on(irq.vector) {
        let pending = match device.route {
            Route::Message(_) => true,
            Route::Pin(_) => {
                device.legacy_reads.fetch_add(1, Ordering::Relaxed);
                unsafe { in8(device.port + 19) != 0 }
            }
        };
        if pending {
            let generation = device
                .generation
                .fetch_add(1, Ordering::Release)
                .wrapping_add(1);
            if device.service.get_ref().is_some() {
                device.pending.store(true, Ordering::Release);
            }
            if matches!(device.kind, Kind::Ethernet) {
                crate::timing::mark("net.irq", generation, 0);
                crate::timing::at(entered, "net.irq.enter", generation, irq.vector.into());
            } else {
                crate::timing::at(entered, "block.irq.enter", generation, irq.vector.into());
                crate::block_trace::record(
                    block_entered,
                    device.port,
                    crate::block_trace::Event::Irq,
                    generation,
                    irq.vector.into(),
                );
                crate::timing::mark("block.irq", generation, irq.vector.into());
            }
        }
    }
}

/// Actual completion interrupts and legacy ISR port reads on all functions of this kind.
pub fn completion_counts(kind: Kind) -> (u64, u64) {
    IRQ_DEVICES
        .iter()
        .filter_map(InstallSlot::get)
        .filter(|device| device.kind == kind)
        .fold((0, 0), |(completed, reads), device| {
            (
                completed + device.generation(),
                reads + device.legacy_reads.load(Ordering::Relaxed),
            )
        })
}

/// Interrupt vectors routed to opened virtio devices. Shared lines may occur more than once.
pub fn completion_vectors() -> impl Iterator<Item = u8> {
    IRQ_DEVICES.iter().filter_map(InstallSlot::get).map(|d| d.route.vector())
}

fn devices_on(vector: u8) -> impl Iterator<Item = &'static Device> {
    IRQ_DEVICES
        .iter()
        .filter_map(InstallSlot::get)
        .filter(move |d| d.route.vector() == vector)
}

fn service_irq(irq: Interrupt) {
    for device in devices_on(irq.vector) {
        if device.pending.swap(false, Ordering::AcqRel) {
            device.service.get_ref().unwrap()();
        }
    }
}

pub struct Segment {
    pub offset: usize,
    pub len: usize,
    pub device_writes: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum SlotOwner {
    Free,
    Borrower,
    Device,
}

/// Exclusive ownership of the pinned DMA bytes for a single, inactive slot.
/// A detached buffer must be returned to its original queue before publication.
pub struct QueueBuffer {
    slot: usize,
    address: usize,
    size: usize,
}
impl QueueBuffer {
    pub fn bytes(&mut self) -> &mut [u8] {
        // Only detach can construct a token. The queue rejects buffer(), stage()
        // and detach() while the token owns the slot. The pages stay pinned.
        unsafe { core::slice::from_raw_parts_mut(self.address as *mut u8, self.size) }
    }
}

/// Ring publication happens under the queue lock. Send this routing change and
/// port notification after releasing it.
#[must_use]
pub struct QueueNotification {
    device: &'static Device,
    queue: u16,
    route: Option<u32>,
    kick: bool,
}
impl QueueNotification {
    pub fn send(self) -> bool {
        if let Some(cpu) = self.route {
            self.device.route_completion(cpu);
        }
        if self.kick {
            Doorbell {
                device: self.device,
                queue: self.queue,
            }
            .ring();
        }
        self.kick
    }
}

/// Notify a configured queue without changing its descriptors or indices.
#[derive(Clone, Copy)]
pub struct Doorbell {
    device: &'static Device,
    queue: u16,
}

impl Doorbell {
    pub fn ring(self) {
        unsafe { out16(self.device.port + 16, self.queue) };
    }
}

pub struct Queue {
    device: &'static Device,
    number: u16,
    size: usize,
    chain: usize,
    address: usize,
    buffers: usize,
    stride: usize,
    available: usize,
    used: usize,
    next_avail: u16,
    published_avail: u16,
    notified_avail: u16,
    next_used: u16,
    polling: bool,
    affinity: crate::virtio_ring::BlockAffinity,
    owners: Vec<SlotOwner>,
}
impl Queue {
    pub fn doorbell(&self) -> Doorbell {
        Doorbell {
            device: self.device,
            queue: self.number,
        }
    }

    pub fn has_completion(&self) -> bool {
        let used_index = (self.address + self.used + 2) as *const u16;
        unsafe { ptr::read_volatile(used_index) != self.next_used }
    }

    /// Batched consumers can poll the used ring without a PCI interrupt per
    /// request. After rearming, check has_completion() before sleeping.
    pub fn poll_completions(&mut self, polling: bool) {
        if self.polling == polling {
            return;
        }
        self.polling = polling;
        let ring = self.address + self.available;
        unsafe {
            if self.device.features & EVENT_IDX != 0 {
                ptr::write_volatile(
                    (ring + 4 + 2 * self.size) as *mut u16,
                    if polling {
                        self.next_used.wrapping_sub(1)
                    } else {
                        self.next_used
                    },
                );
            } else {
                ptr::write_volatile(ring as *mut u16, u16::from(polling));
            }
        }
        fence(Ordering::SeqCst);
    }
    pub fn slots(&self) -> usize {
        self.owners.len()
    }
    pub fn free(&self) -> Option<usize> {
        self.owners.iter().position(|s| *s == SlotOwner::Free)
    }
    pub fn detach(&mut self, slot: usize) -> QueueBuffer {
        assert!(self.owners[slot] == SlotOwner::Free);
        self.owners[slot] = SlotOwner::Borrower;
        QueueBuffer {
            slot,
            address: self.buffers + slot * self.stride,
            size: self.stride,
        }
    }

    pub fn reattach(&mut self, buffer: QueueBuffer) -> usize {
        let slot = buffer.slot;
        assert!(self.owners[slot] == SlotOwner::Borrower);
        assert_eq!(self.buffers + slot * self.stride, buffer.address);
        self.owners[slot] = SlotOwner::Free;
        slot
    }

    pub fn buffer(&mut self, slot: usize) -> &mut [u8] {
        assert!(self.owners[slot] == SlotOwner::Free);
        unsafe {
            core::slice::from_raw_parts_mut(
                (self.buffers + self.stride * slot) as *mut u8,
                self.stride,
            )
        }
    }

    /// Prepare a descriptor head for the next batch publication.
    pub fn stage(&mut self, slot: usize, segments: &[Segment]) {
        assert!(
            self.owners[slot] == SlotOwner::Free
                && !segments.is_empty()
                && segments.len() <= self.chain
        );
        let head = slot * self.chain;
        for (i, seg) in segments.iter().enumerate() {
            assert!(seg.offset <= self.stride && seg.len <= self.stride - seg.offset);
            let next = i + 1 < segments.len();
            let desc = self.address + 16 * (head + i);
            unsafe {
                ptr::write_volatile(
                    desc as *mut u64,
                    (self.buffers + self.stride * slot + seg.offset) as u64,
                );
                ptr::write_volatile((desc + 8) as *mut u32, seg.len as u32);
                ptr::write_volatile(
                    (desc + 12) as *mut u16,
                    u16::from(next) | u16::from(seg.device_writes) << 1,
                );
                ptr::write_volatile(
                    (desc + 14) as *mut u16,
                    if next { (head + i + 1) as u16 } else { 0 },
                );
            }
        }
        self.owners[slot] = SlotOwner::Device;
        let ring = self.address + self.available;
        unsafe {
            ptr::write_volatile(
                (ring + 4 + 2 * (usize::from(self.next_avail) % self.size)) as *mut u16,
                head as u16,
            );
            self.next_avail = self.next_avail.wrapping_add(1);
        }
    }

    fn publish(&mut self) -> Option<u32> {
        if self.published_avail == self.next_avail {
            return None;
        }
        // Ethernet queues share one MSI-X vector. A TX ring with completions
        // masked has no interrupt to steer; retargeting it would move RX too.
        let steer = self.device.kind != Kind::Ethernet || !self.polling;
        // A single block vector services the whole function. Its worker
        // signals each completed request's waiter, even on a different CPU.
        // Changing the masked table on every brief handoff serializes kicks
        // behind the previous submitter. Keep INTx and Ethernet unchanged.
        let cpu = (steer && self.published_avail == self.next_used)
            .then(crate::smp::current)
            .filter(|&cpu| {
                self.device.kind != Kind::Block
                    || !matches!(self.device.route, Route::Message(_))
                    || self.affinity.observe(cpu)
            });
        fence(Ordering::Release);
        unsafe {
            ptr::write_volatile(
                (self.address + self.available + 2) as *mut u16,
                self.next_avail,
            );
        }
        self.published_avail = self.next_avail;
        cpu
    }

    /// Publish a batch once, including EVENT_IDX's check across the entire index range.
    pub fn staged_notification(&mut self) -> Option<QueueNotification> {
        (self.published_avail != self.next_avail).then(|| self.prepare_notification())
    }

    pub fn prepare_notification(&mut self) -> QueueNotification {
        let route = self.publish();
        fence(Ordering::SeqCst);
        let kick = if self.device.features & EVENT_IDX != 0 {
            let event = (self.address + self.used + 4 + 8 * self.size) as *const u16;
            let old = mem::replace(&mut self.notified_avail, self.next_avail);
            crate::virtio_ring::crossed(unsafe { ptr::read_volatile(event) }, old, self.next_avail)
        } else {
            true
        };
        QueueNotification {
            device: self.device,
            queue: self.number,
            route,
            kick,
        }
    }

    pub fn completed(&mut self) -> Option<(usize, usize)> {
        let ring = self.address + self.used;
        unsafe {
            if ptr::read_volatile((ring + 2) as *const u16) == self.next_used {
                return None;
            }
            fence(Ordering::Acquire);
            let entry = ring + 4 + 8 * (usize::from(self.next_used) % self.size);
            let head = ptr::read_volatile(entry as *const u32) as usize;
            let slot = head / self.chain;
            assert!(
                head % self.chain == 0 && self.owners[slot] == SlotOwner::Device,
                "invalid used descriptor"
            );
            let len = ptr::read_volatile((entry + 4) as *const u32) as usize;
            self.next_used = self.next_used.wrapping_add(1);
            if !self.polling && self.device.features & EVENT_IDX != 0 {
                let event = (self.address + self.available + 4 + 2 * self.size) as *mut u16;
                // Re-arm for the next completion before the consumer checks used.idx again.
                ptr::write_volatile(event, self.next_used);
                fence(Ordering::SeqCst);
            }
            self.owners[slot] = SlotOwner::Free;
            Some((slot, len))
        }
    }
}
