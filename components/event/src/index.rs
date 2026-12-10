use super::member::{Member, Route};
use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::String,
};
use iface_event::{Attribute, DeliveryCounts, Event, ObjectScope};
use iface_object::ObjectId;
use smallvec::SmallVec;

pub(super) type Matches<'a> = SmallVec<[&'a Route; 8]>;

pub(super) type Members = BTreeSet<Member>;

// Small fanouts are the common case on the publish path. Keep their sorted
// handles adjacent; large shared predicates still have logarithmic updates.
#[derive(Clone)]
enum BucketMembers {
    List(alloc::vec::Vec<Member>),
    Tree(Members),
}

impl Default for BucketMembers {
    fn default() -> Self {
        Self::List(alloc::vec::Vec::new())
    }
}

impl BucketMembers {
    fn insert(&mut self, sub: Member) {
        match self {
            Self::List(members) if members.len() < 32 => {
                let i = members.binary_search(&sub).expect_err("new bucket member");
                members.insert(i, sub);
            }
            Self::List(members) => {
                let mut tree: Members = core::mem::take(members).into_iter().collect();
                tree.insert(sub);
                *self = Self::Tree(tree);
            }
            Self::Tree(tree) => {
                tree.insert(sub);
            }
        }
    }

    fn remove(&mut self, sub: &Member) {
        match self {
            Self::List(members) => {
                members.remove(members.binary_search(sub).expect("indexed member"));
            }
            Self::Tree(members) => {
                members.remove(sub);
                if members.len() <= 8 {
                    *self = Self::List(core::mem::take(members).into_iter().collect());
                }
            }
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Self::List(v) => v.is_empty(),
            Self::Tree(t) => t.is_empty(),
        }
    }

    fn append<'a>(&'a self, found: &mut Matches<'a>, accepts: impl Fn(&Member) -> bool) -> usize {
        let start = found.len();
        let mut add = |sub: &'a Member| {
            if accepts(sub) {
                found.push(sub);
            }
        };
        match self {
            Self::List(members) => members.iter().for_each(&mut add),
            Self::Tree(members) => members.iter().for_each(&mut add),
        }
        usize::from(start != found.len())
    }
}

#[derive(Clone, Default)]
struct AttributeBucket {
    single: BucketMembers,
    multiple: BucketMembers,
}

impl AttributeBucket {
    fn entries(&mut self, count: usize) -> &mut BucketMembers {
        if count == 1 {
            &mut self.single
        } else {
            &mut self.multiple
        }
    }
}

#[derive(Clone, Default)]
struct Bucket {
    unconditional: BucketMembers,
    attributes: BTreeMap<Attribute, AttributeBucket>,
}

#[derive(Clone, Default)]
struct Scopes {
    any: Option<Bucket>,
    sources: BTreeMap<ObjectId, Bucket>,
    related: BTreeMap<ObjectId, Bucket>,
}

impl Scopes {
    fn insert(&mut self, scope: &ObjectScope) -> &mut Bucket {
        match scope {
            ObjectScope::Any => self.any.get_or_insert_with(Bucket::default),
            ObjectScope::Source(id) => self.sources.entry(id.clone()).or_default(),
            ObjectScope::Related(id) => self.related.entry(id.clone()).or_default(),
        }
    }

    fn get_mut(&mut self, scope: &ObjectScope) -> Option<&mut Bucket> {
        match scope {
            ObjectScope::Any => self.any.as_mut(),
            ObjectScope::Source(id) => self.sources.get_mut(id),
            ObjectScope::Related(id) => self.related.get_mut(id),
        }
    }

