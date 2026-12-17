//! Per-connection ordering, backpressure and wire-byte accounting.
use super::ProjectionWritten;
use crate::records::WirePosition;
use iface_display::gateway::Update;
use alloc::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};
use iface_display::ProjectionKind;
use iface_http::{Error, SocketMessage, WebSocket};
use iface_object::{ObjectId, ObjectVersion};

pub(super) const MAX_QUEUED_BYTES: usize = 1024 * 1024;

enum Kind {
    Original(ObjectId),
    Projection {
        message: ObjectId,
        output: ObjectVersion,
        live: bool,
        reply: bool,
    },
    Other,
}

pub(super) struct Frame {
    position: Option<WirePosition>,
    data: SocketMessage,
    kind: Kind,
    bytes: usize,
}

impl Frame {
    pub(super) fn new(
        update: &Update,
        trace_live: bool,
        position: Option<WirePosition>,
    ) -> Result<Arc<Self>, Error> {
        let kind = match update {
            Update::Original { message, .. } => Kind::Original(message.clone()),
            Update::Projection {
                message,
                output,
                kind,
                ..
            } => Kind::Projection {
                message: message.clone(),
                output: output.clone(),
                live: trace_live,
                reply: *kind == ProjectionKind::Reply,
            },
            _ => Kind::Other,
        };
        let data = update.socket_message().map_err(|_| Error::Protocol)?;
        let payload = match &data {
            SocketMessage::Text(text) => text.len(),
            SocketMessage::Binary(bin) => bin.len(),
            SocketMessage::Close { code, reason } => 2 * usize::from(code.is_some()) + reason.len(),
        };
        // Server frames are unmasked.
        let header = match payload {
            0..=125 => 2,
            126..=65535 => 4,
            _ => 10,
        };
        Ok(Arc::new(Self {
            position,
            data,
            kind,
            bytes: payload + header,
        }))
    }

    fn projection(&self) -> Option<(&ObjectId, &ObjectVersion)> {
        match &self.kind {
            Kind::Projection {
                message, output, ..
            } => Some((message, output)),
            _ => None,
        }
    }
}

#[derive(Default)]
struct MessageDelivery {
    reply_written: bool,
    unindexed: bool,
    pending: usize,
    original_queued: bool,
    versions: BTreeMap<ObjectId, u64>,
    early: VecDeque<Arc<Frame>>,
}

/// Adjacent rows collapse to one range even when interleaved messages finish
/// out of order. Gaps correspond to publications still in flight.
#[derive(Default)]
struct Covered(BTreeMap<u64, u64>);

impl Covered {
    fn contains(&self, row: u64) -> bool {
        self.0
            .range(..=row)
            .next_back()
            .is_some_and(|(_, end)| *end >= row)
    }
    fn insert(&mut self, row: u64) -> bool {
        let mut start = row;
        if let Some((&first, &last)) = self.0.range(..=row).next_back() {
            if last >= row {
                return false;
            }
            if last + 1 == row {
                start = first;
            }
        }
        let end = row
            .checked_add(1)
            .and_then(|next| self.0.remove(&next))
            .unwrap_or(row);
        self.0.insert(start, end);
        true
    }
}

#[derive(Default)]
pub(super) struct Delivery {
    covered: Covered,
    outgoing: VecDeque<Arc<Frame>>,
    after_replay: VecDeque<Arc<Frame>>,
    messages: BTreeMap<ObjectId, MessageDelivery>,
    bytes: usize,
    // A Busy write may already have sent part of this exact frame.
    started: bool,
}

impl Delivery {
    pub(super) fn idle(&self) -> bool {
        self.outgoing.is_empty()
    }

    #[cfg(test)]
    pub(super) fn tracking(&self) -> (usize, usize) {
        (self.messages.len(), self.covered.0.len())
    }

    #[cfg(test)]
    pub(super) fn queued_bytes(&self) -> usize {
        self.bytes
    }

    pub(super) fn defer(&mut self, frame: Arc<Frame>) -> Result<(), Error> {
        enqueue(&mut self.after_replay, &mut self.bytes, frame, true, false)
    }

    pub(super) fn finish_replay(&mut self) -> Result<(), Error> {
        while let Some(frame) = self.after_replay.pop_front() {
            self.bytes -= frame.bytes;
            self.queue(frame)?;
        }
        Ok(())
    }

