use agent_assembly::Registry;
use agent_base::{
    sync::ThreadLock,
    virtio::{Device, EVENT_IDX, Kind, Queue, Segment},
};
use alloc::sync::Arc;
use iface_net::{NetworkDevice, NetworkError};
use iface_platform::Locked;

const HEADER: usize = 10;
const CAPACITY: usize = 1514;
const MAC: u32 = 1 << 5;

struct Rx {
    queue: Queue,
    pending: Option<(usize, usize)>,
}
struct Ethernet {
    device: &'static Device,
    mac: [u8; 6],
    tx: ThreadLock<Queue>,
    rx: ThreadLock<Rx>,
}

fn offer_rx(queue: &mut Queue, slot: usize) {
    queue.stage(
        slot,
        &[Segment {
            offset: 0,
            len: HEADER + CAPACITY,
            device_writes: true,
        }],
    );
}

pub(super) fn install(registry: &mut Registry) {
    let Some(device) = Device::open(Kind::Ethernet, MAC | EVENT_IDX) else {
        if let Some(nic) = agent_base::intel_net::open() {
            registry.provide::<Arc<dyn NetworkDevice>>(Arc::new(Intel(nic)));
        }
        return;
    };
    assert_ne!(device.features() & MAC, 0, "virtio MAC");
    // Leave enough posted buffers for concurrent TCP flows while the network
    // service is off CPU. The transport caps both rings at the device size.
    let mut rx = device.queue(0, 1, 256).expect("RX queue");
    let tx = device.queue(1, 1, 256).expect("TX queue");
    registry.provide(tx.doorbell());
    device.ready();
    for slot in 0..rx.slots() {
        offer_rx(&mut rx, slot)
    }
    rx.prepare_notification().send();
    let net = Arc::new(Ethernet {
        device,
        mac: core::array::from_fn(|i| device.config(i as u16)),
        tx: ThreadLock::new(tx),
        rx: ThreadLock::new(Rx {
            queue: rx,
            pending: None,
        }),
    });
    registry.provide::<Arc<dyn NetworkDevice>>(net);
}

impl Ethernet {
    fn flush_tx(&self) {
        if let Some(notification) = self.tx.with(Queue::staged_notification) {
            notification.send();
        }
    }
    fn flush_rx(&self) {
        if let Some(notification) = self.rx.with(|rx| rx.queue.staged_notification()) {
            notification.send();
        }
    }
}

impl NetworkDevice for Ethernet {
    fn generation(&self) -> u64 {
        self.device.generation()
    }
    fn mac_address(&self) -> [u8; 6] {
        self.mac
    }
    fn mtu(&self) -> usize {
        1500
    }
    fn tx_queue_capacity(&self) -> Option<usize> {
        Some(self.tx.with(|queue| queue.slots()))
    }
    fn transmit(&self, frame: &[u8]) -> Result<(), NetworkError> {
        self.transmit_deferred(frame)?;
        self.flush_tx();
        Ok(())
    }
    fn receive(&self, dst: &mut [u8]) -> Result<Option<usize>, NetworkError> {
        let result = self.receive_deferred(dst);
        self.flush_rx();
        result
    }
    fn flush_notifications(&self) {
        self.flush_tx();
        self.flush_rx();
    }
    fn transmit_deferred(&self, frame: &[u8]) -> Result<(), NetworkError> {
        if frame.len() > CAPACITY {
            return Err(NetworkError::Oversize);
        }
        self.tx.with(|q| {
            // A transmit completion can make a blocked sender runnable only
            // when all slots are in use. Receive interrupts stay armed.
            q.poll_completions(true);
            // Each frame needs one slot. A used entry names the released DMA
            // buffer. Other completions stay in the used ring.
            let slot = match q.completed().map(|(slot, _)| slot).or_else(|| q.free()) {
                Some(slot) => slot,
                None => {
                    // Rearm before the final check. A completion racing the
                    // rearm either frees this slot or raises an interrupt.
                    q.poll_completions(false);
                    let (slot, _) = q.completed().ok_or(NetworkError::Busy)?;
                    q.poll_completions(true);
                    slot
                }
            };
            let data = q.buffer(slot);
            data[..HEADER].fill(0);
            data[HEADER..HEADER + frame.len()].copy_from_slice(frame);
            q.stage(
                slot,
                &[Segment {
                    offset: 0,
                    len: HEADER + frame.len(),
                    device_writes: false,
                }],
            );
            Ok(())
        })
    }
    fn receive_deferred(&self, dst: &mut [u8]) -> Result<Option<usize>, NetworkError> {
        self.rx.with(|rx| {
            let Some((slot, len)) = rx.pending.take().or_else(|| rx.queue.completed()) else {
                return Ok(None);
            };
            let result = if !(HEADER..=HEADER + CAPACITY).contains(&len) {
                Err(NetworkError::Io)
            } else {
                let size = len - HEADER;
                if dst.len() < size {
                    rx.pending = Some((slot, len));
                    return Err(NetworkError::BufferTooSmall);
                }
                dst[..size].copy_from_slice(&rx.queue.buffer(slot)[HEADER..len]);
                Ok(Some(size))
            };
            offer_rx(&mut rx.queue, slot);
            result
        })
    }
}

struct Intel(&'static agent_base::intel_net::IntelNic);
impl NetworkDevice for Intel {
    fn generation(&self) -> u64 {
        self.0.generation()
    }
    fn mtu(&self) -> usize {
        1500
    }
    fn mac_address(&self) -> [u8; 6] {
        self.0.mac
    }
    fn tx_queue_capacity(&self) -> Option<usize> {
        Some(self.0.capacity())
    }
    fn transmit(&self, frame: &[u8]) -> Result<(), NetworkError> {
        self.0.transmit(frame)
    }
    fn receive(&self, frame: &mut [u8]) -> Result<Option<usize>, NetworkError> {
        self.0.receive(frame)
    }
}
