//! Reads a flattened NSCN v1 scene and inserts its typed components into Bevy ECS.
//!
//! Integers are little-endian. The 32-byte header contains `NSCN`, the `u16` version
//! and flags, the `u32` entity and column counts, and a 16-byte schema-set digest. Flags are zero.
//! A `u32` immediate dependency count precedes the sorted 32-byte immediate product references,
//! followed by a `u32` deferred dependency count and disjoint sorted 32-byte deferred product
//! references. Each reference contains the source UUID and the product UUID in byte order, with a
//! nil UUID for the primary product. Entities are sorted by UUID and carry their 16-byte UUID and
//! an `i32` parent index (`-1` for a root).
//! Columns in ascending type-hash order carry a `u64` type hash, 32-byte schema hash, `u32` row
//! count, and `u32` byte length. Each row contains a `u32` entity index, `u32` payload length, and
//! a typed Postcard payload, with rows in ascending entity-index order. Entity names use the
//! built-in `nara.Name` column.
//!
//! Animation target bindings follow the columns. A `u32` scope count precedes each map's
//! `u32` entry count and authored/final UUID pairs. A `u32` player count precedes each owner's
//! UUID, `u32` lookup count, and ordered `u32` scope indices.
//!
//! The type hash uses the first eight bytes of BLAKE3 over `nara.nscn.component-id.v1\0` followed
//! by the UTF-8 component ID. The schema-set digest uses the first 16 bytes of BLAKE3 over
//! `nara.nscn.schema-set.v1\0` followed by each column's type and schema hashes in wire order.

mod prefab;
pub(crate) mod registry;
pub(crate) mod wire;

#[cfg(feature = "runtime")]
use std::collections::BTreeSet;
use std::{borrow::Cow, collections::BTreeMap, sync::Arc};

use nara_asset::AssetProductRef;
use nara_core::EntityUuid;
use nara_ecs::{Bundle, ChildOf, Component, Entity, World, bevy_ecs::bundle::NoBundleEffect};
use nara_reflect::{
    ComponentCodecError, ComponentRegistryError, ComponentSchemaCatalog, ComponentTypeId,
};
use thiserror::Error;

pub use {
    prefab::{CookedPrefab, PreparedPrefab},
    registry::CookedRegistry,
};

use nara_scene_data::AnimationTargetBindings;
#[cfg(feature = "runtime")]
use nara_scene_data::AnimationTargetScope;

#[cfg(feature = "runtime")]
use nara_reflect::{SchemaPropertyError, SchemaPropertyValues};

use prefab::{PrefabPreparation, PrefabRemap};
use wire::{Column, EntityRow, Reader};

/// Controls whether missing component codecs prevent a cooked scene from spawning.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum UnknownComponentPolicy {
    #[default]
    Reject,
    Skip,
}

/// NSCN v1 stores type hashes for columns. Unregistered component names are unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkippedComponent {
    pub type_hash: u64,
    pub row_count: usize,
}

#[derive(Default)]
struct SkippedColumns {
    summary: Vec<SkippedComponent>,
    #[cfg(feature = "runtime")]
    rows: BTreeMap<usize, Vec<u64>>,
}

#[cfg(feature = "runtime")]
#[derive(Component)]
struct SkippedComponentTypes(Vec<u64>);

#[cfg(feature = "runtime")]
/// Returns whether the cooked loader skipped this component on the entity.
#[must_use]
pub fn skipped_component(world: &World, entity: Entity, component: &ComponentTypeId) -> bool {
    world
        .get::<SkippedComponentTypes>(entity)
        .is_some_and(|skipped| {
            skipped
                .0
                .binary_search(&wire::type_hash(component.as_str()))
                .is_ok()
        })
}

/// A structurally validated NSCN scene borrowing its component payloads.
#[derive(Debug)]
pub struct CookedScene<'a> {
    rows: CookedRows<'a>,
}

#[derive(Debug)]
struct CookedRows<'a> {
    assets: Vec<AssetProductRef>,
    deferred_assets: Vec<AssetProductRef>,
    entities: Vec<EntityRow>,
    columns: Vec<Column<'a>>,
    animation_targets: Arc<AnimationTargetBindings>,
}

