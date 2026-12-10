//! A dormant credential owns an immutable view. Only an entered read excludes a writer.
use super::{Manager, Registry};
use alloc::{boxed::Box, collections::BTreeMap, sync::Arc};
use core::sync::atomic::{AtomicUsize, Ordering};
use iface_object::{
    BytePin, ObjectError, ObjectId, ObjectVersion, RegionLease, RegionPage, RegionPages,
    RegionReadCredential, Version, VersionHandle,
};
use iface_platform::Locked;

pub(crate) struct ReadGate {
    pub(crate) holder: ObjectId,
    pub(crate) version: Version,
    // Low bit closes admission. Each entered read adds two.
    state: AtomicUsize,
}

impl ReadGate {
    pub(crate) fn open(&self) -> bool {
        self.state.load(Ordering::Acquire) & 1 == 0
    }
    pub(crate) fn active(&self) -> bool {
        self.state.load(Ordering::Acquire) >= 2
    }
    /// True when no read won admission before this revocation.
    pub(crate) fn close(&self) -> bool {
        self.state.fetch_or(1, Ordering::AcqRel) < 2
    }
    fn enter(&self) -> bool {
        self.state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                if state & 1 != 0 {
                    None
                } else {
                    state.checked_add(2)
                }
            })
            .is_ok()
    }
}

pub(super) struct Registration<L: Locked<Registry>> {
    manager: Arc<Manager<L>>,
    target: ObjectId,
    pub(super) gate: Arc<ReadGate>,
}

impl<L: Locked<Registry>> Registration<L> {
    pub(super) fn new(manager: Arc<Manager<L>>, pin: &BytePin, holder: &ObjectId) -> Self {
        Self {
            manager,
            target: pin.target.id.clone(),
            gate: Arc::new(ReadGate {
                holder: holder.clone(),
                version: pin.target.version,
                state: AtomicUsize::new(0),
            }),
        }
    }

    fn forget(&self) {
        let next = self
            .manager
            .registry
            .with(|r| r.borrowed.forget_read(&self.target, &self.gate));
        if let Some(wake) = next {
            wake();
        }
    }

    fn revoke(&self) {
        if self.gate.state.fetch_or(1, Ordering::AcqRel) == 0 {
            self.forget();
        }
    }

    pub(super) fn credential(
        self,
        pin: BytePin,
        version: VersionHandle,
        pages: RegionPages,
    ) -> Box<dyn RegionReadCredential>
    where
        L: Send + Sync + 'static,
    {
        Box::new(Credential(Arc::new(Snapshot {
            reg: self,
            pin,
            _version: version,
            pages,
        })))
    }
}

impl<L: Locked<Registry>> Drop for Registration<L> {
    fn drop(&mut self) {
        self.revoke();
    }
}

struct Snapshot<L: Locked<Registry>> {
    reg: Registration<L>,
    pin: BytePin,
    _version: VersionHandle,
    pages: RegionPages,
}

struct Credential<L: Locked<Registry>>(Arc<Snapshot<L>>);

impl<L: Locked<Registry> + Send + Sync + 'static> RegionReadCredential for Credential<L> {
    fn revoke(&self) {
        self.0.reg.revoke();
    }
}

impl<L: Locked<Registry>> Drop for Credential<L> {
    fn drop(&mut self) {
        self.0.reg.revoke();
    }
}

pub(crate) fn reuse<L: Locked<Registry> + Send + Sync + 'static>(
    manager: &Arc<Manager<L>>,
    pin: &BytePin,
    holder: &ObjectId,
    cache: &mut Option<Box<dyn RegionReadCredential>>,
) -> Option<Box<dyn RegionLease>> {
    if let Some(c) = cache
        .as_deref()
        .and_then(|c| (c as &dyn core::any::Any).downcast_ref::<Credential<L>>())
    {
        let data = &c.0;
        if Arc::ptr_eq(manager, &data.reg.manager)
            && data.reg.gate.holder == *holder
            && data.pin == *pin
            && data.reg.gate.enter()
        {
            return Some(Box::new(Entered(data.clone())));
        }
    }
    if let Some(old) = cache.take() {
        old.revoke();
    }
    None
}

struct Entered<L: Locked<Registry>>(Arc<Snapshot<L>>);

impl<L: Locked<Registry> + Send + Sync> RegionLease for Entered<L> {
    fn revision(&self) -> &ObjectVersion {
        &self.0.pin.target
    }
    fn view(&self) -> &RegionPages {
        &self.0.pages
    }
    fn commit(
        &mut self,
        written: &BTreeMap<usize, Arc<RegionPage>>,
    ) -> Result<Version, ObjectError> {
        if written.is_empty() {
            Ok(self.revision().version)
        } else {
            Err(ObjectError::Unsupported)
        }
    }
}

impl<L: Locked<Registry>> Drop for Entered<L> {
    fn drop(&mut self) {
        if self.0.reg.gate.state.fetch_sub(2, Ordering::AcqRel) == 3 {
            self.0.reg.forget();
        }
    }
}
