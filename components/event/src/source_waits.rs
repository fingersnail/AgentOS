//! Volatile, one-shot interests indexed by the two event header fields.
use alloc::{
    collections::{BTreeMap, btree_map::Entry},
    string::String,
    sync::Arc,
    vec::Vec,
};
use iface_event::{EventError, EventSource, SourceWait};
use iface_object::ObjectId;

#[derive(Default)]
pub(super) struct SourceWaits {
    generation: u64,
    kinds: BTreeMap<String, BTreeMap<ObjectId, Registrations>>,
}

// Most exact headers have one waiter. Additional generations retain their
// order and logarithmic withdrawal when many activities share a header.
struct Registrations {
    first: SourceWait,
    additional: BTreeMap<u64, SourceWait>,
}

pub(super) fn unique_sources(keys: &[EventSource]) -> Arc<[EventSource]> {
    if keys.len() <= 1 {
        return Arc::from(keys);
    }
    let mut keys = keys.to_vec();
    keys.sort_unstable();
    keys.dedup();
    keys.into()
}

impl SourceWaits {
    pub fn observes_kind(&self, kind: &str) -> bool {
        self.kinds
            .get(kind)
            .is_some_and(|objects| !objects.is_empty())
    }

    pub fn observes(&self, kind: &str, source: &ObjectId) -> bool {
        self.kinds
            .get(kind)
            .is_some_and(|objects| objects.contains_key(source))
    }

    pub fn register(
        &mut self,
        activity: ObjectId,
        sources: Arc<[EventSource]>,
    ) -> Result<SourceWait, EventError> {
        let next = self
            .generation
            .checked_add(1)
            .ok_or(EventError::Exhausted)?;
        let wait = SourceWait {
            generation: next,
            activity,
            sources,
        };
        for key in wait.sources.iter() {
            let objects = match self.kinds.get_mut(&key.kind) {
                Some(objects) => objects,
                None => self.kinds.entry(key.kind.clone()).or_default(),
            };
            match objects.entry(key.source.clone()) {
                Entry::Vacant(entry) => {
                    entry.insert(Registrations {
                        first: wait.clone(),
                        additional: BTreeMap::new(),
                    });
                }
                Entry::Occupied(mut entry) => {
                    entry.get_mut().additional.insert(next, wait.clone());
                }
            }
        }
        self.generation = next;
        Ok(wait)
    }

    pub fn remove(&mut self, wait: &SourceWait) -> bool {
        let mut removed = false;
        for key in wait.sources.iter() {
            if let Some(objects) = self.kinds.get_mut(&key.kind) {
                if let Some(waiters) = objects.get_mut(&key.source) {
                    if waiters.first.generation == wait.generation {
                        removed = true;
                        match waiters.additional.pop_first() {
                            Some((_, next)) => waiters.first = next,
                            None => {
                                objects.remove(&key.source);
                            }
                        }
                    } else {
                        removed |= waiters.additional.remove(&wait.generation).is_some();
                    }
                }
                if objects.is_empty() {
                    self.kinds.remove(&key.kind);
                }
            }
        }
        removed
    }

    pub fn take(&mut self, kind: &str, source: &ObjectId) -> Vec<SourceWait> {
        let Some(waiters) = self
            .kinds
            .get_mut(kind)
            .and_then(|objects| objects.remove(source))
        else {
            return Vec::new();
        };
        let matched: Vec<_> = core::iter::once(waiters.first)
            .chain(waiters.additional.into_values())
            .collect();
        for wait in &matched {
            self.remove(wait);
        }
        matched
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(random: u128) -> ObjectId {
        ObjectId {
            kind: "source-test".into(),
            random,
        }
    }

    #[test]
    fn observes_only_the_registered_kind_and_source_pair() {
        let mut waits = SourceWaits::default();
        let source = id(1);
        waits
            .register(
                id(9),
                unique_sources(&[EventSource {
                    kind: "object.updated".into(),
                    source: source.clone(),
                }]),
            )
            .unwrap();

        assert!(waits.observes_kind("object.updated"));
        assert!(waits.observes("object.updated", &source));
        assert!(!waits.observes("object.updated", &id(2)));
        assert!(!waits.observes("object.created", &source));
    }

    #[test]
    fn withdrawal_and_delivery_preserve_fanout_order_across_shared_headers() {
        let mut waits = SourceWaits::default();
        let a = EventSource {
            kind: "a".into(),
            source: id(1),
        };
        let b = EventSource {
            kind: "b".into(),
            source: id(2),
        };
        let keys = unique_sources(&[b.clone(), a.clone(), b.clone()]);
        assert_eq!(&*keys, &[a.clone(), b.clone()]);
        let register = |waits: &mut SourceWaits, n| waits.register(id(n), keys.clone()).unwrap();
        let first = register(&mut waits, 8);
        let second = register(&mut waits, 9);
        let withdrawn = register(&mut waits, 10);
        let last = register(&mut waits, 11);
        assert!(waits.remove(&first));
        assert!(waits.remove(&withdrawn));
        assert_eq!(waits.take("b", &b.source), [second.clone(), last]);
        assert!(waits.take("a", &a.source).is_empty());
        let rearmed = register(&mut waits, 9);
        assert!(!waits.remove(&second));
        assert_eq!(waits.take("a", &a.source), [rearmed]);
        assert!(!waits.observes_kind("b"));
    }
}
