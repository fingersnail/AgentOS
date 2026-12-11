use super::d53::value;
use agent_assembly::Registry;
use agent_base::timing;
use alloc::{collections::BTreeMap, sync::Arc, vec};
use iface_object::{
    ObjectData, ObjectId, ObjectStore, ObjectVersion, PageRecord, PageUpdateMetrics, RegionPages,
    PAGE_SIZE,
};
use iface_platform::Clock;

fn object() -> ObjectId {
    ObjectId {
        kind: "environment-region".into(),
        random: 0xd53001,
    }
}

fn initial(store: &dyn ObjectStore, count: usize) -> (ObjectVersion, PageRecord) {
    // Install the zero blob first. Large logical regions share that immutable page.
    let id = object();
    let first = store
        .write_region(
            &id,
            ObjectData {
                bytes: vec![0; PAGE_SIZE],
                references: vec![],
            },
        )
        .unwrap();
    let mut rev = ObjectVersion { id, version: first };
    let page = RegionPages::sealed_from_bytes(&[]).unwrap();
    let data = PageRecord {
        pages: RegionPages::from_pages(count * PAGE_SIZE, vec![page; count].into()).unwrap(),
        references: vec![],
    };
    rev.version = store.replace_pages(&rev, &rev, &data).unwrap();
    (rev, data)
}

fn replace(
    store: &dyn ObjectStore,
    rev: &mut ObjectVersion,
    data: &PageRecord,
    index: usize,
    n: u64,
) -> (PageRecord, PageUpdateMetrics) {
    let edit = BTreeMap::from([(
        index,
        RegionPages::page_from_bytes(&n.to_le_bytes()).unwrap(),
    )]);
    let (pages, metrics) = data.pages.replacing_with_metrics(&edit).unwrap();
    let next = PageRecord {
        pages,
        references: vec![],
    };
    rev.version = store
        .replace_dirty_pages(rev, rev, &next, &[index])
        .unwrap();
    (next, metrics)
}

fn word(pages: &RegionPages, index: usize) -> u64 {
    let mut value = [0; 8];
    pages.read_range(index * PAGE_SIZE, &mut value).unwrap();
    u64::from_le_bytes(value)
}

pub(super) fn publish(r: &Registry, count: usize) {
    let store = r.require::<Arc<dyn ObjectStore>>();
    let clock = r.require::<Arc<dyn Clock>>();
    let (mut rev, original) = initial(store.as_ref(), count);
    let _ = timing::finish();
    timing::start(16384);
    let at = count / 2;
    let start = clock.now_ns();
    let (_keep, metrics) = replace(store.as_ref(), &mut rev, &original, at, 1);
    value("publish_one_ns", clock.now_ns() - start);
    value("logical_pages", count as u64);
    value("visited_pages", metrics.visited_pages);
    value("copied_page_bytes", metrics.copied_page_bytes);
    let actual = store.read_pages(&rev).unwrap();
    for index in [0, at, count - 1] {
        assert_eq!(word(&original.pages, index), 0);
        assert_eq!(word(&actual.pages, index), u64::from(index == at));
    }
}

pub(super) fn manifest(r: &Registry, count: usize) {
    const PAGES: usize = 8;
    let store = r.require::<Arc<dyn ObjectStore>>();
    let clock = r.require::<Arc<dyn Clock>>();
    let (mut revision, mut data) = initial(store.as_ref(), PAGES);
    let first = revision.version;
    let _ = timing::finish();
    for n in 1..=count {
        data = replace(store.as_ref(), &mut revision, &data, n % PAGES, n as u64).0;
    }
    assert_eq!(revision.version, first + count as u64);
    assert_eq!(
        store.latest_version(&revision.id).unwrap(),
        revision.version
    );
    let start = clock.now_ns();
    let actual = store.read_pages(&revision).unwrap();
    value("version_read_ns", clock.now_ns() - start);
    assert_eq!(actual.pages.len(), PAGES * PAGE_SIZE);
    for index in 0..PAGES {
        let last = count - (count + PAGES - index) % PAGES;
        assert_eq!(word(&actual.pages, index), last as u64);
    }
    value("manifest_commits", count as u64);
}
