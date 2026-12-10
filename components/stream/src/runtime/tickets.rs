//! The object provider consumes a change once. Most updates have a single
//! outstanding ticket; overlapping updates retain separate entries by ticket.
use super::*;

#[derive(Default)]
pub(super) struct GraphTickets {
    next: u64,
    first: Option<(u64, u128, GraphChange)>,
    concurrent: BTreeMap<u64, (u128, GraphChange)>,
}

impl GraphTickets {
    pub(super) fn reserve(
        &mut self,
        id: &ObjectId,
        change: GraphChange,
    ) -> Result<u64, StreamError> {
        // The flow provider owns this ticket space. Check the kind at both
        // ends so the fixed-width part of the identity suffices while queued.
        if id.kind != FLOW_KIND {
            return Err(StreamError::UnknownObject);
        }
        let ticket = self.next;
        self.next = ticket.checked_add(1).ok_or(StreamError::Conflict)?;
        if self.first.is_none() {
            self.first = Some((ticket, id.random, change));
        } else {
            self.concurrent.insert(ticket, (id.random, change));
        }
        Ok(ticket)
    }

    pub(super) fn take(&mut self, id: &ObjectId, ticket: u64) -> Option<GraphChange> {
        if id.kind != FLOW_KIND {
            return None;
        }
        if let Some((_, _, change)) = self
            .first
            .take_if(|(key, target, _)| *key == ticket && *target == id.random)
        {
            return Some(change);
        }
        let alloc::collections::btree_map::Entry::Occupied(entry) = self.concurrent.entry(ticket)
        else {
            return None;
        };
        (entry.get().0 == id.random).then(|| entry.remove().1)
    }

    pub(super) fn cancel(&mut self, ticket: u64) {
        if self.first.take_if(|(key, _, _)| *key == ticket).is_none() {
            self.concurrent.remove(&ticket);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleaved_consumption_and_cancellation_preserve_ticket_ownership() {
        let a = ObjectId {
            kind: FLOW_KIND.into(),
            random: 1,
        };
        let b = ObjectId {
            kind: FLOW_KIND.into(),
            random: 2,
        };
        let change = || GraphChange::Admit(ContentHash([2; 32]), 1);
        let mut tickets = GraphTickets::default();
        let first = tickets.reserve(&a, change()).unwrap();
        let other_kind = ObjectId { kind: "program".into(), random: a.random };
        assert!(tickets.take(&other_kind, first).is_none());
        assert_eq!(tickets.reserve(&other_kind, change()), Err(StreamError::UnknownObject));
        let second = tickets.reserve(&b, change()).unwrap();
        assert!(tickets.take(&b, first).is_none());
        assert!(tickets.take(&a, second).is_none());
        assert!(tickets.take(&a, first).is_some());
        let later = tickets.reserve(&b, change()).unwrap();
        tickets.cancel(first);
        tickets.cancel(second);
        assert!(tickets.take(&b, second).is_none());
        assert!(tickets.take(&b, later).is_some());
        assert!(tickets.take(&b, later).is_none());
        let held = tickets.reserve(&a, change()).unwrap();
        let extra = tickets.reserve(&b, change()).unwrap();
        assert!(tickets.take(&b, extra).is_some());
        tickets.cancel(held);
        assert!(tickets.take(&a, held).is_none());
    }
}
