//! A wire has one structural subscription. An event traverses only the edges
//! in its own recording, including repeated traversals of the same wire.
use super::plan;
use alloc::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    string::String,
    sync::Arc,
    vec,
    vec::Vec,
};
use iface_event::{Attribute, Cause, Delivery, Event, Events, Filter, ObjectScope, Subscription};
use iface_kernel::Value;
use iface_object::ObjectId;
use iface_platform::Clock;

pub(super) struct Bus {
    pub events: Arc<dyn Events>,
    pub clock: Arc<dyn Clock>,
    serial: u128,
}
impl Bus {
    pub fn new(r: &agent_assembly::Registry) -> Self {
        Self {
            events: Arc::clone(r.require()),
            clock: Arc::clone(r.require()),
            serial: 0,
        }
    }
    pub fn id(&mut self, kind: &str) -> ObjectId {
        self.serial += 1;
        ObjectId {
            kind: kind.into(),
            random: self.serial,
        }
    }
    pub fn publish(
        &mut self,
        kind: &str,
        source: &ObjectId,
        target: Option<&ObjectId>,
        cause: Option<Cause>,
        attributes: Vec<Attribute>,
        content: Value,
    ) -> ObjectId {
        let id = self.id("q1.event");
        self.events
            .publish(Event {
                id: id.clone(),
                kind: kind.into(),
                source: source.clone(),
                related: target.into_iter().cloned().collect(),
                time_ns: self.clock.now_ns(),
                cause,
                attributes,
                content,
            })
            .expect("publish replay event");
        id
    }
    fn inbox(&mut self, kind: &str, owner: &ObjectId, address: &ObjectId) {
        let id = self.id("subscription");
        self.events
            .subscribe(Subscription {
                id,
                owner: owner.clone(),
                delivery: Delivery::Inbox,
                coalesce: false,
                filter: Filter {
                    kind: Some(kind.into()),
                    scope: ObjectScope::Related(address.clone()),
                    attributes: vec![],
                    semantic: None,
                },
            })
            .expect("subscribe trace inbox");
    }
    fn receive(&self, owner: &ObjectId, id: &ObjectId) {
        let delivered = self.events.drain(owner, Delivery::Inbox, 1);
        assert_eq!(
            delivered.first().map(|e| &e.id),
            Some(id),
            "trace edge delivery"
        );
    }
}
struct Link {
    address: ObjectId,
    source: ObjectId,
    target: ObjectId,
}
impl Link {
    fn mount(bus: &mut Bus, source: ObjectId, target: ObjectId) -> Self {
        let address = bus.id("q1.wire");
        bus.inbox("q1.edge", &target, &address);
        Self {
            address,
            source,
            target,
        }
    }
    fn transmit(&self, bus: &mut Bus, cause: ObjectId) -> ObjectId {
        let id = bus.publish(
            "q1.edge",
            &self.source,
            Some(&self.address),
            Some(Cause::Event(cause)),
            vec![],
            Value::Unit,
        );
        bus.receive(&self.target, &id);
        id
    }
}

