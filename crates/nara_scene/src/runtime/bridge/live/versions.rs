use super::*;
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct FieldVersionKey {
    pub(super) target: LiveEntityAddress,
    pub(super) component: ComponentTypeId,
    pub(super) path: ComponentFieldPath,
}

// The live receipt resource is scoped out during reliable writes. Keep the counters
// available to both that path and ordinary runtime batches in the same world.
#[derive(Default, Resource)]
pub(super) struct FieldVersions {
    pub(super) by_target: BTreeMap<LiveEntityAddress, BTreeMap<FieldVersionKey, u64>>,
    pub(super) count: usize,
    exhausted: bool,
}

impl FieldVersions {
    fn discard(&mut self, target: LiveEntityAddress) {
        if let Some(fields) = self.by_target.remove(&target) {
            self.count -= fields.len();
        }
    }
}

pub(crate) fn discard_address(
    world: &mut nara_ecs::bevy_ecs::world::DeferredWorld,
    target: LiveEntityAddress,
) {
    if let Some(mut versions) = world.get_resource_mut::<FieldVersions>() {
        versions.discard(target);
    }
}

pub(crate) fn retire_instance(world: &mut World, instance: SceneInstanceId) {
    if let Some(mut versions) = world.get_resource_mut::<FieldVersions>() {
        versions
            .by_target
            .retain(|target, _| target.instance != instance);
        versions.count = versions.by_target.values().map(BTreeMap::len).sum();
    }
}

/// Returns the session's version for this field, including enclosing and nested writes.
/// Fields without a live version history start at zero.
pub fn live_field_version(
    world: &World,
    target: LiveEntityAddress,
    component: &ComponentTypeId,
    path: &ComponentFieldPath,
) -> u64 {
    FieldVersionKey {
        target,
        component: component.clone(),
        path: path.clone(),
    }
    .version(world)
}

impl FieldVersionKey {
    pub(super) fn version(&self, world: &World) -> u64 {
        let Some(store) = world.get_resource::<FieldVersions>() else {
            return 0;
        };
        if store.exhausted {
            return u64::MAX;
        }
        let Some(versions) = store.by_target.get(&self.target) else {
            return 0;
        };
        // A parent write replaces its children, and a nested edit changes the
        // enclosing value. Sibling fields keep independent versions.
        let segments = self.path.segments();
        let mut version = versions
            .range(self.clone()..)
            .take_while(|(key, _)| {
                key.target == self.target
                    && key.component == self.component
                    && key.path.segments().starts_with(segments)
            })
            .fold(0_u64, |sum, (_, count)| sum.saturating_add(*count));
        for depth in 0..segments.len() {
            let parent = Self {
                target: self.target,
                component: self.component.clone(),
                path: ComponentFieldPath::new(segments[..depth].iter().cloned()),
            };
            if let Some(count) = versions.get(&parent) {
                version = version.saturating_add(*count);
            }
        }
        version
    }

    pub(super) fn check(
        &self,
        world: &World,
        expected_version: Option<u64>,
        expected_value: Option<&ComponentValue>,
    ) -> Result<(), LiveWriteError> {
        if expected_version
            .is_some_and(|expected| expected == u64::MAX || expected != self.version(world))
        {
            return Err(LiveWriteError::StaleFieldVersion);
        }
        if let Some(expected) = expected_value
            && !same_representation(
                &read_field(
                    world,
                    resolve(world, self.target)?,
                    &self.component,
                    &self.path,
                )?,
                expected,
            )
        {
            return Err(LiveWriteError::ExpectedValueMismatch);
        }
        Ok(())
    }
}

pub(in super::super) fn record_field_write(
    world: &mut World,
    target: LiveEntityAddress,
    component: ComponentTypeId,
    path: ComponentFieldPath,
) {
    if let Some(mut versions) = world.get_resource_mut::<FieldVersions>() {
        if versions.exhausted {
            return;
        }
        let key = FieldVersionKey {
            target,
            component,
            path,
        };
        if let Some(version) = versions
            .by_target
            .get_mut(&target)
            .and_then(|fields| fields.get_mut(&key))
        {
            *version = version.saturating_add(1);
        } else if versions.count < JOURNAL_CAPACITY * wire::MAX_WIRE_OPERATIONS {
            versions.by_target.entry(target).or_default().insert(key, 1);
            versions.count += 1;
        } else {
            // Evicting a live key back to zero permits ABA. Fail closed on all version
            // fences and reverts until the host issues a fresh session epoch.
            *versions = FieldVersions {
                exhausted: true,
                ..Default::default()
            };
        }
    }
}

pub(in super::super) fn record_transform_writes(
    world: &mut World,
    targets: &[LiveEntityAddress],
    component: &ComponentTypeId,
    paths: &[ComponentFieldPath],
) {
    if !world.contains_resource::<FieldVersions>() {
        return;
    }
    for &target in targets {
        for path in paths {
            record_field_write(world, target, component.clone(), path.clone());
        }
    }
}