impl<'a> CookedScene<'a> {
    /// Validates framing, identity tables, hierarchy, column ordering, and the schema-set digest.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, CookedSceneError> {
        let mut reader = Reader::product(bytes)?;
        reader.versioned(wire::MAGIC)?;
        let entity_count = reader.read_u32()? as usize;
        if entity_count > nara_scene_data::prefab_identity::MAX_EXPANDED_ENTITIES {
            return Err(CookedSceneError::Format(
                "scene entity count exceeds the limit",
            ));
        }
        let column_count = reader.read_u32()? as usize;
        let digest = reader.read_array()?;
        let (assets, deferred_assets) = reader.asset_tables()?;
        let entities = reader.entities(entity_count)?;
        Ok(Self {
            rows: CookedRows::parse_tail(
                reader,
                column_count,
                digest,
                assets,
                deferred_assets,
                entities,
            )?,
        })
    }

    #[must_use]
    pub fn asset_dependencies(&self) -> &[AssetProductRef] {
        &self.rows.assets
    }

    #[must_use]
    pub fn deferred_asset_dependencies(&self) -> &[AssetProductRef] {
        &self.rows.deferred_assets
    }

    pub fn all_asset_dependencies(&self) -> impl Iterator<Item = AssetProductRef> + '_ {
        self.rows
            .assets
            .iter()
            .chain(&self.rows.deferred_assets)
            .copied()
    }

    #[must_use]
    pub fn entity_count(&self) -> usize {
        self.rows.entities.len()
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn dependency_columns(
        &self,
        registry: &CookedRegistry,
        wants: impl Fn(&str, std::any::TypeId) -> bool,
    ) -> Result<PreparedScene<'_>, CookedSceneError> {
        let mut columns = Vec::new();
        for column in &self.rows.columns {
            if let Some(decoded) = registry.dependency_column(&self.rows, column, &wants)? {
                columns.push(decoded);
            }
        }
        Ok(PreparedScene {
            columns,
            skipped: SkippedColumns::default(),
            entities: Cow::Borrowed(&self.rows.entities),
            by_id: None,
            animation_targets: Arc::clone(&self.rows.animation_targets),
            implicit_origin_roots: None,
        })
    }

    /// Checks every encoded component's Postcard ABI against an authoring catalog.
    ///
    /// Cook and inspection can check project component columns without loading native Rust code.
    pub fn validate_component_schemas(
        &self,
        catalog: &ComponentSchemaCatalog,
    ) -> Result<(), CookedSceneError> {
        registry::validate_catalog(&self.rows, catalog)
    }

    /// Decodes all component payloads and validates their references before mutating `world`.
    /// After validation, normal Bevy insertion runs registered requirements, hooks, and observers.
    /// The returned map links each stored UUID to its newly spawned entity.
    pub fn instantiate(
        &self,
        world: &mut World,
        registry: &CookedRegistry,
    ) -> Result<BTreeMap<EntityUuid, Entity>, CookedSceneError> {
        let mut prepared = self.prepare(registry)?;
        prepared.prepare_origin(world, None, None, None)?;
        let entities = prepared.spawn(world, |_| ());
        world.flush();
        if let Err(error) = validate_live_origin_domains(world, &entities, None) {
            let spawned: std::collections::HashSet<_> = entities.values().copied().collect();
            for &entity in entities.values() {
                let external: Vec<_> = world
                    .get::<crate::spatial::Children>(entity)
                    .into_iter()
                    .flatten()
                    .copied()
                    .filter(|child| !spawned.contains(child))
                    .collect();
                for child in external {
                    world.entity_mut(child).remove::<ChildOf>();
                }
            }
            for &entity in entities.values() {
                world.despawn(entity);
            }
            return Err(error);
        }
        Ok(entities)
    }

    /// Decodes native columns and validates stored references for inspection before insertion.
    pub fn prepare(
        &self,
        registry: &CookedRegistry,
    ) -> Result<PreparedScene<'_>, CookedSceneError> {
        self.prepare_with_policy(registry, UnknownComponentPolicy::Reject)
    }

    /// Prepares known columns with their usual schema and reference validation.
    pub fn prepare_with_policy(
        &self,
        registry: &CookedRegistry,
        unknown: UnknownComponentPolicy,
    ) -> Result<PreparedScene<'_>, CookedSceneError> {
        self.rows.prepare(registry, unknown, None)
    }

    /// Prepares only the authored subtree rooted at `root_uuid` into an owned
    /// [`PreparedScene<'static>`], detaching `root_uuid` to become a top-level root.
    /// Returns `Ok(None)` when `root_uuid` is not present in this scene.
    #[cfg(feature = "runtime")]
    pub fn prepare_subtree(
        &self,
        registry: &CookedRegistry,
        root_uuid: EntityUuid,
        unknown: UnknownComponentPolicy,
    ) -> Result<Option<PreparedScene<'static>>, CookedSceneError> {
        let Ok(root_slot) = self
            .rows
            .entities
            .binary_search_by_key(&root_uuid, |row| row.id)
        else {
            return Ok(None);
        };
        let keep = subtree_keep_mask(&self.rows.entities, root_slot);
        let mut prepared = self.prepare_with_policy(registry, unknown)?.into_owned();
        prepared.retain_slot_mask(&keep, Some(root_slot));
        Ok(Some(prepared))
    }
}

