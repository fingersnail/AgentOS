use crate::block_requests::{self, CHUNK, DEPTH, Flights, Request, SECTOR, Span, Writers};
use agent_assembly::Registry;
use agent_base::{
    apic::LocalCpu,
    block_trace::{self, Event},
    sync::ServiceQueue,
    timing,
    virtio::{
        BLK_CONFIG_WCE, Device, EVENT_IDX, Kind, Queue, QueueBuffer, QueueNotification, Segment,
    },
};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::num::NonZeroUsize;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use iface_block::{BlockDevice, BlockError, BlockRead, BlockWrite, ScratchDisk, ToolVolume};
use iface_measure::{BlockDeviceCounter, BlockIoCounter, BlockIoMeter, MAX_BLOCK_DEVICES};
use iface_platform::{BootConfig, Clock};
#[cfg(feature = "diagnostics")]
use iface_measure::{BlockQueueEvent, BlockQueueObserver};
#[cfg(feature = "diagnostics")]
static QUEUE_OBSERVER: agent_base::sync::InstallSlot<BlockQueueObserver> =
    agent_base::sync::InstallSlot::new();

const STATUS: usize = 16 + CHUNK;
const STALL_CHECK_MS: u32 = 30_000;
const STALL_CHECK_NS: u64 = STALL_CHECK_MS as u64 * 1_000_000;
const READ_ONLY: u32 = 1 << 5;

enum CopyWork<'a> {
    Prepare(Request<'a>, QueueBuffer),
    Readback(Span, QueueBuffer),
}
enum Step {
    Copy,
    SlowWait(u64),
    Complete(Result<(), BlockError>),
}

static COUNTERS: [BlockDeviceCounter; MAX_BLOCK_DEVICES + 1] =
    [const { BlockDeviceCounter::new() }; MAX_BLOCK_DEVICES + 1];

struct Disk {
    #[cfg(feature = "diagnostics")]
    index: usize,
    counters: &'static BlockDeviceCounter,
    device: &'static Device,
    queue: ServiceQueue<(Queue, Flights, Writers)>,
    count: u64,
    failed: AtomicBool,
    slow_waits: AtomicU64,
    wait: Wait,
    kick_each: bool,
    handoff: bool,
}
#[derive(Clone, Copy, PartialEq)]
enum Wait {
    Poll,
    Irq,
    Adaptive,
}
pub(super) fn install(registry: &mut Registry) {
    #[cfg(feature = "diagnostics")]
    if let Some(observer) = registry.get::<BlockQueueObserver>() {
        assert!(QUEUE_OBSERVER.install(*observer));
    }
    let config = registry.require::<Arc<dyn BootConfig>>();
    let wait = match config.get("BLOCK_WAIT").unwrap_or("adaptive") {
        "poll" => Wait::Poll,
        "irq" => Wait::Irq,
        "adaptive" => Wait::Adaptive,
        _ => panic!("invalid BLOCK_WAIT"),
    };
    let kick_each = match config.get("BLOCK_KICK").unwrap_or("batch") {
        "batch" => false,
        "each" => true,
        _ => panic!("invalid BLOCK_KICK"),
    };
    let handoff = config.get("BLOCK_HANDOFF") != Some("0");
    let disks = core::array::from_fn(|i| open_disk(i, wait, kick_each, handoff));
    registry.provide(BlockIoMeter::new(
        disks
            .each_ref()
            .map(|slot| slot.as_ref().map(|disk| disk.counters)),
    ));
    let [volume, scratch] = disks;
    if let Some(volume) = volume {
        registry.provide::<Arc<dyn BlockDevice>>(volume);
    }
    if let Some(tools) = open_disk(2, wait, kick_each, handoff) {
        assert!(
            tools.device.features() & READ_ONLY != 0,
            "tool volume requires a read-only device"
        );
        let volume = crate::read_ahead::ReadAhead::new(tools);
        registry.provide(ToolVolume(Arc::new(volume)));
    }
    if let Some(scratch) = scratch {
        registry.provide(ScratchDisk(scratch));
    }
}

