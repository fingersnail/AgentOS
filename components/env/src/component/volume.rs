//! Writable captures keep the same private object after a slot is edited.
//! Untouched files on the immutable tool medium can share their source across trials.
use super::*;

impl<L: Locked<EnvironmentState> + Send + Sync + 'static> EnvironmentComponent<L> {
    pub(super) fn capture_volume_targets(
        &self,
        env: &ObjectId,
        sources: &BTreeSet<ObjectId>,
        mapped_epoch: Option<u64>,
    ) -> Result<BTreeMap<ObjectId, ObjectId>, EnvironmentError> {
        if sources.is_empty() {
            return Ok(BTreeMap::new());
        }
        let resolved = self.with_table(env, |table, _| {
            table.check_volume_capture(sources, mapped_epoch)?;
            if !table.redirects_pins() {
                return Ok(None);
            }
            let selected: BTreeMap<_, _> = sources.iter().filter_map(|source| {
                let target = table.effective_object(source)?;
                (target != source).then(|| (source.clone(), target.clone()))
            }).collect();
            Ok(Some(selected))
        })?;
        let Some(mut resolved) = resolved else { return Ok(BTreeMap::new()) };
        if resolved.len() == sources.len() {
            return Ok(resolved);
        }
        let objects = self.services.objects.as_ref();
        let mut prepared = BTreeMap::new();
        for source in sources.iter().filter(|source| !resolved.contains_key(*source)) {
            match region::pin_latest(objects, source) {
                Ok(copy) => { prepared.insert(source.clone(), copy); }
                Err(error) => {
                    region::discard_copies(objects, prepared.values())?;
                    return Err(error);
                }
            }
        }
        let owned = prepared.values().cloned().collect();
        if let Err(error) = self.own_private_set(env, &owned, true) {
            region::discard_copies(objects, prepared.values())?;
            return Err(error);
        }
        // Another caller may have acquired the same file while the objects
        // were pinned outside the table lock. Return its winner to both callers.
        let result = self.with_table(env, |table, _| {
            table.check_volume_capture(sources, mapped_epoch)?;
            let installed = table.publish_volume_copies(&prepared);
            for source in prepared.keys() {
                resolved.insert(source.clone(), table.effective_object(source).unwrap().clone());
            }
            Ok(installed)
        });
        let surplus: BTreeSet<_> = prepared.iter().filter(|(source, _)|
            !result.as_ref().is_ok_and(|installed| installed.contains_key(*source))
        ).map(|(_, id)| id.clone()).collect();
        if !surplus.is_empty() {
            match self.own_private_set(env, &surplus, false) {
                Ok(()) | Err(EnvironmentError::Unknown) => {}
                Err(error) => return Err(error),
            }
            for id in surplus {
                match objects.delete(&id) {
                    Ok(()) | Err(ObjectError::NotFound) => {}
                    Err(error) => return Err(region::object_error(error)),
                }
            }
        }
        result?;
        Ok(resolved)
    }

    pub(super) fn capture_regions<'a>(
        &self, env: &ObjectId, regions: impl Iterator<Item = &'a mut Region>, mapped_epoch: Option<u64>,
    ) -> Result<(), EnvironmentError> {
        let regions: Vec<_> = regions.filter(|r| r.object.kind == iface_environment::TOOL_VOLUME_FILE_KIND).collect();
        let sources = regions.iter().map(|r| r.object.clone()).collect();
        let targets = self.capture_volume_targets(env, &sources, mapped_epoch)?;
        for region in regions {
            if let Some(id) = targets.get(&region.object) {
                region.object = id.clone();
            }
        }
        Ok(())
    }

    pub(super) fn capture_bindings<'a>(
        &self, env: &ObjectId, bindings: impl IntoIterator<Item = &'a mut Binding>,
    ) -> Result<(), EnvironmentError> {
        self.capture_regions(env, bindings.into_iter().filter_map(|binding| match &mut binding.target {
            Target::Region(region) => Some(region),
            _ => None,
        }), None)
    }

    pub(super) fn capture_entry(
        &self, env: &ObjectId, mut entry: iface_environment::FileEntry,
    ) -> Result<iface_environment::FileEntry, EnvironmentError> {
        if let iface_environment::FileEntry::File(binding) = &mut entry {
            self.capture_bindings(env, core::iter::once(binding))?;
        }
        Ok(entry)
    }
}