impl<'a> CookedRows<'a> {
    fn parse_tail(
        mut reader: Reader<'a>,
        column_count: usize,
        digest: [u8; 16],
        assets: Vec<AssetProductRef>,
        deferred_assets: Vec<AssetProductRef>,
        entities: Vec<EntityRow>,
    ) -> Result<Self, CookedSceneError> {
        let columns = reader.columns(column_count, entities.len())?;
        let animation_targets = reader.animation_targets(entities.len())?;
        reader.finish()?;
        if digest
            != wire::schema_digest(
                columns
                    .iter()
                    .map(|column| (column.type_hash, &column.schema_hash)),
            )
        {
            return Err(CookedSceneError::SchemaDigestMismatch);
        }
        let rows = Self {
            assets,
            deferred_assets,
            entities,
            columns,
            animation_targets: Arc::new(animation_targets),
        };
        if !rows
            .animation_targets
            .validate(|owner| rows.contains_entity(owner))
        {
            return Err(CookedSceneError::Format(
                "invalid animation target bindings",
            ));
        }
        Ok(rows)
    }

    fn prepare(
        &self,
        registry: &CookedRegistry,
        unknown: UnknownComponentPolicy,
        prefab: Option<&PrefabPreparation<'_>>,
    ) -> Result<PreparedScene<'_>, CookedSceneError> {
        let mut skipped = SkippedColumns::default();
        let mut prepared = PreparedScene {
            columns: registry.prepare(self, unknown, &mut skipped, prefab)?,
            skipped,
            entities: Cow::Borrowed(&self.entities),
            by_id: None,
            animation_targets: Arc::clone(&self.animation_targets),
            implicit_origin_roots: None,
        };
        if !self.animation_targets.validate(|owner| {
            prepared
                .row(owner)
                .is_some_and(|row| row.get::<crate::components::AnimationSource>().is_some())
        }) {
            return Err(CookedSceneError::Format(
                "animation binding owner has no animation source",
            ));
        }
        if let Some(prefab) = prefab
            && let Some(remap) = &prefab.remap
        {
            prepared.remap_identities(remap);
            prepared.animation_targets =
                Arc::new(prefab.remap_animation(remap, &self.animation_targets));
        }
        Ok(prepared)
    }

    fn contains_entity(&self, id: EntityUuid) -> bool {
        self.entities
            .binary_search_by_key(&id, |row| row.id)
            .is_ok()
    }
}

