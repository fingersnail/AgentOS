use alloc::{collections::BTreeMap, sync::Arc};
use iface_environment::Slot;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct WaitingPaths(Option<Arc<Index>>);

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Index {
    paths: BTreeMap<Arc<str>, Slot>,
    slots: BTreeMap<Slot, (Arc<str>, Option<u16>)>,
}

impl WaitingPaths {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    pub(crate) fn slot(&self, path: &str) -> Option<Slot> {
        self.0.as_ref()?.paths.get(path).copied()
    }

    pub(crate) fn path(&self, slot: Slot) -> Option<&str> {
        Some(self.0.as_ref()?.slots.get(&slot)?.0.as_ref())
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (Slot, &str, Option<u16>)> {
        self.0.iter().flat_map(|index| &index.slots)
            .map(|(&slot, (path, mode))| (slot, path.as_ref(), *mode))
    }

    pub(crate) fn insert(&mut self, slot: Slot, path: &str, mode: Option<u16>) {
        let index = Arc::make_mut(self.0.get_or_insert_with(Arc::default));
        let path: Arc<str> = path.into();
        index.paths.insert(path.clone(), slot);
        index.slots.insert(slot, (path, mode));
    }

    pub(crate) fn request_mode(&mut self, slot: Slot, mode: u16) {
        let index = self.0.as_mut().expect("registered open");
        if index.slots[&slot].1.is_none() {
            Arc::make_mut(index).slots.get_mut(&slot).unwrap().1 = Some(mode);
        }
    }

    pub(crate) fn take(&mut self, slot: Slot) -> Option<(Arc<str>, Option<u16>)> {
        let shared = self.0.as_mut()?;
        if !shared.slots.contains_key(&slot) {
            return None;
        }
        let index = Arc::make_mut(shared);
        let (path, mode) = index.slots.remove(&slot).unwrap();
        index.paths.remove(&path);
        if index.slots.is_empty() {
            self.0 = None;
        }
        Some((path, mode))
    }
}
