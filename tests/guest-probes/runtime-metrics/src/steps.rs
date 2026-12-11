use super::{Registry, Samples, StorageTraffic, object};
use alloc::{collections::BTreeMap, string::String, sync::Arc, vec};
use iface_domain::PAGE_SIZE;
use iface_event::{Event, Events, MESSAGE_KIND};
use iface_harness::{Continuation, Harness, Input, Step};
use iface_kernel::Value;
use iface_object::{BytePin, ObjectData, ObjectId, ObjectStore, Objects, PageRecord, RegionPages};
use iface_platform::{Clock, Locked};
use iface_system_agent::{SharedState, SystemServices, step};

pub(super) struct Action<F>(pub F);
impl<F: Fn(Input) + Send + Sync> Harness for Action<F> {
    fn step(&self, input: Input) -> Result<Step, String> {
        (self.0)(input);
        Ok(step(Continuation::Finished))
    }
}

pub(super) fn message(owner: &ObjectId, sequence: u64, id: u128) -> Event {
    Event {
        id: object("event", id),
        source: object("agent", 101),
        kind: MESSAGE_KIND.into(),
        related: vec![owner.clone()],
        cause: None,
        time_ns: 0,
        attributes: vec![],
        content: Value::U64(sequence),
    }
}

struct Regions {
    ids: [ObjectId; 2],
    objects: Arc<dyn Objects>,
    store: Arc<dyn ObjectStore>,
    traffic: Arc<StorageTraffic>,
    clock: Arc<dyn Clock>,
    cpu: fn() -> u32,
    results: SharedState<ResultRow>,
}

#[derive(Default, Copy, Clone)]
struct ResultRow {
    published: u64,
    observed: u64,
    cpu: u32,
    durations: [u64; 2],
    versions: [u64; 2],
    copies: u64,
    io: u64,
    stale: u64,
}

fn sequence(input: &Input) -> u64 {
    let [event] = input.events.as_slice() else {
        panic!("step wake cardinality")
    };
    let Value::U64(sequence) = event.content else {
        panic!("step wake content")
    };
    sequence
}

impl Regions {
    fn offset(n: u64, bytes: usize) -> usize {
        (n as usize).wrapping_mul(131) % (bytes / PAGE_SIZE)
    }

    fn publish(&self, input: Input) {
        let n = sequence(&input);
        let mut row = ResultRow {
            published: n,
            cpu: (self.cpu)(),
            ..ResultRow::default()
        };
        for i in [n as usize % 2, 1 - n as usize % 2] {
            let id = &self.ids[i];
            let revision = iface_object::ObjectVersion {
                id: id.clone(),
                version: self.store.latest_version(id).unwrap(),
            };
            let pin = BytePin {
                target: revision.clone(),
                source: revision,
                write: true,
            };
            let mut lease = self
                .objects
                .clone()
                .borrow_pages_for(&pin, &input.caller.activity)
                .unwrap();
            let index = Self::offset(n, lease.view().len());
            let copies = self
                .traffic
                .page_copies
                .load(core::sync::atomic::Ordering::Relaxed);
            let io = self
                .traffic
                .device_ops
                .load(core::sync::atomic::Ordering::Relaxed);
            // The activity dirties one COW page. Time the publication of its
            // frozen dirty set and count backing copies across both operations.
            let mut page = lease.view().copy_for_write(index).unwrap();
            RegionPages::write_page_range(Arc::get_mut(&mut page).unwrap(), 0, &n.to_le_bytes())
                .unwrap();
            let dirty = BTreeMap::from([(index, page)]);
            let start = self.clock.now_ns();
            row.versions[i] = lease.commit(&dirty).unwrap();
            row.durations[i] = self.clock.now_ns() - start;
            row.copies = row.copies.max(
                self.traffic
                    .page_copies
                    .load(core::sync::atomic::Ordering::Relaxed)
                    - copies,
            );
            row.io += self
                .traffic
                .device_ops
                .load(core::sync::atomic::Ordering::Relaxed)
                - io;
        }
        self.results.with(|slot| *slot = row);
    }

    fn observe(&self, input: Input) {
        let n = sequence(&input);
        let row = self.results.with(|slot| *slot);
        assert_eq!(row.published, n);
        let mut stale = 0;
        for (i, id) in self.ids.iter().enumerate() {
            let version = self.store.latest_version(id).unwrap();
            let revision = iface_object::ObjectVersion {
                id: id.clone(),
                version,
            };
            let pin = BytePin {
                target: revision.clone(),
                source: revision,
                write: false,
            };
            let lease = self
                .objects
                .clone()
                .borrow_pages_for(&pin, &input.caller.activity)
                .unwrap();
            let index = Self::offset(n, lease.view().len());
            let mut bytes = [0u8; 8];
            lease
                .view()
                .read_range(index * PAGE_SIZE, &mut bytes)
                .unwrap();
            stale += u64::from(version != row.versions[i] || bytes != n.to_le_bytes());
        }
        self.results.with(|slot| {
            slot.stale = stale;
            slot.observed = n;
        });
    }
}

pub(super) fn run(r: &Registry) {
    let mut samples = Samples::new(r);
    let objects = r.require::<Arc<dyn Objects>>().clone();
    let store = r.require::<Arc<dyn ObjectStore>>().clone();
    let system = r.require::<SystemServices>();
    let bus = r.require::<Arc<dyn Events>>();
    let zero = RegionPages::sealed_from_bytes(&[]).unwrap();
    // Both page tables cover the declared object sizes. Untouched pages share
    // immutable zero backing exactly like a COW mapping.
    let ids = [1 << 20, 1 << 30].map(|len| {
        let rev = objects
            .create(
                "program-result",
                ObjectData {
                    bytes: vec![],
                    references: vec![],
                },
            )
            .unwrap();
        let pages =
            RegionPages::from_pages(len, vec![zero.clone(); len / PAGE_SIZE].into()).unwrap();
        store
            .replace_pages(
                &rev,
                &rev,
                &PageRecord {
                    pages,
                    references: vec![],
                },
            )
            .unwrap();
        rev.id
    });
    let workload = Arc::new(Regions {
        ids,
        objects,
        store,
        clock: r.require::<Arc<dyn Clock>>().clone(),
        traffic: r.require::<Arc<StorageTraffic>>().clone(),
        cpu: samples.cpu,
        results: system.state(ResultRow::default()),
    });
    let write = workload.clone();
    let writer = system
        .host
        .mount(
            "m8-step-writer",
            Arc::new(Action(move |input| write.publish(input))),
        )
        .unwrap();
    let read = workload.clone();
    let reader = system
        .host
        .mount(
            "m8-step-reader",
            Arc::new(Action(move |input| read.observe(input))),
        )
        .unwrap();
    for n in 1..=samples.count as u64 {
        bus.publish(message(&writer, n, 2 * u128::from(n))).unwrap();
        while workload.results.with(|s| s.published) != n {
            system.host.tick();
        }
        bus.publish(message(&reader, n, 2 * u128::from(n) + 1))
            .unwrap();
        while workload.results.with(|s| s.observed) != n {
            system.host.tick();
        }
        let row = workload.results.with(|s| *s);
        samples.push_on(
            row.cpu,
            [
                row.durations[0],
                row.durations[1],
                row.copies,
                row.io,
                row.stale,
            ],
        );
    }
    samples.finish("m8-step");
}
