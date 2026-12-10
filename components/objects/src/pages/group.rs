use super::{Lease, Manager, Registry};
use alloc::{collections::BTreeSet, sync::Arc, vec::Vec};
use iface_object::{
    ByteBacking, ChangeKind, LeaseWrite, ObjectChange, ObjectError, ObjectStore, ObjectVersion,
    PageRecord, PageReplacement, TypeProvider,
};
use iface_platform::Locked;

pub(super) struct Prepared {
    pub(super) slot: usize,
    pub(super) source: ObjectVersion,
    pub(super) target: ObjectVersion,
    pub(super) next: ObjectVersion,
    pub(super) data: PageRecord,
    pub(super) dirty: Vec<usize>,
    pub(super) provider: Arc<dyn TypeProvider>,
}

impl<L: Locked<Registry> + Send + Sync> Manager<L> {
    pub(crate) fn publish_leases(&self, writes: &mut [LeaseWrite<'_>]) -> Result<(), ObjectError>
    where
        Self: 'static,
    {
        let mut leases = Vec::with_capacity(writes.len());
        let mut ids = BTreeSet::new();
        for w in writes {
            let lease = w
                .lease
                .group_member()
                .and_then(|member| member.downcast_mut::<Lease<L>>())
                .filter(|l| core::ptr::eq(l.manager.as_ref(), self))
                .ok_or(ObjectError::Unsupported)?;
            if lease.grown || !w.pages.is_empty() {
                if !ids.insert(lease.pin.target.id.clone()) {
                    return Err(ObjectError::InvalidData);
                }
                leases.push((lease, w.pages));
            }
        }
        if leases.is_empty() {
            return Ok(());
        }
        if let [(lease, pages)] = leases.as_mut_slice() {
            return iface_object::RegionLease::commit(*lease, pages).map(|_| ());
        }
        self.mutate(|record| {
            self.ordered_backing(&ids, || {
                let mut prepared = Vec::new();
                for (slot, (lease, pages)) in leases.iter().enumerate() {
                    if !lease.pin.write {
                        return Err(ObjectError::Unsupported);
                    }
                    let target = &lease.pin.target;
                    let version = target
                        .version
                        .checked_add(1)
                        .ok_or(ObjectError::Exhausted)?;
                    prepared.push(Prepared {
                        slot,
                        source: lease.pin.source.clone(),
                        target: target.clone(),
                        next: ObjectVersion {
                            id: target.id.clone(),
                            version,
                        },
                        provider: self.provider(&target.id.kind)?,
                        data: PageRecord {
                            pages: lease.data.pages.replacing(pages)?,
                            references: lease.data.references.clone(),
                        },
                        dirty: lease.dirty_indices(pages),
                    });
                }
                self.stage_lease_group(&prepared, record)?;
                for p in prepared {
                    let (lease, _) = &mut leases[p.slot];
                    lease.pin.source = p.next.clone();
                    lease.pin.target = p.next;
                    lease.data = p.data;
                    lease.grown = false;
                }
                Ok(())
            })
        })
    }

    pub(super) fn stage_lease_group(&self, prepared: &[Prepared], record: &mut dyn FnMut(ObjectChange)) -> Result<(), ObjectError> {
        let mut page_store: Option<Arc<dyn ObjectStore>> = None;
        let mut disk = Vec::new();
        let mut memory = Vec::new();
        for p in prepared {
            match p
                .provider
                .byte_backing(&p.target, &p.source)
                .ok_or(ObjectError::Unsupported)?
            {
                ByteBacking::Stored(store) => {
                    if page_store
                        .as_ref()
                        .is_some_and(|other| !Arc::ptr_eq(other, &store))
                    {
                        return Err(ObjectError::Unsupported);
                    }
                    page_store = Some(store);
                    disk.push(PageReplacement {
                        target: &p.target,
                        source: &p.source,
                        data: &p.data,
                        dirty: &p.dirty,
                    });
                }
                ByteBacking::Volatile(writer) => {
                    memory.push(writer.prepare_page_install(&p.target, &p.data)?);
                }
            }
        }
        // Keep mixed-provider heads hidden until every in-memory install completes.
        self.registry.with(|r| {
            for p in prepared {
                r.publishing.insert(p.next.id.clone(), p.next.version);
            }
        });
        if let Some(store) = &page_store {
            if let Err(error) = store.replace_page_group(&disk) {
                self.registry.with(|r| {
                    for p in prepared {
                        r.publishing.remove(&p.next.id);
                    }
                });
                return Err(error);
            }
        }
        for install in memory {
            install();
        }
        self.registry.with(|r| {
            r.page_group_epoch = r.page_group_epoch.wrapping_add(1);
            for p in prepared {
                r.publishing.remove(&p.next.id);
            }
        });
        for p in prepared {
            self.note_change(p.provider.as_ref(), ChangeKind::Updated, p.next.clone(), record);
        }
        Ok(())
    }
}
