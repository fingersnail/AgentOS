use super::EventState;
use super::member::{Member, Predicate, Route};
use alloc::sync::Arc;
use iface_event::{Attribute, ObjectScope};
use iface_kernel::Value;
use iface_object::ObjectId;
use smallvec::SmallVec;

fn key_bytes(id: &ObjectId) -> usize {
    size_of::<ObjectId>() + id.kind.capacity()
}

fn predicate_bytes(filter: &Predicate) -> usize {
    let scope = match &filter.scope {
        ObjectScope::Any => 0,
        ObjectScope::Source(id) | ObjectScope::Related(id) => id.kind.capacity(),
    };
    let attributes = filter
        .attributes
        .iter()
        .map(|attr| {
            attr.name.capacity()
                + match &attr.value {
                    Value::Text(s) => s.capacity(),
                    Value::Bytes(b) => b.capacity(),
                    Value::Object(id) => id.kind.capacity(),
                    _ => 0,
                }
        })
        .sum::<usize>();
    size_of::<Predicate>()
        + 2 * size_of::<usize>()
        + scope
        + filter.kind.as_ref().map_or(0, |s| s.capacity())
        + filter.semantic.as_ref().map_or(0, |s| s.capacity())
        + filter.attributes.capacity() * size_of::<Attribute>()
        + attributes
}

pub(super) fn subscriptions(state: &EventState, owner: &ObjectId) -> usize {
    let Some((key, ids)) = state.owners.get_key_value(owner) else {
        return 0;
    };
    let mut bytes = key_bytes(key)
        + 2 * size_of::<usize>()
        + size_of::<Arc<ObjectId>>()
        + size_of::<SmallVec<[Member; 2]>>();
    if ids.spilled() {
        bytes += ids.capacity() * size_of::<Member>();
    }
    for sub in ids {
        let routes = state.predicates[&sub.filter].get();
        bytes += size_of::<Route>()
            + 2 * size_of::<usize>()
            + sub.id.custom_kind.as_deref().map_or(0, str::len)
            + 2 * size_of::<Member>()
            + (predicate_bytes(&sub.filter) + size_of::<Arc<Predicate>>() + size_of::<usize>()) / routes;
        if state.index.is_none() {
            bytes += size_of::<u32>();
        }
    }
    bytes
}