    pub(super) fn queue(&mut self, frame: Arc<Frame>) -> Result<(), Error> {
        let original_known = frame
            .position
            .as_ref()
            .is_some_and(|p| self.covered.contains(p.original));
        if let Some(p) = &frame.position
            && let Some(row) = p.row
        {
            if !self.covered.insert(row) {
                return Ok(());
            }
            let obsolete = p.obsolete(|r| self.covered.contains(r));
            if !obsolete {
                p.cover_older(|r| self.covered.insert(r));
            }
            // A producer can leave holes by publishing a row without a live
            // notification. Bound sparse receipts like pending frames. A new
            // connection replays the canonical rows in order.
            if self.covered.0.len() > MAX_QUEUED_BYTES / core::mem::size_of::<(u64, u64)>() {
                return Err(Error::Closed);
            }
            if obsolete {
                return Ok(());
            }
        }
        let unindexed = frame.position.as_ref().and_then(|p| p.row).is_none();
        match &frame.kind {
            Kind::Original(message) => {
                let delivery = self.messages.entry(message.clone()).or_default();
                delivery.unindexed |= unindexed;
                if !delivery.original_queued {
                    enqueue(
                        &mut self.outgoing,
                        &mut self.bytes,
                        frame,
                        false,
                        self.started,
                    )?;
                    delivery.original_queued = true;
                    delivery.pending += 1;
                    self.outgoing.append(&mut delivery.early); // already charged
                }
            }
            Kind::Projection {
                message, output, ..
            } => {
                let delivery =
                    self.messages
                        .entry(message.clone())
                        .or_insert_with(|| MessageDelivery {
                            original_queued: original_known,
                            reply_written: original_known,
                            ..MessageDelivery::default()
                        });
                delivery.unindexed |= unindexed;
                let previous = delivery.versions.get(&output.id);
                if previous.is_some_and(|version| *version >= output.version) {
                    return Ok(());
                }
                let replace = previous.is_some();
                delivery.versions.insert(output.id.clone(), output.version);
                let (queue, started) = if delivery.original_queued {
                    (&mut self.outgoing, self.started)
                } else {
                    (&mut delivery.early, false)
                };
                let before = queue.len();
                enqueue(queue, &mut self.bytes, frame, replace, started)?;
                delivery.pending += queue.len() - before;
            }
            Kind::Other => enqueue(
                &mut self.outgoing,
                &mut self.bytes,
                frame,
                false,
                self.started,
            )?,
        }
        Ok(())
    }

    pub(super) fn write(
        &mut self,
        connection: u64,
        socket: &mut dyn WebSocket,
        trace: Option<&ProjectionWritten>,
    ) -> Result<(), Error> {
        while let Some(frame) = self.outgoing.front() {
            let first = !self.started;
            self.started = true;
            let sent = socket.send(&frame.data);
            // Local acceptance is distinct from browser receipt. Record only
            // the first stall, then completion or failure, never frame data.
            if agent_base::timing::active()
                && let Kind::Projection { message, reply: true, .. } = &frame.kind
                && (first || sent != Err(Error::Busy))
            {
                let stage = match sent {
                    Ok(()) => "gateway.reply_written",
                    Err(Error::Busy) => "gateway.reply_blocked",
                    Err(_) => "gateway.reply_error",
                };
                agent_base::timing::mark(stage, message.random as u64, connection);
            }
            sent?;
            self.started = false;
            self.bytes -= frame.bytes;
            agent_base::timing::mark("gateway.network", 0, 0);
            if let (Some(written), Kind::Projection { output, live, .. }) = (trace, &frame.kind) {
                written(connection, output, *live);
            }
            let written = match &frame.kind {
                Kind::Original(id) => Some((id, false)),
                Kind::Projection { message, reply, .. } => Some((message, *reply)),
                Kind::Other => None,
            };
            if let Some((id, reply)) = written {
                let delivery = self.messages.get_mut(id).expect("queued message");
                delivery.pending -= 1;
                delivery.reply_written |= reply;
                // Indexed originals and output revisions remain represented by covered
                // ranges even if this message never receives a terminal reply.
                if delivery.pending == 0 && (!delivery.unindexed || delivery.reply_written) {
                    self.messages.remove(id);
                }
            }
            self.outgoing.pop_front();
        }
        Ok(())
    }
}

// Remove an obsolete unsent projection and append its replacement in arrival
// order. The front of the write queue stays pinned across partial sends.
fn enqueue(
    queue: &mut VecDeque<Arc<Frame>>,
    bytes: &mut usize,
    frame: Arc<Frame>,
    replace: bool,
    started: bool,
) -> Result<(), Error> {
    if replace
        && let Some((message, output)) = frame.projection()
        && let Some((index, old_version)) = queue
            .iter()
            .enumerate()
            .skip(usize::from(started))
            .find_map(|(i, queued)| {
                let (owner, old) = queued.projection()?;
                (owner == message && old.id == output.id).then_some((i, old.version))
            })
    {
        if old_version >= output.version {
            return Ok(());
        }
        *bytes -= queue.remove(index).unwrap().bytes;
    }
    if frame.bytes > MAX_QUEUED_BYTES - *bytes {
        return Err(Error::Closed);
    }
    *bytes += frame.bytes;
    queue.push_back(frame);
    Ok(())
}

#[cfg(feature = "observations")]
impl super::Gateway {
    pub(super) fn delivery_usage(&self) -> impl Iterator<Item = super::DeliveryUsage> + '_ {
        let peers = self.peers.values().filter(|p| matches!(p, super::Peer::Connected(_))).count();
        let responding = self.peers.len() - peers;
        self.peers.values().filter_map(move |p| {
            let super::Peer::Connected(peer) = p else { return None };
            let queue = &peer.delivery;
            Some(super::DeliveryUsage {
                peers, connection: peer.connection, messages: queue.messages.len(),
                versions: queue.messages.values().map(|row| row.versions.len()).sum(),
                ranges: queue.covered.0.len(),
                queued: queue.messages.values().map(|row| row.early.len()).sum::<usize>()
                    + queue.outgoing.len() + queue.after_replay.len(),
                bytes: queue.bytes, pending: peer.pending.len() + responding,
                replays: usize::from(peer.replay.is_some()),
            })
        })
    }
}
