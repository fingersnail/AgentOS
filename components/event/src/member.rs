//! Immutable routing data shared by the identity, owner and matching indexes.
use super::SubscriptionId;
use alloc::{collections::BTreeMap, sync::Arc};
use core::{borrow::Borrow, cell::Cell, cmp::Ordering, ops::Deref};
use iface_event::{Delivery, Filter, Subscription};
use iface_object::ObjectId;

#[derive(Eq, PartialEq)]
pub(super) struct Predicate(pub Filter);

impl Ord for Predicate {
    fn cmp(&self, other: &Self) -> Ordering {
        let a = &self.0;
        let b = &other.0;
        (&a.kind, &a.scope, &a.attributes, &a.semantic).cmp(&(
            &b.kind,
            &b.scope,
            &b.attributes,
            &b.semantic,
        ))
    }
}

impl PartialOrd for Predicate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Deref for Predicate {
    type Target = Filter;
    fn deref(&self) -> &Filter {
        &self.0
    }
}

#[derive(Clone)]
pub(super) struct Route {
    pub id: SubscriptionId,
    pub owner: Arc<ObjectId>,
    pub filter: Arc<Predicate>,
    pub delivery: Delivery,
    pub coalesce: bool,
}

#[derive(Clone)]
pub(super) struct Member(Arc<Route>);

pub(super) type Predicates = BTreeMap<Arc<Predicate>, Cell<usize>>;

impl Member {
    pub fn new(
        sub: Subscription,
        owner: Option<Arc<ObjectId>>,
        predicates: &mut Predicates,
    ) -> Self {
        iface_measure::names::register(&sub.id.kind);
        iface_measure::names::register(&sub.owner.kind);
        let predicate = Predicate(sub.filter);
        let filter = if let Some((shared, routes)) = predicates.get_key_value(&predicate) {
            routes.set(routes.get() + 1);
            shared.clone()
        } else {
            let shared = Arc::new(predicate);
            predicates.insert(shared.clone(), Cell::new(1));
            shared
        };
        Self(Arc::new(Route {
            id: SubscriptionId::from(&sub.id),
            owner: owner.unwrap_or_else(|| Arc::new(sub.owner)),
            filter,
            delivery: sub.delivery,
            coalesce: sub.coalesce,
        }))
    }

    pub fn update_graph(&self, graph: Option<&dyn iface_event::AgentSubscriptions>, added: bool) {
        // A Related filter, including the default message inbox, names a target.
        // Only a Source filter identifies an output publisher.
        if let Some(graph) = graph
            && let iface_event::ObjectScope::Source(publisher) = &self.filter.scope
            && publisher.kind == "agent"
            && self.owner.kind == "agent"
        {
            graph.route(publisher, &self.owner, added);
        }
    }

    pub fn subscription(&self) -> Subscription {
        Subscription {
            id: self.id.object_id(),
            owner: (*self.owner).clone(),
            filter: self.filter.0.clone(),
            delivery: self.delivery,
            coalesce: self.coalesce,
        }
    }

    pub fn release_predicate(&self, predicates: &mut Predicates) {
        // A publisher can still hold retired routes through an old snapshot.
        // Only the installed routes keep the predicate in the registry.
        let routes = &predicates[&self.filter];
        if routes.get() == 1 {
            predicates.remove(self.filter.as_ref());
        } else {
            routes.set(routes.get() - 1);
        }
    }
}

impl Deref for Member {
    type Target = Route;
    fn deref(&self) -> &Route {
        &self.0
    }
}

impl Borrow<SubscriptionId> for Member {
    fn borrow(&self) -> &SubscriptionId {
        &self.id
    }
}

impl Eq for Member {}
impl PartialEq for Member {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}
impl Ord for Member {
    fn cmp(&self, other: &Self) -> Ordering {
        self.id.cmp(&other.id)
    }
}
impl PartialOrd for Member {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