pub(super) struct Topology<'a> {
    pub origin: ObjectId,
    pub nodes: BTreeMap<&'a str, ObjectId>,
    wires: BTreeMap<&'a str, Link>,
    // Some published edges omit the static wire, but identify both executed steps.
    recorded: BTreeMap<(Option<&'a str>, &'a str, &'a str), Link>,
}
impl<'a> Topology<'a> {
    pub fn mount(
        g: &plan::Group<'a>,
        mut nodes: BTreeMap<&'a str, ObjectId>,
        bus: &mut Bus,
    ) -> Self {
        for c in &g.components {
            nodes.insert(c.component_id, bus.id(c.primitive));
        }
        for a in &g.agents {
            let owner = &nodes[a.agent_id];
            bus.inbox("q1.inbox", owner, owner);
        }
        let mut top = Self {
            origin: bus.id("q1.root"),
            nodes,
            wires: BTreeMap::new(),
            recorded: BTreeMap::new(),
        };
        for w in &g.wires {
            let source = top.node(w.source, bus);
            let target = top.node(w.target, bus);
            top.wires
                .insert(w.wire_id, Link::mount(bus, source, target));
        }
        top
    }
    fn node(&mut self, key: &'a str, bus: &mut Bus) -> ObjectId {
        self.nodes
            .entry(key)
            .or_insert_with(|| bus.id("q1.node"))
            .clone()
    }
    pub fn silent(
        &self,
        bus: &mut Bus,
        source: &ObjectId,
        target: &ObjectId,
        cause: Option<Cause>,
        id: &str,
    ) {
        let delivered = bus.publish(
            "q1.inbox",
            source,
            Some(target),
            cause,
            vec![],
            Value::Text(id.into()),
        );
        bus.receive(target, &delivered);
    }
    fn transfer(
        &mut self,
        edge: &plan::Edge<'a>,
        from: &'a str,
        to: &'a str,
        bus: &mut Bus,
        cause: ObjectId,
    ) -> ObjectId {
        if let Some(link) = edge.wire_id.and_then(|id| self.wires.get(id)) {
            return link.transmit(bus, cause);
        }
        let key = (edge.wire_id, from, to);
        if !self.recorded.contains_key(&key) {
            let source = self.node(from, bus);
            let target = self.node(to, bus);
            self.recorded.insert(key, Link::mount(bus, source, target));
        }
        self.recorded[&key].transmit(bus, cause)
    }
    pub fn route(
        &mut self,
        index: &Graph<'_, 'a>,
        event: &plan::Event<'a>,
        bus: &mut Bus,
        cause: Option<Cause>,
        mut step: impl FnMut(&plan::Step<'a>, ObjectId),
    ) -> usize {
        let source = event
            .source_component_id
            .map(|id| self.node(id, bus))
            .unwrap_or_else(|| self.origin.clone());
        let root = bus.publish(
            event.kind,
            &source,
            None,
            cause,
            vec![],
            Value::Text(event.event_id.into()),
        );
        let edges = &index.group.route_plan[event.event_id];
        // A join executes its step once, after every recorded incoming edge arrived.
        let mut incoming = BTreeMap::new();
        let mut outgoing = BTreeMap::<_, Vec<_>>::new();
        for e in edges {
            *incoming.entry(e.to_step_id).or_insert(0usize) += 1;
            outgoing.entry(e.from_step_id).or_default().push(e);
        }
        let mut queue = VecDeque::new();
        let mut visited = BTreeSet::new();
        if let Some(steps) = index.by_event.get(event.event_id) {
            for s in steps {
                if !incoming.contains_key(s.step_id) {
                    queue.push_back((s.step_id, root.clone()));
                }
            }
        }
        let mut count = 0;
        while let Some((id, cause)) = queue.pop_front() {
            assert!(visited.insert(id), "repeated trace step");
            let current = index.steps[id];
            step(current, cause.clone());
            if let Some(next) = outgoing.get(id) {
                for edge in next {
                    let target = index.steps[edge.to_step_id];
                    let delivery =
                        self.transfer(edge, current.node, target.node, bus, cause.clone());
                    count += 1;
                    let left = incoming.get_mut(target.step_id).unwrap();
                    *left -= 1;
                    if *left == 0 {
                        queue.push_back((target.step_id, delivery));
                    }
                }
            }
        }
        assert_eq!(count, edges.len(), "unreachable recorded edge");
        count
    }
}

pub(super) struct Graph<'g, 'a> {
    group: &'g plan::Group<'a>,
    steps: BTreeMap<&'a str, &'g plan::Step<'a>>,
    by_event: BTreeMap<&'a str, Vec<&'g plan::Step<'a>>>,
}
impl<'g, 'a> Graph<'g, 'a> {
    pub fn new(group: &'g plan::Group<'a>) -> Self {
        let mut by_event = BTreeMap::<_, Vec<_>>::new();
        let mut steps = BTreeMap::new();
        for s in &group.steps {
            by_event.entry(s.event_id).or_default().push(s);
            steps.insert(s.step_id, s);
        }
        Self {
            group,
            steps,
            by_event,
        }
    }
}

pub(super) fn attribute(key: &str, value: &str) -> Attribute {
    Attribute {
        name: String::from(key),
        value: Value::Text(value.into()),
    }
}
