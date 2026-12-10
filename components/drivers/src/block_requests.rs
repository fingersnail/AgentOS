use alloc::vec::Vec;
use core::ops::Range;
use iface_block::BlockWrite;

pub(crate) const SECTOR: usize = 512;
pub(crate) const CHUNK: usize = 64 * 1024;
pub(crate) const DEPTH: usize = 32;

#[derive(Clone, Copy)]
pub(crate) struct Span {
    pub first: u64,
    pub size: usize,
    pub offset: usize,
    pub part: usize,
}

impl Span {
    fn overlaps(self, other: Self) -> bool {
        let end = |s: Self| s.first + (s.size / SECTOR) as u64;
        self.first < end(other) && other.first < end(self)
    }
}

pub(crate) struct Request<'a> {
    pub span: Span,
    pub bytes: &'a [u8],
}

pub(crate) fn reads(
    part: usize,
    first: u64,
    length: usize,
) -> impl Iterator<Item = Request<'static>> {
    (0..length).step_by(CHUNK).map(move |offset| Request {
        span: Span {
            first: first + (offset / SECTOR) as u64,
            size: (length - offset).min(CHUNK),
            offset,
            part,
        },
        bytes: &[],
    })
}
pub(crate) fn writes<'a>(parts: &'a [BlockWrite<'a>]) -> impl Iterator<Item = Request<'a>> {
    parts.iter().flat_map(|part| {
        part.bytes
            .chunks(CHUNK)
            .enumerate()
            .map(move |(i, bytes)| Request {
                span: Span {
                    first: part.first + (i * (CHUNK / SECTOR)) as u64,
                    size: bytes.len(),
                    offset: 0,
                    part: 0,
                },
                bytes,
            })
    })
}
#[derive(Clone, Copy)]
pub(crate) struct Flight {
    pub op: u32,
    pub span: Span,
    pub success: bool,
}

/// A used read slot still belongs to its caller until it copies the DMA buffer.
pub(crate) struct Flights {
    free: u32,
    pub done: u32,
    entries: [Option<Flight>; DEPTH],
    capacity: usize,
    next: u64,
    serving: u64,
}

impl Flights {
    pub fn new(capacity: usize) -> Self {
        assert!((1..=DEPTH).contains(&capacity));
        Self {
            free: u32::MAX >> (DEPTH - capacity),
            done: 0,
            entries: [None; DEPTH],
            capacity,
            next: 0,
            serving: 0,
        }
    }
    pub fn turn(&mut self, ticket: &mut Option<u64>) -> bool {
        let id = ticket.get_or_insert_with(|| {
            let id = self.next;
            self.next = self.next.wrapping_add(1);
            id
        });
        *id == self.serving && self.free != 0
    }
    pub fn advance(&mut self, ticket: &mut Option<u64>) {
        assert_eq!(ticket.take(), Some(self.serving));
        self.serving = self.serving.wrapping_add(1);
    }
    pub fn available(&self) -> Option<usize> {
        (self.free != 0).then(|| self.free.trailing_zeros() as usize)
    }
    pub fn conflicts(&self, mut owned: u32, span: Span) -> bool {
        while owned != 0 {
            let slot = owned.trailing_zeros() as usize;
            if self.entries[slot].unwrap().span.overlaps(span) {
                return true;
            }
            owned &= owned - 1;
        }
        false
    }
    pub fn offer(&mut self, slot: usize, op: u32, span: Span) {
        self.free &= !(1 << slot);
        self.entries[slot] = Some(Flight {
            op,
            span,
            success: false,
        });
    }
    pub fn complete(&mut self, slot: usize, written: usize, status: u8) -> Flight {
        let flight = self.entries[slot].as_mut().unwrap();
        // Used length includes the device-written status byte. Only reads have
        // a device-written payload. Keep the result for the eventual owner.
        let expected = if flight.op == 0 {
            flight.span.size + 1
        } else {
            1
        };
        flight.success = status == 0 && written == expected;
        self.done |= 1 << slot;
        *flight
    }
    pub fn finished(&self, slot: usize) -> Flight {
        assert!(self.done & (1 << slot) != 0);
        self.entries[slot].unwrap()
    }
    pub fn release(&mut self, slot: usize) {
        assert!(self.entries[slot].take().is_some());
        self.done &= !(1 << slot);
        self.free |= 1 << slot;
    }
    pub fn in_flight(&self) -> usize {
        self.capacity - (self.free | self.done).count_ones() as usize
    }
}

enum Extents {
    One(Range<u64>),
    Many(Vec<Range<u64>>),
}
impl Extents {
    fn ranges(&self) -> &[Range<u64>] {
        match self {
            Self::One(r) => core::slice::from_ref(r),
            Self::Many(rs) => rs,
        }
    }
}

#[derive(Default)]
pub(crate) struct Writers {
    next: u64,
    entries: Vec<(u64, Extents)>,
}

impl Writers {
    // Reserve the complete call, including chunks which do not fit in the ring
    // yet. A later overlapping write must not overtake its undispatched tail.
    pub fn register(&mut self, parts: &[BlockWrite<'_>]) -> u64 {
        let mut ranges = parts
            .iter()
            .filter(|w| !w.bytes.is_empty())
            .map(|w| w.first..w.first + (w.bytes.len() / SECTOR) as u64);
        let first = ranges.next();
        let extents = match (first, ranges.next()) {
            (Some(a), Some(b)) => Extents::Many([a, b].into_iter().chain(ranges).collect()),
            (Some(a), None) => Extents::One(a),
            _ => Extents::Many(Vec::new()),
        };
        let id = self.next;
        self.next = self.next.wrapping_add(1);
        self.entries.push((id, extents));
        id
    }
    pub fn ready(&self, id: u64) -> bool {
        let i = self.entries.iter().position(|(n, _)| *n == id).unwrap();
        let mine = self.entries[i].1.ranges();
        self.entries[..i].iter().all(|(_, earlier)| {
            earlier
                .ranges()
                .iter()
                .all(|a| mine.iter().all(|b| a.end <= b.start || b.end <= a.start))
        })
    }
    pub fn finish(&mut self, id: u64) {
        let i = self.entries.iter().position(|(n, _)| *n == id).unwrap();
        self.entries.remove(i);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;
    #[test]
    fn split_ranges_and_outstanding_overlap_order() {
        let data = [1; CHUNK + SECTOR];
        let parts = [
            BlockWrite {
                first: 10,
                bytes: &data,
            },
            BlockWrite {
                first: 7,
                bytes: &[],
            },
            BlockWrite {
                first: 138,
                bytes: &data[..SECTOR],
            },
        ];
        let mut requests = writes(&parts);
        let a = requests.next().unwrap().span;
        let b = requests.next().unwrap().span;
        let c = requests.next().unwrap();
        assert_eq!(
            (a.first, a.size, b.first, b.size, c.bytes.len()),
            (10, CHUNK, 138, SECTOR, SECTOR)
        );
        assert!(!b.overlaps(a));
        assert!(c.span.overlaps(b));
        assert!(!c.span.overlaps(a));
        assert!(requests.next().is_none());
        assert_eq!(
            reads(0, 2, CHUNK + SECTOR)
                .map(|r| r.span.offset)
                .collect::<Vec<_>>(),
            [0, CHUNK]
        );
    }

    #[test]
    fn out_of_order_read_completion_and_fifo_admission() {
        let mut ring = Flights::new(2);
        let read = reads(0, 17, SECTOR).next().unwrap().span;
        let mut first = None;
        assert!(ring.turn(&mut first));
        ring.offer(0, 1, read);
        ring.offer(1, 0, read);
        ring.advance(&mut first);
        let (mut a, mut b) = (None, None);
        assert!(!ring.turn(&mut a));
        assert!(!ring.turn(&mut b));
        assert_eq!(ring.complete(1, SECTOR + 1, 0).op, 0);
        assert!(!ring.turn(&mut a)); // DMA is still reserved for the read owner
        assert!(ring.finished(1).success);
        ring.release(1);
        assert!(!ring.turn(&mut b));
        assert!(ring.turn(&mut a));
        assert_eq!(ring.available(), Some(1));
        assert_eq!(ring.in_flight(), 1); // the write is still in service
        ring.advance(&mut a);
        assert!(ring.turn(&mut b));
    }

    #[test]
    fn completion_validates_the_original_direction_status_and_length() {
        let mut ring = Flights::new(1);
        let span = reads(0, 0, SECTOR).next().unwrap().span;
        for (op, used, status, success) in [
            (0, SECTOR + 1, 0, true),
            (0, SECTOR, 0, false),
            (0, SECTOR + 1, 1, false),
            (1, 1, 0, true),
            (1, SECTOR + 1, 0, false),
            (1, 1, 1, false),
        ] {
            ring.offer(0, op, span);
            assert_eq!(ring.complete(0, used, status).success, success);
            assert_eq!(ring.finished(0).success, success);
            ring.release(0);
        }
    }

    #[test]
    fn earlier_writers_reserve_unpublished_ranges_across_callers() {
        let mut order = Writers::default();
        let data = [0; SECTOR * 4];
        let w = |first| BlockWrite {
            first,
            bytes: &data,
        };
        let a = order.register(&[w(0), w(100)]);
        let b = order.register(&[w(102)]);
        let c = order.register(&[w(105)]);
        let independent = order.register(&[w(200)]);
        assert!(order.ready(a) && order.ready(independent));
        assert!(!order.ready(b) && !order.ready(c));
        order.finish(a);
        assert!(order.ready(b) && !order.ready(c));
        order.finish(b);
        assert!(order.ready(c));
    }
}