/// The native component values and hierarchy decoded from a cooked scene.
pub struct PreparedScene<'a> {
    columns: Vec<Box<dyn registry::ReadyColumn>>,
    skipped: SkippedColumns,
    entities: Cow<'a, [EntityRow]>,
    by_id: Option<BTreeMap<EntityUuid, usize>>,
    animation_targets: Arc<AnimationTargetBindings>,
    implicit_origin_roots: Option<(crate::WorldOriginOffset3d, Vec<usize>)>,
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
    fn retain_slot_mask(&mut self, keep: &[bool], promote_to_root: Option<usize>) {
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

    fn remap_identities(&mut self, remap: &PrefabRemap) {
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
    pub(crate) fn set_transform_rows(&mut self, updates: Vec<(usize, crate::spatial::Transform)>) {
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

#[derive(Debug, Error)]
pub enum CookedSceneError {
    #[error("cooked component '{component}' was retired and must be recooked")]
    RetiredComponent { component: &'static str },
    #[error("cooked entity {0} would put an origin-exempt domain below a movable transform")]
    OriginDomainConflict(EntityUuid),
    #[error("truncated cooked scene or prefab")]
    Truncated,
    #[error("unsupported cooked scene or prefab version {0}")]
    UnsupportedVersion(u16),
    #[error("unsupported cooked scene or prefab flags {0:#06x}")]
    UnsupportedFlags(u16),
    #[error("could not reserve storage for cooked scene or prefab")]
    Allocation(#[from] std::collections::TryReserveError),
    #[error("invalid cooked scene or prefab framing: {0}")]
    Format(&'static str),
    #[error("cooked entity {entity} has invalid parent index {parent}")]
    InvalidParent { entity: EntityUuid, parent: i32 },
    #[error("cooked hierarchy cycles through entity {0}")]
    HierarchyCycle(EntityUuid),
    #[error("cooked schema-set digest does not match its columns")]
    SchemaDigestMismatch,
    #[error("no schema is registered for cooked component hash {type_hash:016x}")]
    MissingSchema { type_hash: u64 },
    #[error("cooked schema hash differs from the native schema for '{component}'")]
    SchemaMismatch { component: &'static str },
    #[error("cooked Postcard schema differs from the catalog for '{component}'")]
    CatalogSchemaMismatch { component: ComponentTypeId },
    #[error(
        "NSCN type hash {type_hash:016x} is already registered for '{registered}', cannot register '{candidate}'"
    )]
    DuplicateType {
        type_hash: u64,
        registered: &'static str,
        candidate: &'static str,
    },
    #[error("native Schema declares '{actual}', expected '{expected}'")]
    SchemaIdMismatch {
        expected: &'static str,
        actual: ComponentTypeId,
    },
    #[error("could not build native NSCN schema for '{component}': {source}")]
    Schema {
        component: &'static str,
        #[source]
        source: ComponentCodecError,
    },
    #[error(transparent)]
    InvalidSchema(#[from] ComponentRegistryError),
    #[error("could not decode cooked component '{component}' on {entity}: {source}")]
    Component {
        component: &'static str,
        entity: EntityUuid,
        #[source]
        source: ComponentCodecError,
    },
    #[error("cooked component '{component}' on {entity} refers to unlisted asset product {asset}")]
    MissingAssetReference {
        component: &'static str,
        entity: EntityUuid,
        asset: AssetProductRef,
    },
    #[error("cooked component '{component}' on {entity} refers to missing entity {target}")]
    MissingEntityReference {
        component: &'static str,
        entity: EntityUuid,
        target: EntityUuid,
    },
    #[error("NPRF entity {entity} has invalid namespace parent slot {parent}")]
    InvalidNamespaceParent { entity: EntityUuid, parent: i32 },
    #[error("NPRF namespace chain cycles through entity {0}")]
    NamespaceCycle(EntityUuid),
    #[error("NPRF repeats segment {segment} under namespace slot {parent_slot}")]
    DuplicateNamespaceSegment {
        parent_slot: usize,
        segment: EntityUuid,
    },
    #[error("NPRF reserves component '{0}' for prefab lineage")]
    ReservedPrefabComponent(&'static str),
    #[error("NPRF cannot derive a UUID for namespace {namespace} and segment {segment}")]
    InvalidPrefabUuid {
        namespace: EntityUuid,
        segment: EntityUuid,
    },
    #[error("NPRF derives duplicate entity UUID {0}")]
    PrefabUuidCollision(EntityUuid),
}

#[cfg(feature = "runtime")]
fn surviving_keep_mask(
    entities: &[EntityRow],
    suppressed_roots: &BTreeSet<EntityUuid>,
) -> Vec<bool> {
    let mut state: Vec<Option<bool>> = vec![None; entities.len()];
    for (slot, row) in entities.iter().enumerate() {
        if suppressed_roots.contains(&row.id) {
            state[slot] = Some(false);
        }
    }
    let mut path = Vec::new();
    for slot in 0..entities.len() {
        if state[slot].is_some() {
            continue;
        }
        path.clear();
        let mut cursor = Some(slot);
        let kept = loop {
            let Some(node) = cursor else {
                break true;
            };
            if let Some(resolved) = state[node] {
                break resolved;
            }
            path.push(node);
            cursor = entities[node].parent;
        };
        for node in path.drain(..) {
            state[node] = Some(kept);
        }
    }
    state.into_iter().map(|kept| kept.unwrap_or(true)).collect()
}

#[cfg(feature = "runtime")]
fn subtree_keep_mask(entities: &[EntityRow], root_slot: usize) -> Vec<bool> {
    let mut state: Vec<Option<bool>> = vec![None; entities.len()];
    state[root_slot] = Some(true);
    let mut path = Vec::new();
    for slot in 0..entities.len() {
        if state[slot].is_some() {
            continue;
        }
        path.clear();
        let mut cursor = Some(slot);
        let in_subtree = loop {
            let Some(node) = cursor else {
                break false;
            };
            if let Some(resolved) = state[node] {
                break resolved;
            }
            path.push(node);
            cursor = entities[node].parent;
        };
        for node in path.drain(..) {
            state[node] = Some(in_subtree);
        }
    }
    state
        .into_iter()
        .map(|kept| kept.unwrap_or(false))
        .collect()
}

#[cfg(feature = "runtime")]
fn filter_animation_targets(
    bindings: &AnimationTargetBindings,
    surviving: &BTreeSet<EntityUuid>,
) -> AnimationTargetBindings {
    if bindings.is_empty()
        || bindings
            .players()
            .keys()
            .all(|owner| surviving.contains(owner))
    {
        return bindings.clone();
    }
    let mut new_scopes = Vec::new();
    let mut scope_remap = BTreeMap::<u32, u32>::new();
    let mut new_players = BTreeMap::new();
    let old_scopes = bindings.scopes();
    for (&owner, order) in bindings.players() {
        if !surviving.contains(&owner) {
            continue;
        }
        let mut remapped_order = Vec::with_capacity(order.len());
        for &old_idx in order {
            let new_idx = *scope_remap.entry(old_idx).or_insert_with(|| {
                let idx = new_scopes.len() as u32;
                new_scopes.push(old_scopes[old_idx as usize].clone());
                idx
            });
            remapped_order.push(new_idx);
        }
        new_players.insert(owner, remapped_order);
    }
    if new_players.is_empty() {
        return AnimationTargetBindings::default();
    }
    AnimationTargetBindings::from_parts(new_scopes, new_players)
        .expect("filtered animation bindings preserve valid scope indices")
}

#[cfg(feature = "runtime")]
#[derive(Debug)]
struct ColumnLayout {
    type_hash: u64,
    schema_hash: [u8; 32],
    row_count: usize,
    data_start: usize,
    data_end: usize,
}

/// Wire metadata shared by every visit and subtree cursor for a resident asset.
#[cfg(feature = "runtime")]
#[derive(Debug)]
pub(crate) struct SceneLayout {
    pub(crate) bytes: Arc<[u8]>,
    pub(crate) assets: Vec<AssetProductRef>,
    pub(crate) deferred_assets: Vec<AssetProductRef>,
    entities: Vec<EntityRow>,
    order: Vec<usize>,
    columns: Vec<ColumnLayout>,
    animation_targets: Arc<AnimationTargetBindings>,
}

#[cfg(feature = "runtime")]
impl SceneLayout {
    pub(crate) fn new(bytes: Arc<[u8]>, scene: CookedScene<'_>) -> Result<Self, CookedSceneError> {
        let CookedRows {
            assets,
            deferred_assets,
            entities,
            columns,
            animation_targets,
        } = scene.rows;
        let order = wire::hierarchy_order(
            entities.len(),
            |slot| entities[slot].parent,
            |slot| CookedSceneError::HierarchyCycle(entities[slot].id),
        )?;
        let columns = columns
            .into_iter()
            .map(|col| {
                let data_start = col.data().as_ptr() as usize - bytes.as_ptr() as usize;
                ColumnLayout {
                    type_hash: col.type_hash,
                    schema_hash: col.schema_hash,
                    row_count: col.row_count,
                    data_start,
                    data_end: data_start + col.data().len(),
                }
            })
            .collect();
        Ok(Self {
            bytes,
            assets,
            deferred_assets,
            entities,
            order,
            columns,
            animation_targets,
        })
    }
}

#[cfg(feature = "runtime")]
struct RowSelection {
    root: Option<EntityUuid>,
    suppressed: BTreeSet<EntityUuid>,
    keep: Vec<bool>,
    remap: Vec<Option<usize>>,
    rows: Vec<EntityRow>,
    ids: BTreeSet<EntityUuid>,
    scanned: usize,
}

#[cfg(feature = "runtime")]
impl RowSelection {
    // Parent-first selection, stable wire-order compaction, then forward parent references.
    fn advance(&mut self, layout: &SceneLayout) {
        let n = layout.entities.len();
        let i = self.scanned % n;
        match self.scanned / n {
            0 => {
                let slot = layout.order[i];
                let row = layout.entities[slot];
                self.keep[slot] = !self.suppressed.contains(&row.id)
                    && (Some(row.id) == self.root
                        || row.parent.map_or(self.root.is_none(), |p| self.keep[p]));
            }
            1 if self.keep[i] => {
                self.remap[i] = Some(self.rows.len());
                self.rows.push(layout.entities[i]);
                self.ids.insert(layout.entities[i].id);
            }
            2 => {
                if let Some(slot) = self.remap[i] {
                    self.rows[slot].parent = layout.entities[i].parent.and_then(|p| self.remap[p]);
                }
            }
            _ => {}
        }
        self.scanned += 1;
    }
}

#[cfg(feature = "runtime")]
enum ActiveColumnState {
    Typed {
        entry: registry::Entry,
        decoder: Box<dyn registry::IncrementalColumnDecoder>,
    },
    Skipped {
        type_hash: u64,
        surviving_rows: usize,
    },
}

#[cfg(feature = "runtime")]
struct ActiveColumnCursor {
    column_index: usize,
    byte_offset: usize,
    decoded_rows: usize,
    previous_entity: Option<usize>,
    state: ActiveColumnState,
}

#[cfg(feature = "runtime")]
pub(crate) enum IncrementalPrepareStep {
    InProgress {
        decoded_columns: usize,
        total_columns: usize,
        decoded_rows: usize,
        total_rows: usize,
        columns_done: usize,
        rows_done: usize,
    },
    Complete {
        prepared: PreparedScene<'static>,
        columns_done: usize,
        rows_done: usize,
    },
}

/// Resumable, 100% off-world column/row decoder producing an owned [`PreparedScene<'static>`]
/// across multiple frames under a shared [`crate::SceneWorkBudget`] without spawning any ECS
/// entities until atomic publish.
#[cfg(feature = "runtime")]
pub(crate) struct IncrementalScenePrepare {
    layout: Arc<SceneLayout>,
    selection: RowSelection,
    entries: Vec<Option<registry::Entry>>,
    next_column: usize,
    active_column: Option<ActiveColumnCursor>,
    ready_columns: Vec<Box<dyn registry::ReadyColumn>>,
    skipped: SkippedColumns,
    total_rows: usize,
    decoded_rows: usize,
}

#[cfg(feature = "runtime")]
impl IncrementalScenePrepare {
    pub(crate) fn new(
        layout: Arc<SceneLayout>,
        registry: &CookedRegistry,
        unknown: UnknownComponentPolicy,
        suppressed: BTreeSet<EntityUuid>,
        root: Option<EntityUuid>,
    ) -> Result<Self, CookedSceneError> {
        let n = layout.entities.len();
        let entries = layout
            .columns
            .iter()
            .map(|col| registry.lookup_column_entry(col.type_hash, &col.schema_hash, unknown))
            .collect::<Result<_, _>>()?;
        let total_rows = 3 * n + layout.columns.iter().map(|c| c.row_count).sum::<usize>();
        Ok(Self {
            layout,
            entries,
            selection: RowSelection {
                root,
                suppressed,
                keep: vec![false; n],
                remap: vec![None; n],
                rows: Vec::new(),
                ids: BTreeSet::new(),
                scanned: 0,
            },
            next_column: 0,
            active_column: None,
            ready_columns: Vec::new(),
            skipped: SkippedColumns::default(),
            total_rows,
            decoded_rows: 0,
        })
    }

    pub(crate) fn progress(&self) -> (usize, usize, usize, usize) {
        (
            self.next_column,
            self.layout.columns.len(),
            self.decoded_rows,
            self.total_rows,
        )
    }

    pub(crate) fn step(
        &mut self,
        max_columns: usize,
        max_rows: usize,
        should_stop: &mut impl FnMut() -> bool,
    ) -> Result<IncrementalPrepareStep, CookedSceneError> {
        let mut columns_done = 0usize;
        let mut rows_done = 0usize;

        while self.selection.scanned < self.layout.entities.len() * 3 {
            if rows_done >= max_rows || (rows_done > 0 && should_stop()) {
                return Ok(IncrementalPrepareStep::InProgress {
                    decoded_columns: 0,
                    total_columns: self.layout.columns.len(),
                    decoded_rows: self.decoded_rows,
                    total_rows: self.total_rows,
                    columns_done,
                    rows_done,
                });
            }
            self.selection.advance(&self.layout);
            self.decoded_rows += 1;
            rows_done += 1;
        }
        while self.next_column < self.layout.columns.len() {
            if self.active_column.is_none() {
                if columns_done >= max_columns
                    || rows_done >= max_rows
                    || ((columns_done > 0 || rows_done > 0) && should_stop())
                {
                    break;
                }
                let plan = &self.layout.columns[self.next_column];
                let state = match &self.entries[self.next_column] {
                    Some(entry) => {
                        let capacity = plan.row_count.min(self.selection.rows.len());
                        ActiveColumnState::Typed {
                            entry: entry.clone(),
                            decoder: entry.create_builder(capacity)?,
                        }
                    }
                    None => ActiveColumnState::Skipped {
                        type_hash: plan.type_hash,
                        surviving_rows: 0,
                    },
                };
                self.active_column = Some(ActiveColumnCursor {
                    column_index: self.next_column,
                    byte_offset: 0,
                    decoded_rows: 0,
                    previous_entity: None,
                    state,
                });
            }

            let mut finished_column = false;
            if let Some(cursor) = &mut self.active_column {
                let plan = &self.layout.columns[cursor.column_index];
                let col_bytes = &self.layout.bytes[plan.data_start..plan.data_end];
                while cursor.decoded_rows < plan.row_count {
                    if rows_done >= max_rows || (rows_done > 0 && should_stop()) {
                        break;
                    }
                    // Charge the attempt even when the row header or payload is malformed.
                    self.decoded_rows += 1;
                    let mut reader = Reader::new(&col_bytes[cursor.byte_offset..]);
                    let entity_slot = reader.read_u32()? as usize;
                    let payload_size = reader.read_u32()? as usize;
                    if entity_slot >= self.layout.entities.len()
                        || cursor
                            .previous_entity
                            .is_some_and(|prev| prev >= entity_slot)
                    {
                        return Err(CookedSceneError::Format(
                            "invalid column entity order or index",
                        ));
                    }
                    let payload = reader.take(payload_size)?;
                    cursor.byte_offset += wire::COLUMN_ROW_HEADER_LEN + payload_size;
                    cursor.previous_entity = Some(entity_slot);
                    cursor.decoded_rows += 1;
                    rows_done += 1;

                    if let Some(target_slot) = self.selection.remap[entity_slot] {
                        match &mut cursor.state {
                            ActiveColumnState::Typed { entry, decoder } => {
                                entry.decode_filtered_row(
                                    &self.layout.entities,
                                    &self.layout.assets,
                                    &self.layout.deferred_assets,
                                    registry::FilteredRowTarget {
                                        wire_slot: entity_slot,
                                        target_slot,
                                        payload,
                                    },
                                    decoder.as_mut(),
                                )?;
                            }
                            ActiveColumnState::Skipped {
                                type_hash,
                                surviving_rows,
                            } => {
                                self.skipped
                                    .rows
                                    .entry(target_slot)
                                    .or_default()
                                    .push(*type_hash);
                                *surviving_rows += 1;
                            }
                        }
                    }
                }
                if cursor.decoded_rows == plan.row_count {
                    if cursor.byte_offset != col_bytes.len() {
                        return Err(CookedSceneError::Format("unexpected trailing bytes"));
                    }
                    finished_column = true;
                }
            }

            if finished_column {
                let cursor = self.active_column.take().expect("active column");
                match cursor.state {
                    ActiveColumnState::Typed { decoder, .. } => {
                        self.ready_columns.push(decoder.finish());
                    }
                    ActiveColumnState::Skipped {
                        type_hash,
                        surviving_rows,
                    } => {
                        if surviving_rows > 0 {
                            self.skipped.summary.push(SkippedComponent {
                                type_hash,
                                row_count: surviving_rows,
                            });
                        }
                    }
                }
                self.next_column += 1;
                columns_done += 1;
            } else {
                break;
            }
        }

        if self.next_column < self.layout.columns.len() {
            return Ok(IncrementalPrepareStep::InProgress {
                decoded_columns: self.next_column,
                total_columns: self.layout.columns.len(),
                decoded_rows: self.decoded_rows,
                total_rows: self.total_rows,
                columns_done,
                rows_done,
            });
        }

        let filtered_bindings = Arc::new(filter_animation_targets(
            &self.layout.animation_targets,
            &self.selection.ids,
        ));
        let prepared = PreparedScene {
            columns: std::mem::take(&mut self.ready_columns),
            skipped: std::mem::take(&mut self.skipped),
            entities: Cow::Owned(std::mem::take(&mut self.selection.rows)),
            by_id: None,
            animation_targets: Arc::clone(&filtered_bindings),
            implicit_origin_roots: None,
        };
        if !filtered_bindings.validate(|owner| {
            prepared
                .row(owner)
                .is_some_and(|row| row.get::<crate::components::AnimationSource>().is_some())
        }) {
            return Err(CookedSceneError::Format(
                "animation binding owner has no animation source",
            ));
        }
        Ok(IncrementalPrepareStep::Complete {
            prepared,
            columns_done,
            rows_done,
        })
    }
}

#[cfg(all(test, feature = "cook"))]
#[path = "../tests/support/camera.rs"]
mod camera_fixture;

#[cfg(all(test, feature = "cook"))]
#[test]
fn cooked_cameras_use_builtin_native_registration_and_require_a_transform() {
    use nara_ecs::World;
    use nara_reflect::ComponentSchemaCatalog;

    use crate::{
        authoring::SceneDocument, components::CameraSource, cook::cook_flattened_scene,
        spatial::Transform,
    };

    use camera_fixture::SCENE;

    let document = SceneDocument::parse(SCENE).unwrap();
    let schemas = ComponentSchemaCatalog::from_components([]).unwrap();
    let output = cook_flattened_scene(&document, &schemas).unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let scene = CookedScene::parse(&output.bytes).unwrap();
    let mut world = World::new();
    let cameras = scene.prepare(&registry).unwrap().spawn(&mut world, |_| ());
    for row in &document.entities {
        let entity = cameras[&row.id];
        assert_eq!(
            world.get::<CameraSource>(entity).copied(),
            row.typed().unwrap()
        );
        assert_eq!(world.get::<Transform>(entity), Some(&Transform::IDENTITY));
    }
}
#[cfg(any(
    feature = "cook",
    all(
        feature = "runtime",
        any(unix, windows, all(target_arch = "wasm32", target_os = "unknown"))
    )
))]
pub mod boot;

#[cfg(all(test, feature = "runtime"))]
#[test]
fn large_inbound_layout_charges_selection_and_skipped_wire_rows() {
    const N: usize = 60_000;
    let mut bytes = Vec::with_capacity(N * 8);
    let entities: Vec<_> = (0..N)
        .map(|i| {
            bytes.extend_from_slice(&(i as u32).to_le_bytes());
            bytes.extend_from_slice(&0u32.to_le_bytes());
            EntityRow {
                id: EntityUuid::try_from_bytes(((i + 1) as u128).to_be_bytes()).unwrap(),
                parent: None,
            }
        })
        .collect();
    let root = entities[N - 1].id;
    let layout = Arc::new(SceneLayout {
        bytes: bytes.into(),
        entities,
        order: (0..N).collect(),
        assets: Vec::new(),
        deferred_assets: Vec::new(),
        animation_targets: Arc::default(),
        columns: vec![ColumnLayout {
            type_hash: 0,
            schema_hash: [0; 32],
            row_count: N,
            data_start: 0,
            data_end: N * 8,
        }],
    });
    let mut cursor = IncrementalScenePrepare::new(
        layout,
        &CookedRegistry::new(),
        UnknownComponentPolicy::Skip,
        BTreeSet::new(),
        Some(root),
    )
    .unwrap();
    for expected in 1..=3 {
        assert!(matches!(
            cursor.step(1, N, &mut || false).unwrap(),
            IncrementalPrepareStep::InProgress {
                rows_done: N,
                columns_done: 0,
                ..
            }
        ));
        assert_eq!(cursor.progress().2, expected * N);
    }
    assert!(matches!(
        cursor.step(1, 1, &mut || false).unwrap(),
        IncrementalPrepareStep::InProgress {
            rows_done: 1,
            columns_done: 0,
            ..
        }
    ));
    let IncrementalPrepareStep::Complete {
        prepared,
        rows_done,
        ..
    } = cursor.step(1, N, &mut || false).unwrap()
    else {
        panic!("cursor did not finish")
    };
    assert_eq!(rows_done, N - 1);
    assert_eq!(prepared.rows().len(), 1);
    assert_eq!(prepared.rows().next().unwrap().id(), root);
}