fn open_disk(index: usize, wait: Wait, kick_each: bool, handoff: bool) -> Option<Arc<Disk>> {
    // On the legacy PCI transport, CONFIG_WCE preserves the device's chosen
    // cache mode at DRIVER_OK. Swap and scratch only require completed writes
    // to be readable. Leave the configured writeback field untouched.
    let device = Device::open_index(Kind::Block, index, READ_ONLY | BLK_CONFIG_WCE | EVENT_IDX)?;
    let count = u64::from_le_bytes(core::array::from_fn(|i| device.config(i as u16)));
    let queue = device
        .queue_with_buffers(0, 3, DEPTH, (STATUS + 1).div_ceil(4096))
        .expect("block request queue");
    device.ready();
    let disk = Arc::new(Disk {
        #[cfg(feature = "diagnostics")]
        index,
        counters: &COUNTERS[index],
        device,
        queue: ServiceQueue::new({
            let flights = Flights::new(queue.slots());
            (queue, flights, Writers::default())
        }),
        count,
        failed: AtomicBool::new(false),
        slow_waits: AtomicU64::new(0),
        wait,
        kick_each,
        handoff,
    });
    if wait != Wait::Poll {
        let completion = disk.clone();
        device.on_completion(Box::new(move || completion.queue.service()));
    }
    Some(disk)
}

impl Disk {
    #[cfg(feature = "diagnostics")]
    fn observe(&self, event: BlockQueueEvent) {
        if let Some(observer) = QUEUE_OBSERVER.get_ref() {
            (observer.0)(self.index, event);
        }
    }

    fn io(&self, op: u32) -> &BlockIoCounter {
        if op == 0 {
            &self.counters.reads
        } else {
            &self.counters.writes
        }
    }