    fn remove(&mut self, scope: &ObjectScope) {
        match scope {
            ObjectScope::Any => self.any = None,
            ObjectScope::Source(id) => {
                self.sources.remove(id);
            }
            ObjectScope::Related(id) => {
                self.related.remove(id);
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.any.is_none() && self.sources.is_empty() && self.related.is_empty()
    }
}

#[derive(Clone, Default)]
pub(super) struct Index {
    has_large_source: bool,
    kinds: BTreeMap<String, Scopes>,
    wildcard: Scopes,
}

impl Index {
    pub fn insert(&mut self, sub: &Member) {
        let scopes = match &sub.filter.kind {
            Some(kind) => self.kinds.entry(kind.clone()).or_default(),
            None => &mut self.wildcard,
        };
        let bucket = scopes.insert(&sub.filter.scope);
        // Index by one required attribute and check the others after the bucket lookup.
        let ids = match sub.filter.attributes.first() {
            Some(attr) => bucket
                .attributes
                .entry(attr.clone())
                .or_default()
                .entries(sub.filter.attributes.len()),
            None => &mut bucket.unconditional,
        };
        ids.insert(sub.clone());
        if !self.has_large_source
            && sub.filter.kind.is_some()
            && matches!(sub.filter.scope, ObjectScope::Source(_))
            && sub.filter.attributes.is_empty()
            && matches!(ids, BucketMembers::Tree(_))
        {
            self.has_large_source = true;
        }
    }

    pub fn remove(&mut self, sub: &Member) {
        let scopes = match &sub.filter.kind {
            Some(kind) => self.kinds.get_mut(kind).expect("indexed kind"),
            None => &mut self.wildcard,
        };
        let bucket = scopes.get_mut(&sub.filter.scope).expect("indexed scope");
        if let Some(attr) = sub.filter.attributes.first() {
            let members = bucket.attributes.get_mut(attr).expect("indexed attribute");
            members.entries(sub.filter.attributes.len()).remove(sub);
            if members.single.is_empty() && members.multiple.is_empty() {
                bucket.attributes.remove(attr);
            }
        } else {
            bucket.unconditional.remove(sub);
        }
        if bucket.attributes.is_empty() && bucket.unconditional.is_empty() {
            scopes.remove(&sub.filter.scope);
        }
        if scopes.is_empty()
            && let Some(kind) = &sub.filter.kind
        {
            self.kinds.remove(kind);
        }
    }

    pub fn observes_kind(&self, kind: &str) -> bool {
        !self.wildcard.is_empty() || self.kinds.contains_key(kind)
    }

    pub fn observes_source(&self, kind: &str, source: &ObjectId, related: &[ObjectId]) -> bool {
        let matches_scope = |scopes: &Scopes| {
            scopes.any.is_some()
                || scopes.sources.contains_key(source)
                || related.iter().any(|id| scopes.related.contains_key(id))
        };
        matches_scope(&self.wildcard) || self.kinds.get(kind).is_some_and(matches_scope)
    }

    pub fn source_fanout(&self, event: &Event) -> Option<&Members> {
        if !self.has_large_source {
            return None;
        }
        let source = self.kinds.get(&event.kind)?.sources.get(&event.source)?;
        match &source.unconditional {
            BucketMembers::Tree(members) if members.len() >= 32 => Some(members),
            _ => None,
        }
    }

    fn lookup<'a>(&'a self, event: &Event, regular: Option<&'a [Member]>) -> Matches<'a> {
        let mut found = Matches::new();
        // Each bucket already follows subscription-ID order. Only a union
        // of multiple matches needs sorting and deduplication.
        let mut groups = 0;
        for (scopes, source_regular) in [
            (self.kinds.get(&event.kind), regular),
            (Some(&self.wildcard), None),
        ] {
            let Some(scopes) = scopes else { continue };
            let buckets = scopes
                .any
                .iter()
                .map(|b| (b, None))
                .chain(
                    scopes
                        .sources
                        .get(&event.source)
                        .map(|b| (b, source_regular)),
                )
                .chain(
                    event
                        .related
                        .iter()
                        .filter_map(|id| scopes.related.get(id))
                        .map(|b| (b, None)),
                );
            for (bucket, remaining) in buckets {
                if let Some(members) = remaining {
                    groups += usize::from(!members.is_empty());
                    found.extend(members.iter().map(|m| &**m));
                } else {
                    groups += bucket.unconditional.append(&mut found, |_| true);
                }
                for attr in &event.attributes {
                    if let Some(members) = bucket.attributes.get(attr) {
                        groups += members.single.append(&mut found, |_| true);
                        groups += members.multiple.append(&mut found, |sub| {
                            sub.filter.attributes[1..]
                                .iter()
                                .all(|need| event.attributes.contains(need))
                        });
                    }
                }
            }
        }
        if groups > 1 {
            found.sort_unstable_by(|a, b| a.id.cmp(&b.id));
            found.dedup_by(|a, b| a.id == b.id);
        }
        found
    }
}

/// Borrow immutable subscriptions through matching and destination grouping under the
/// event-state lock. Only deliveries and candidate handles need an owned identity.
/// Flat headers for the unindexed matcher. Every publication examines every
/// header. A tag mismatch rejects a kind without chasing the subscription.
#[derive(Clone, Default)]
pub(super) struct Linear {
    kinds: alloc::vec::Vec<u32>,
    entries: alloc::vec::Vec<Member>,
}

impl Linear {
    fn tag(kind: &str) -> u32 {
        // Zero represents the wildcard. Collisions are checked by the predicate.
        kind.bytes().fold(2166136261u32, |hash, byte| {
            (hash ^ u32::from(byte)).wrapping_mul(16777619)
        }) | 1
    }

    pub fn insert(&mut self, sub: &Member) {
        self.kinds
            .push(sub.filter.kind.as_deref().map_or(0, Self::tag));
        self.entries.push(sub.clone());
    }

    pub fn remove(&mut self, id: &super::SubscriptionId) {
        let i = self
            .entries
            .iter()
            .rposition(|sub| &sub.id == id)
            .expect("registered subscription");
        self.kinds.swap_remove(i);
        self.entries.swap_remove(i);
    }

    fn matching(&self, event: &Event) -> Matches<'_> {
        let tag = Self::tag(&event.kind);
        let mut found = Matches::new();
        for (i, &kind) in self.kinds.iter().enumerate() {
            if kind != 0 && kind != tag {
                continue;
            }
            let sub = &self.entries[i];
            let f = &sub.filter;
            if f.kind.as_ref().is_none_or(|k| k == &event.kind)
                && match &f.scope {
                    ObjectScope::Any => true,
                    ObjectScope::Source(id) => id == &event.source,
                    ObjectScope::Related(id) => event.related.contains(id),
                }
                && f.attributes
                    .iter()
                    .all(|attr| event.attributes.contains(attr))
            {
                found.push(sub);
            }
        }
        found.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        found
    }
}

pub(super) fn matching<'a>(
    index: Option<&'a Index>,
    linear: &'a Linear,
    counts: &mut DeliveryCounts,
    event: &Event,
    regular: Option<&'a [Member]>,
) -> Matches<'a> {
    if let Some(index) = index {
        counts.index_lookups += 1;
        return index.lookup(event, regular);
    }
    counts.linear_tests += linear.entries.len() as u64;
    linear.matching(event)
}
