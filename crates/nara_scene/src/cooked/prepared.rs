use super::*;
use nara_ecs::{Bundle, bevy_ecs::bundle::NoBundleEffect};
#[cfg(feature = "runtime")]
use nara_reflect::{SchemaPropertyError, SchemaPropertyValues};
#[cfg(feature = "runtime")]
use nara_scene_data::AnimationTargetScope;

/// The native component values and hierarchy decoded from a cooked scene.
pub struct PreparedScene<'a> {
    pub(super) columns: Vec<Box<dyn registry::ReadyColumn>>,
    pub(super) skipped: SkippedColumns,
    pub(super) entities: Cow<'a, [EntityRow]>,
    pub(super) by_id: Option<BTreeMap<EntityUuid, usize>>,
    pub(super) animation_targets: Arc<AnimationTargetBindings>,
    pub(super) implicit_origin_roots: Option<(crate::WorldOriginOffset3d, Vec<usize>)>,
}

impl PreparedScene<'_> {
    /// Converts this prepared scene into an owned `'static` value suitable for incremental
    /// off-world preparation and deferred atomic publish.
    #[must_use]
    pub fn into_owned(self) -> PreparedScene<'static> {
        PreparedScene {
            columns: self.columns,
            skipped: self.skipped,
            entities: Cow::Owned(self.entities.into_owned()),
            by_id: self.by_id,
            animation_targets: self.animation_targets,
            implicit_origin_roots: self.implicit_origin_roots,
        }
    }

    /// Filters out every entity whose UUID is in `suppressed_roots` together with its entire
    /// descendant subtree, densely remapping all column slots, `ChildOf` parent indices, skipped
    /// component metadata, and animation target bindings so zero suppressed entities are ever
    /// spawned into the ECS world. Returns the total number of removed rows.
    #[cfg(feature = "runtime")]
    pub fn filter_suppressed_rows(&mut self, suppressed_roots: &BTreeSet<EntityUuid>) -> usize {
        if suppressed_roots.is_empty() || self.entities.is_empty() {
            return 0;
        }
        let keep = surviving_keep_mask(&self.entities, suppressed_roots);
        let removed = keep.iter().filter(|&&kept| !kept).count();
        if removed == 0 {
            return 0;
        }
        self.retain_slot_mask(&keep, None);
        removed
    }

    #[cfg(feature = "runtime")]
    pub(super) fn retain_slot_mask(&mut self, keep: &[bool], promote_to_root: Option<usize>) {
        debug_assert_eq!(keep.len(), self.entities.len());
        let mut remap = vec![None; self.entities.len()];
        let mut surviving = Vec::with_capacity(self.entities.len());
        for (old_slot, row) in self.entities.iter().enumerate() {
            if keep[old_slot] {
                let new_slot = surviving.len();
                remap[old_slot] = Some(new_slot);
                surviving.push(*row);
            }
        }
        for (old_slot, new_slot) in remap.iter().enumerate() {
            let Some(new_slot) = *new_slot else {
                continue;
            };
            surviving[new_slot].parent = if promote_to_root == Some(old_slot) {
                None
            } else {
                self.entities[old_slot]
                    .parent
                    .and_then(|old_parent| remap[old_parent])
            };
        }
        for column in &mut self.columns {
            column.remap_rows(&remap);
        }
        let mut remapped_skipped = BTreeMap::new();
        let mut type_counts: BTreeMap<u64, usize> = BTreeMap::new();
        for (old_slot, types) in std::mem::take(&mut self.skipped.rows) {
            if let Some(new_slot) = remap[old_slot] {
                for &type_hash in &types {
                    *type_counts.entry(type_hash).or_insert(0) += 1;
                }
                remapped_skipped.insert(new_slot, types);
            }
        }
        self.skipped.rows = remapped_skipped;
        self.skipped.summary.retain_mut(|summary| {
            let count = type_counts.get(&summary.type_hash).copied().unwrap_or(0);
            summary.row_count = count;
            count > 0
        });
        let surviving_ids: BTreeSet<EntityUuid> = surviving.iter().map(|row| row.id).collect();
        self.animation_targets = Arc::new(filter_animation_targets(
            &self.animation_targets,
            &surviving_ids,
        ));
        if self.by_id.is_some() {
            self.by_id = Some(
                surviving
                    .iter()
                    .enumerate()
                    .map(|(slot, row)| (row.id, slot))
                    .collect(),
            );
        }
        self.entities = Cow::Owned(surviving);
        self.implicit_origin_roots = None;
    }

    /// Validates origin-domain invariants against `world` and `parent` without shifting
    /// transforms, allowing callers to validate before `PrePublish` and apply the live
    /// [`WorldOriginOffset3d`] atomically at commit time.
    #[cfg(feature = "runtime")]
    pub(crate) fn validate_origin_domains(
        &mut self,
        world: &mut World,
        parent: Option<Entity>,
        extra: Option<(usize, &[nara_ecs::bevy_ecs::component::ComponentId])>,
    ) -> Result<(), CookedSceneError> {
        let previous = self.implicit_origin_roots.take();
        let result = self.prepare_origin(world, parent, None, extra);
        self.implicit_origin_roots = previous;
        result
    }

    pub(super) fn remap_identities(&mut self, remap: &PrefabRemap) {
        self.by_id = Some(
            self.entities
                .to_mut()
                .iter_mut()
                .enumerate()
                .map(|(slot, row)| {
                    row.id = remap.ids[&row.id];
                    (row.id, slot)
                })
                .collect(),
        );
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn expected_components(&self) -> Vec<(EntityUuid, std::any::TypeId)> {
        let mut expected = Vec::new();
        for column in &self.columns {
            column.visit_components(&mut |slot, ty| expected.push((self.entities[slot].id, ty)));
        }
        expected.extend(
            self.animation_targets
                .players()
                .keys()
                .map(|&owner| (owner, std::any::TypeId::of::<AnimationTargetScope>())),
        );
        expected
    }

    #[must_use]
    pub fn skipped_components(&self) -> &[SkippedComponent] {
        &self.skipped.summary
    }

    /// Visits rows in wire slot order. NSCN rows are sorted by UUID.
    pub fn rows(&self) -> impl ExactSizeIterator<Item = PreparedSceneRow<'_>> {
        (0..self.entities.len()).map(move |index| PreparedSceneRow { scene: self, index })
    }

    /// Looks up a stored row by its final scene UUID.
    #[must_use]
    pub fn row(&self, id: EntityUuid) -> Option<PreparedSceneRow<'_>> {
        let index = match &self.by_id {
            Some(by_id) => *by_id.get(&id)?,
            None => self.entities.binary_search_by_key(&id, |row| row.id).ok()?,
        };
        Some(PreparedSceneRow { scene: self, index })
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn prepare_overrides(
        &mut self,
        registry: &CookedRegistry,
        types: &[std::any::TypeId],
    ) -> Result<(), CookedSceneError> {
        for &ty in types {
            if let Some(column) = registry.empty_column(ty)?
                && !self
                    .columns
                    .iter()
                    .any(|c| c.component_id() == column.component_id())
            {
                self.columns.push(column);
            }
        }
        Ok(())
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn immediate_products(
        &self,
        registry: &CookedRegistry,
    ) -> Result<BTreeSet<AssetProductRef>, CookedSceneError> {
        let mut products = BTreeSet::new();
        for column in &self.columns {
            column.collect_products(registry, &mut products)?;
        }
        Ok(products)
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn override_component<T: Component>(
        &mut self,
        slot: usize,
        component: T,
    ) -> Result<(), T> {
        let Some(rows) = self
            .columns
            .iter_mut()
            .find_map(|column| column.typed_rows_mut::<T>())
        else {
            return Err(component);
        };
        match rows.binary_search_by_key(&slot, |row| row.0) {
            Ok(index) => rows[index].1 = component,
            Err(index) => rows.insert(index, (slot, component)),
        }
        Ok(())
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn set_transform_rows(
        &mut self,
        mut updates: Vec<(usize, crate::spatial::Transform)>,
    ) {
        if updates.is_empty() {
            return;
        }
        if self
            .columns
            .iter()
            .any(|column| column.typed_rows::<crate::spatial::Transform>().is_some())
        {
            for (slot, transform) in updates {
                let _ = self.override_component(slot, transform);
            }
        } else {
            // Keep the last update per slot, matching the existing-column path.
            updates.reverse();
            updates.sort_by_key(|row| row.0);
            updates.dedup_by_key(|row| row.0);
            self.columns.push(Box::new(registry::TypedColumn(updates)));
        }
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn map_root_components<T: nara_ecs::Component + nara_reflect::Schema>(
        &mut self,
        mut map: impl FnMut(Option<T>) -> T,
    ) {
        let mut new_column = registry::TypedColumn::<T>(Vec::new());
        let rows = self
            .columns
            .iter_mut()
            .find_map(|column| column.typed_rows_mut::<T>())
            .unwrap_or(&mut new_column.0);
        let mut existing = std::mem::take(rows).into_iter().peekable();
        rows.extend(self.entities.iter().enumerate().filter_map(|(slot, row)| {
            let value = existing.next_if(|(index, _)| *index == slot);
            if row.parent.is_none() {
                Some((slot, map(value.map(|(_, component)| component))))
            } else {
                value
            }
        }));
        if !new_column.0.is_empty() {
            self.columns.push(Box::new(new_column));
        }
    }

    /// Returns `(is_spatial, is_origin_exempt)` for `slot`, accounting for both directly stored
    /// columns and Bevy required components registered on `world` (matching `prepare_origin`).
    #[cfg(feature = "runtime")]
    pub(crate) fn slot_origin_flags(&self, world: &mut World, slot: usize) -> (bool, bool) {
        use crate::spatial::{OriginExempt, Transform};

        let transform_id = world.register_component::<Transform>();
        let exempt_id = world.register_component::<OriginExempt>();
        let mut spatial = false;
        let mut exempt = false;
        for column in &self.columns {
            let id = column.register_component(world);
            let required = world.get_required_components_by_id(id);
            let has = |wanted| {
                id == wanted || required.is_some_and(|set| set.iter_ids().any(|rid| rid == wanted))
            };
            let col_spatial = has(transform_id);
            let col_exempt = has(exempt_id);
            if !col_spatial && !col_exempt {
                continue;
            }
            column.visit_components(&mut |row_slot, _| {
                if row_slot == slot {
                    spatial |= col_spatial;
                    exempt |= col_exempt;
                }
            });
        }
        (spatial, exempt)
    }

    pub(crate) fn prepare_origin(
        &mut self,
        world: &mut World,
        parent: Option<Entity>,
        origin: Option<crate::WorldOriginOffset3d>,
        extra: Option<(usize, &[nara_ecs::bevy_ecs::component::ComponentId])>,
    ) -> Result<(), CookedSceneError> {
        use crate::spatial::{OriginExempt, Transform, hierarchy_into};

        let transform_id = world.register_component::<Transform>();
        let exempt_id = world.register_component::<OriginExempt>();
        let mut flags = vec![(false, false); self.entities.len()];
        // Columns register their requirements before analysis. Conserve the scene's sparse rows.
        let ids: Vec<_> = self
            .columns
            .iter()
            .map(|column| column.register_component(world))
            .collect();
        let mut mark = |slot: usize, id| {
            let required = world.get_required_components_by_id(id);
            let has = |wanted| {
                id == wanted || required.is_some_and(|set| set.iter_ids().any(|id| id == wanted))
            };
            flags[slot].0 |= has(transform_id);
            flags[slot].1 |= has(exempt_id);
        };
        for (column, id) in self.columns.iter().zip(ids) {
            column.visit_components(&mut |slot, _| mark(slot, id));
        }
        if let Some((slot, components)) = extra {
            for &id in components {
                mark(slot, id);
            }
        }
        if parent.is_none() && origin.is_none() && !flags.iter().any(|&(_, exempt)| exempt) {
            return Ok(());
        }

        let mut outside = (false, false);
        if let Some(parent) = parent {
            let mut ancestry = Vec::new();
            if !hierarchy_into(world, parent, &mut ancestry) {
                return Err(CookedSceneError::Format(
                    "invalid scene attachment hierarchy",
                ));
            }
            for entity in ancestry.into_iter().rev() {
                let marked = world.get::<OriginExempt>(entity).is_some();
                if marked && outside.0 && !outside.1 {
                    return Err(CookedSceneError::Format("invalid parent origin domain"));
                }
                outside.1 |= marked;
                outside.0 |= world.get::<Transform>(entity).is_some();
            }
        }
        let mut published = vec![None; self.entities.len()];
        let mut path = Vec::new();
        let mut roots = Vec::new();
        for slot in 0..self.entities.len() {
            let mut cursor = Some(slot);
            let mut inherited = loop {
                let Some(ancestor) = cursor else {
                    break outside;
                };
                if let Some(state) = published[ancestor] {
                    break state;
                }
                path.push(ancestor);
                cursor = self.entities[ancestor].parent;
            };
            for ancestor in path.drain(..).rev() {
                let (spatial, exempt) = flags[ancestor];
                if exempt && inherited.0 && !inherited.1 {
                    return Err(CookedSceneError::OriginDomainConflict(
                        self.entities[ancestor].id,
                    ));
                }
                inherited.1 |= exempt;
                if spatial && !inherited.0 && !inherited.1 {
                    roots.push(ancestor);
                }
                inherited.0 |= spatial;
                published[ancestor] = Some(inherited);
            }
        }
        if let Some(origin) = origin {
            roots.sort_unstable();
            if let Some(rows) = self
                .columns
                .iter_mut()
                .find_map(|column| column.typed_rows_mut::<Transform>())
            {
                roots.retain(|slot| match rows.binary_search_by_key(slot, |row| row.0) {
                    Ok(index) => {
                        rebase_translation(&mut rows[index].1, origin);
                        false
                    }
                    Err(_) => true,
                });
            }
            self.implicit_origin_roots = Some((origin, roots));
        }
        Ok(())
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn component_rows<T: Component>(&self) -> impl Iterator<Item = (EntityUuid, &T)> {
        self.columns
            .iter()
            .filter_map(|column| column.typed_rows::<T>())
            .flatten()
            .map(|(index, component)| (self.entities[*index].id, component))
    }

    pub(crate) fn spawn<B: Bundle<Effect: NoBundleEffect>>(
        self,
        world: &mut World,
        bundle: impl FnMut(EntityUuid) -> B,
    ) -> BTreeMap<EntityUuid, Entity> {
        self.spawn_with(world, None, bundle, |_, _| {})
    }

    pub(crate) fn spawn_with<B: Bundle<Effect: NoBundleEffect>>(
        self,
        world: &mut World,
        parent: Option<Entity>,
        mut bundle: impl FnMut(EntityUuid) -> B,
        initialize: impl FnOnce(&mut World, &[Entity]),
    ) -> BTreeMap<EntityUuid, Entity> {
        let spawned: Vec<_> = (0..self.entities.len())
            .map(|_| world.spawn_empty().id())
            .collect();
        world.insert_batch(self.entities.iter().enumerate().map(|(slot, row)| {
            (
                spawned[slot],
                (crate::EntityIdentity(row.id), bundle(row.id)),
            )
        }));
        world.insert_batch(self.entities.iter().enumerate().filter_map(|(index, row)| {
            row.parent
                .map(|slot| spawned[slot])
                .or(parent)
                .map(|parent| (spawned[index], ChildOf(parent)))
        }));
        initialize(world, &spawned);
        #[cfg(feature = "runtime")]
        if !self.animation_targets.is_empty() {
            world.insert_batch(
                self.entities
                    .iter()
                    .zip(&spawned)
                    .filter(|(row, _)| self.animation_targets.players().contains_key(&row.id))
                    .map(|(row, &entity)| {
                        (
                            entity,
                            AnimationTargetScope::new(Arc::clone(&self.animation_targets), row.id),
                        )
                    }),
            );
        }
        #[cfg(feature = "runtime")]
        world.insert_batch(
            self.skipped
                .rows
                .into_iter()
                .map(|(index, types)| (spawned[index], SkippedComponentTypes(types))),
        );
        for column in self.columns {
            column.insert(world, &spawned);
        }
        if let Some((origin, roots)) = self.implicit_origin_roots {
            for slot in roots {
                if let Some(mut transform) =
                    world.get_mut::<crate::spatial::Transform>(spawned[slot])
                {
                    rebase_translation(&mut transform, origin);
                }
            }
        }
        self.entities
            .iter()
            .map(|row| row.id)
            .zip(spawned)
            .collect()
    }
}

pub(crate) fn validate_live_origin_domains(
    world: &World,
    entities: &BTreeMap<EntityUuid, Entity>,
    parent: Option<Entity>,
) -> Result<(), CookedSceneError> {
    use crate::spatial::{OriginExempt, has_valid_origin_domain};

    if parent.is_some_and(|parent| !has_valid_origin_domain(world, parent)) {
        return Err(CookedSceneError::Format("invalid parent origin domain"));
    }
    for (&uuid, &entity) in entities {
        if world.get::<OriginExempt>(entity).is_some() && !has_valid_origin_domain(world, entity) {
            return Err(CookedSceneError::OriginDomainConflict(uuid));
        }
    }
    Ok(())
}

fn rebase_translation(
    transform: &mut crate::spatial::Transform,
    origin: crate::WorldOriginOffset3d,
) {
    transform.translation =
        origin.world_f64_to_local(transform.translation.to_array().map(f64::from));
}

/// A read-only view of one decoded entity before it is inserted into a world.
pub struct PreparedSceneRow<'a> {
    scene: &'a PreparedScene<'a>,
    index: usize,
}

impl<'a> PreparedSceneRow<'a> {
    #[cfg(feature = "runtime")]
    /// Returns whether preparation skipped the component on this row.
    #[must_use]
    pub fn skipped_component(&self, component: &ComponentTypeId) -> bool {
        self.scene
            .skipped
            .rows
            .get(&self.index)
            .is_some_and(|types| {
                types
                    .binary_search(&wire::type_hash(component.as_str()))
                    .is_ok()
            })
    }

    #[must_use]
    pub fn id(&self) -> EntityUuid {
        self.scene.entities[self.index].id
    }

    #[must_use]
    pub fn parent(&self) -> Option<EntityUuid> {
        self.scene.entities[self.index]
            .parent
            .map(|index| self.scene.entities[index].id)
    }

    /// Resolves a track target relative to the author of the animation reference on this row.
    #[must_use]
    pub fn resolve_animation_target(&self, authored: EntityUuid) -> EntityUuid {
        self.scene.animation_targets.resolve(self.id(), authored)
    }

    #[cfg(feature = "runtime")]
    /// Accesses the native field codec of a component stored in this row.
    pub fn schema_properties(
        &self,
        component: &ComponentTypeId,
    ) -> Result<&'a dyn SchemaPropertyValues, SchemaPropertyError> {
        self.scene
            .columns
            .iter()
            .find(|column| column.component_id() == component.as_str())
            .ok_or_else(|| SchemaPropertyError::MissingSchema(component.clone()))?
            .schema_properties(self.index)
    }

    /// Returns a stored component value. Bevy inserts required components during spawning.
    #[must_use]
    pub fn get<T: Component>(&self) -> Option<&'a T> {
        let rows = self
            .scene
            .columns
            .iter()
            .find_map(|column| column.typed_rows::<T>())?;
        let index = rows
            .binary_search_by_key(&self.index, |(index, _)| *index)
            .ok()?;
        Some(&rows[index].1)
    }
}