    fn bounds(&self, first: u64, len: usize) -> Result<(), BlockError> {
        if len % SECTOR != 0 {
            return Err(BlockError::Alignment);
        }
        if first
            .checked_add((len / SECTOR) as u64)
            .is_none_or(|end| end > self.count)
        {
            return Err(BlockError::Bounds);
        }
        Ok(())
    }
    fn transfer<'a>(
        &self,
        op: u32,
        depth: usize,
        requests: impl Iterator<Item = Request<'a>> + Send,
        writes: Option<&[BlockWrite<'_>]>,
        mut read: impl FnMut(Span, &[u8]) + Send,
    ) -> Result<(), BlockError> {
        let mut requests = requests.peekable();
        let mut owned = 0u32;
        let mut failed = false;
        let mut ticket = None;
        let mut polls = 0u8;
        let mut deadline = 0;
        let mut next_status_check = 0;
        let mut writer = None;
        let mut admitted = writes.is_none();
        let device = self.device.trace_id();
        let id = block_trace::begin(device, op);
        let mut yielded_ns = 0;
        let mut irq_wait_ns = 0;
        let mut work: [Option<CopyWork<'a>>; DEPTH] = core::array::from_fn(|_| None);
        let can_park = self.wait != Wait::Poll && !agent_base::carriers::on_interrupt_worker();
        let result = loop {
            let ready = agent_base::carriers::Event::new();
            let mut counted_wait = false;
            let action = self.queue.run_with_wake(
                |(q, flights, order)| {
                    if self.failed.load(Ordering::Acquire) {
                        if let Some(id) = writer.take() {
                            order.finish(id);
                        }
                        return Some(Step::Complete(Err(BlockError::Io)));
                    }
                    if !admitted {
                        let id = *writer.get_or_insert_with(|| order.register(writes.unwrap()));
                        admitted = order.ready(id);
                        if !admitted {
                            return None;
                        }
                    }
                    let mut copy = false;
                    let progressed = (|| {
                        while let Some((slot, written)) = q.completed() {
                            block_trace::record(
                                block_trace::stamp(),
                                device,
                                Event::Used,
                                slot as u64,
                                self.device.generation(),
                            );
                            let flight = flights.complete(slot, written, q.buffer(slot)[STATUS]);
                            let bytes = if flight.success { flight.span.size } else { 0 };
                            self.io(flight.op).completed(bytes);
                            timing::mark("blk.used", flight.op.into(), flight.span.first);
                            #[cfg(feature = "diagnostics")]
                            self.observe(BlockQueueEvent::Complete { operation: flight.op, slot });
                        }
                        let mut ready = flights.done & owned;
                        let mut progress = ready != 0;
                        while ready != 0 {
                            let slot = ready.trailing_zeros() as usize;
                            ready &= ready - 1;
                            owned &= !(1 << slot);
                            let flight = flights.finished(slot);
                            if !flight.success {
                                failed = true;
                            } else if op == 0 {
                                work[slot] = Some(CopyWork::Readback(flight.span, q.detach(slot)));
                                copy = true;
                                continue;
                            }
                            flights.release(slot);
                        }
                        if failed || requests.peek().is_none() {
                            // A request error can arrive while this call holds a FIFO ticket.
                            // Pass that ticket before returning, even if no more work is issued.
                            if ticket.is_some() && flights.turn(&mut ticket) {
                                flights.advance(&mut ticket);
                            }
                            return progress;
                        }
                        if op == 1 && flights.conflicts(owned, requests.peek().unwrap().span) {
                            return progress;
                        }
                        if owned.count_ones() as usize >= depth || !flights.turn(&mut ticket) {
                            return progress;
                        }
                        let mut added = 0u32;
                        while let Some(next) = requests.peek()
                            && (owned.count_ones() as usize) < depth
                            && let Some(slot) = flights.available()
                        {
                            if op == 1 && flights.conflicts(owned, next.span) {
                                break;
                            }
                            let request = requests.next().unwrap();
                            if added == 0 {
                                timing::mark("blk.prepare", op.into(), request.span.first);
                            }
                            flights.offer(slot, op, request.span);
                            work[slot] = Some(CopyWork::Prepare(request, q.detach(slot)));
                            copy = true;
                            owned |= 1 << slot;
                            added |= 1 << slot;
                            progress = true;
                        }
                        flights.advance(&mut ticket);
                        progress
                    })();
                    let in_flight = flights.in_flight();
                    if in_flight <= 1 {
                        q.poll_completions(false);
                    }
                    if copy {
                        return Some(Step::Copy);
                    }
                    if owned == 0 && ticket.is_none() && (failed || requests.peek().is_none()) {
                        if let Some(id) = writer.take() {
                            order.finish(id);
                        }
                        return Some(Step::Complete(if failed {
                            Err(BlockError::Io)
                        } else {
                            Ok(())
                        }));
                    }
                    if progressed && owned != 0 {
                        deadline = LocalCpu.now_ns() + STALL_CHECK_NS;
                    } else if !progressed {
                        polls = polls.wrapping_add(1);
                        if owned != 0
                            && (polls == 0 || self.wait != Wait::Poll)
                            && let now = LocalCpu.now_ns()
                            && now >= deadline
                            && now >= next_status_check
                        {
                            let pending = q.has_completion();
                            if !self.device.driver_ready() {
                                // The device may still own descriptors. Keep the DMA pages pinned.
                                self.failed.store(true, Ordering::Release);
                                if let Some(id) = writer.take() {
                                    order.finish(id);
                                }
                                return Some(Step::Complete(Err(BlockError::Io)));
                            }
                            if !pending {
                                // Keep the flight and the overlapping writer's place until DMA completes.
                                next_status_check = now.saturating_add(STALL_CHECK_NS);
                                return Some(Step::SlowWait(now - deadline + STALL_CHECK_NS));
                            }
                        }
                    }
                    None
                },
                || can_park.then(|| ready.generation()),
                |(q, flights, _)| {
                    !q.has_completion()
                        && match self.wait {
                            Wait::Poll => false,
                            Wait::Irq => flights.in_flight() != 0,
                            Wait::Adaptive => {
                                flights.in_flight() == 1 || self.handoff && flights.in_flight() > 1
                            }
                        }
                },
                |generation, sleep| {
                    // Count the first wait for progress in this registration,
                    // including polling and admission behind an older writer.
                    if !counted_wait {
                        self.io(op).waited();
                        counted_wait = true;
                    }
                    let start = block_trace::stamp();
                    if !sleep
                        && self.handoff
                        && self.wait != Wait::Poll
                        && agent_base::carriers::yield_to_ready()
                    {
                        if start != 0 {
                            yielded_ns += block_trace::stamp() - start;
                        }
                        return;
                    }
                    if let Some(seen) = generation
                        && sleep
                    {
                        let waited = ready.wait_for_ms(seen, STALL_CHECK_MS);
                        if waited && start != 0 {
                            irq_wait_ns += block_trace::stamp() - start;
                        }
                    } else {
                        core::hint::spin_loop();
                    }
                },
                || {
                    let waiters = ready.signal_waiters();
                    timing::mark(agent_base::timing::tracepoint::block::COMPLETION_WAKES, waiters.into(), id);
                },
            );
            match action {
                Step::Copy => {
                    self.copy_batch(op, id, &mut work, &mut read);
                    // This owner can be descheduled during DMA preparation. Start the
                    // device timeout after publishing and notifying, or collecting a read.
                    deadline = LocalCpu.now_ns() + STALL_CHECK_NS;
                }
                Step::SlowWait(elapsed_ns) => self.report_stall(elapsed_ns),
                Step::Complete(result) => break result,
            }
        };
        if id != 0 {
            let end = block_trace::stamp();
            block_trace::record(end, device, Event::Resume, id, u64::from(result.is_err()));
            block_trace::record(end, device, Event::Yield, id, yielded_ns);
            block_trace::record(end, device, Event::IrqWait, id, irq_wait_ns);
        }
        result
    }

    #[cold]
    fn report_stall(&self, elapsed_ns: u64) {
        let count = self.slow_waits.fetch_add(1, Ordering::Relaxed) + 1;
        agent_base::machine::print(format_args!("block slow wait: count={count} elapsed_ns={elapsed_ns}\n"));
    }

    fn copy_batch(
        &self,
        op: u32,
        id: u64,
        work: &mut [Option<CopyWork<'_>>; DEPTH],
        read: &mut impl FnMut(Span, &[u8]),
    ) {
        for item in work.iter_mut().flatten() {
            match item {
                CopyWork::Prepare(request, buffer) => {
                    let data = buffer.bytes();
                    data[CHUNK..CHUNK + 4].copy_from_slice(&op.to_le_bytes());
                    data[CHUNK + 4..CHUNK + 8].fill(0);
                    data[CHUNK + 8..CHUNK + 16].copy_from_slice(&request.span.first.to_le_bytes());
                    if op == 1 {
                        data[..request.span.size].copy_from_slice(request.bytes);
                    }
                    data[STATUS] = 0xff;
                }
                CopyWork::Readback(span, buffer) => read(*span, &buffer.bytes()[..span.size]),
            }
        }
        let mut notifications: [Option<(QueueNotification, u32)>; DEPTH] =
            core::array::from_fn(|_| None);
        let depth = self.queue.with_state(|(q, flights, _)| {
            let mut added = 0u32;
            let mut count = 0;
            let mut payload_bytes = 0;
            for item in work.iter_mut().filter_map(Option::take) {
                match item {
                    CopyWork::Readback(_, buffer) => {
                        flights.release(q.reattach(buffer));
                    }
                    CopyWork::Prepare(request, buffer) => {
                        let slot = q.reattach(buffer);
                        if self.failed.load(Ordering::Acquire) {
                            continue;
                        }
                        self.stage(q, slot, op, request.span.size, id);
                        added |= 1 << slot;
                        payload_bytes += request.span.size;
                        if self.kick_each {
                            notifications[count] = Some((q.prepare_notification(), 1 << slot));
                            count += 1;
                        }
                    }
                }
            }
            let depth = flights.in_flight();
            self.set_polling(q, depth);
            if added != 0 {
                if !self.kick_each {
                    notifications[0] = Some((q.prepare_notification(), added));
                }
                // The avail index is published under this lock, including when
                // EVENT_IDX suppresses the doorbell. Each chain carries one request.
                self.io(op).submitted(added.count_ones(), payload_bytes);
            }
            depth
        });
        for (notification, slots) in notifications.into_iter().flatten() {
            self.kick(notification, op, depth, slots);
        }
    }

    fn set_polling(&self, q: &mut Queue, depth: usize) {
        q.poll_completions(
            (self.wait == Wait::Poll || !self.handoff && self.wait == Wait::Adaptive) && depth > 1,
        );
    }

    fn stage(&self, q: &mut Queue, slot: usize, op: u32, size: usize, id: u64) {
        let head = Segment {
            offset: CHUNK,
            len: 16,
            device_writes: false,
        };
        let data = Segment {
            offset: 0,
            len: size,
            device_writes: op == 0,
        };
        let status = Segment {
            offset: STATUS,
            len: 1,
            device_writes: true,
        };
        q.stage(slot, &[head, data, status]);
        block_trace::record(
            block_trace::stamp(),
            self.device.trace_id(),
            Event::Stage,
            id,
            slot as u64,
        );
        #[cfg(feature = "diagnostics")]
        self.observe(BlockQueueEvent::Stage { operation: op, slot });
    }

    fn kick(&self, notification: QueueNotification, op: u32, depth: usize, slots: u32) {
        #[cfg(feature = "diagnostics")]
        self.observe(BlockQueueEvent::Notify { depth });
        timing::mark("blk.notify", op.into(), depth as u64);
        let before = block_trace::stamp();
        let kicked = notification.send();
        block_trace::record(
            before,
            self.device.trace_id(),
            Event::Notify,
            slots.into(),
            kicked.into(),
        );
        timing::mark("blk.notified", op.into(), depth as u64);
    }
}

impl BlockDevice for Disk {
    fn block_size(&self) -> usize {
        SECTOR
    }
    fn block_count(&self) -> u64 {
        self.count
    }
    fn read_blocks(&self, first: u64, dst: &mut [u8]) -> Result<(), BlockError> {
        let _sample = agent_base::profile::enter(agent_base::profile::Service::Read);
        self.bounds(first, dst.len())?;
        self.transfer(
            0,
            DEPTH,
            block_requests::reads(0, first, dst.len()),
            None,
            |span, bytes| dst[span.offset..span.offset + span.size].copy_from_slice(bytes),
        )
    }
    fn read_batch(
        &self,
        reads: &mut [BlockRead<'_>],
        depth: NonZeroUsize,
    ) -> Result<(), BlockError> {
        let _sample = agent_base::profile::enter(agent_base::profile::Service::Read);
        for read in &*reads {
            self.bounds(read.first, read.bytes.len())?;
        }
        let parts: Vec<_> = reads.iter().map(|r| (r.first, r.bytes.len())).collect();
        let requests = parts
            .into_iter()
            .enumerate()
            .flat_map(|(part, (first, len))| block_requests::reads(part, first, len));
        self.transfer(0, depth.get(), requests, None, |span, bytes| {
            reads[span.part].bytes[span.offset..span.offset + span.size].copy_from_slice(bytes);
        })
    }
    fn write_blocks(&self, first: u64, src: &[u8]) -> Result<(), BlockError> {
        self.write_batch(&[BlockWrite { first, bytes: src }])
    }
    fn write_batch(&self, writes: &[BlockWrite<'_>]) -> Result<(), BlockError> {
        if writes.is_empty() {
            return Ok(());
        }
        for write in writes {
            self.bounds(write.first, write.bytes.len())?;
        }
        if self.device.features() & READ_ONLY != 0 {
            return Err(BlockError::ReadOnly);
        }
        let _sample = agent_base::profile::enter(agent_base::profile::Service::Write);
        self.transfer(
            1,
            DEPTH,
            block_requests::writes(writes),
            Some(writes),
            |_, _| {},
        )
    }
}
