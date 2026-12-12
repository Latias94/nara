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
mod registry;
pub(crate) mod wire;

use std::{borrow::Cow, collections::BTreeMap, sync::Arc};

use bevy_ecs::{
    bundle::{Bundle, NoBundleEffect},
    component::Component,
    entity::Entity,
    hierarchy::ChildOf,
    world::World,
};
use nara_asset::AssetProductRef;
#[cfg(feature = "runtime")]
use nara_core::AssetId;
use nara_core::EntityUuid;
use nara_reflect::{ComponentCodecError, ComponentRegistryError, ComponentTypeId};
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
        let mut reader = Reader::new(bytes);
        reader.versioned(wire::MAGIC)?;
        let entity_count = reader.read_u32()? as usize;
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

    /// Decodes all component payloads and validates their references before mutating `world`.
    /// After validation, normal Bevy insertion runs registered requirements, hooks, and observers.
    /// The returned map links each stored UUID to its newly spawned entity.
    pub fn instantiate(
        &self,
        world: &mut World,
        registry: &CookedRegistry,
    ) -> Result<BTreeMap<EntityUuid, Entity>, CookedSceneError> {
        Ok(self.prepare(registry)?.spawn(world, |_| ()))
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
            #[cfg(feature = "runtime")]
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
    #[cfg(feature = "runtime")]
    implicit_origin_roots: Option<(crate::WorldOriginOffset3d, Vec<usize>)>,
}

impl PreparedScene<'_> {
    #[cfg(all(feature = "hot-reload", any(unix, windows)))]
    pub(crate) fn into_owned(self) -> PreparedScene<'static> {
        PreparedScene {
            columns: self.columns,
            skipped: self.skipped,
            entities: Cow::Owned(self.entities.into_owned()),
            by_id: self.by_id,
            animation_targets: self.animation_targets,
            implicit_origin_roots: self.implicit_origin_roots,
        }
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
    pub(crate) fn map_root_components<T: bevy_ecs::component::Component + nara_reflect::Schema>(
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

    #[cfg(feature = "runtime")]
    pub(crate) fn rebase_3d_roots(
        &mut self,
        world: &mut World,
        origin: crate::WorldOriginOffset3d,
    ) {
        use crate::spatial::Transform3d;

        let transform_id = world.register_component::<Transform3d>();
        let mut spatial = vec![false; self.entities.len()];
        for column in &self.columns {
            let component = column.register_component(world);
            if component == transform_id
                || world
                    .get_required_components_by_id(component)
                    .is_some_and(|required| required.iter_ids().any(|id| id == transform_id))
            {
                column.visit_components(&mut |slot, _| spatial[slot] = true);
            }
        }
        let mut explicit = self
            .columns
            .iter_mut()
            .find_map(|column| column.typed_rows_mut::<Transform3d>())
            .into_iter()
            .flatten()
            .peekable();
        let mut inherits_spatial: Vec<_> = spatial.iter().map(|has| has.then_some(true)).collect();
        let mut path = Vec::new();
        let mut implicit = Vec::new();
        for (slot, _) in spatial.into_iter().enumerate().filter(|(_, has)| *has) {
            let transform = explicit.next_if(|(index, _)| *index == slot);
            let mut parent = self.entities[slot].parent;
            let has_spatial_parent = loop {
                let Some(index) = parent else { break false };
                if let Some(inherits) = inherits_spatial[index] {
                    break inherits;
                }
                path.push(index);
                parent = self.entities[index].parent;
            };
            for ancestor in path.drain(..) {
                inherits_spatial[ancestor] = Some(has_spatial_parent);
            }
            if !has_spatial_parent {
                if let Some((_, transform)) = transform {
                    rebase_translation(transform, origin);
                } else {
                    implicit.push(slot);
                }
            }
        }
        self.implicit_origin_roots = (!implicit.is_empty()).then_some((origin, implicit));
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn sprite_sources(
        &self,
    ) -> impl Iterator<Item = (EntityUuid, &crate::components::SpriteSource)> {
        self.columns
            .iter()
            .filter_map(|column| column.typed_rows::<crate::components::SpriteSource>())
            .flatten()
            .map(|(index, sprite)| (self.entities[*index].id, sprite))
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn tilemap_sources(
        &self,
    ) -> impl Iterator<Item = (EntityUuid, &crate::components::TilemapSource)> {
        self.columns
            .iter()
            .filter_map(|column| column.typed_rows::<crate::components::TilemapSource>())
            .flatten()
            .map(|(index, map)| (self.entities[*index].id, map))
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn component_rows<T: Component>(&self) -> impl Iterator<Item = (EntityUuid, &T)> {
        self.columns
            .iter()
            .filter_map(|column| column.typed_rows::<T>())
            .flatten()
            .map(|(index, component)| (self.entities[*index].id, component))
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn audio_clips(
        &self,
    ) -> impl Iterator<Item = Result<(EntityUuid, AssetId), CookedSceneError>> {
        self.columns
            .iter()
            .filter_map(|column| column.audio_clips())
            .flatten()
            .map(|(index, clip)| {
                let entity = self.entities[index].id;
                clip.map(|id| (entity, id))
                    .map_err(|source| CookedSceneError::Component {
                        component: registry::AUDIO_CLIP_SOURCE_ID,
                        entity,
                        source,
                    })
            })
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
        world.insert_batch(
            self.entities
                .iter()
                .enumerate()
                .map(|(slot, row)| (spawned[slot], bundle(row.id))),
        );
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
        #[cfg(feature = "runtime")]
        if let Some((origin, roots)) = self.implicit_origin_roots {
            for slot in roots {
                if let Some(mut transform) =
                    world.get_mut::<crate::spatial::Transform3d>(spawned[slot])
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

#[cfg(feature = "runtime")]
fn rebase_translation(
    transform: &mut crate::spatial::Transform3d,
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

    /// Exact 3D product references and their expected kinds.
    #[cfg(any(feature = "authoring", feature = "runtime"))]
    pub fn asset_links_3d(
        &self,
    ) -> impl Iterator<Item = (&'static str, AssetProductRef, nara_asset::NpakEntryKind)> + use<>
    {
        nara_scene_data::links3d::Links3d {
            skybox: self.get(),
            environment: self.get(),
            probe: self.get(),
            mesh: self.get(),
            material: self.get(),
            model: self.get(),
            collider: self.get(),
            billboard: self.get(),
            particles: self.get(),
            trail: self.get(),
        }
        .iter()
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
    #[error("truncated cooked scene or prefab")]
    Truncated,
    #[error("unsupported cooked scene or prefab version {0}")]
    UnsupportedVersion(u16),
    #[error("unsupported cooked scene or prefab flags {0:#06x}")]
    UnsupportedFlags(u16),
    #[error("invalid cooked scene or prefab framing: {0}")]
    Format(&'static str),
    #[error("cooked entity {entity} has invalid parent index {parent}")]
    InvalidParent { entity: EntityUuid, parent: i32 },
    #[error("cooked hierarchy cycles through entity {0}")]
    HierarchyCycle(EntityUuid),
    #[error("cooked schema-set digest does not match its columns")]
    SchemaDigestMismatch,
    #[error("no native schema is registered for cooked component hash {type_hash:016x}")]
    MissingSchema { type_hash: u64 },
    #[error("cooked schema hash differs from the native schema for '{component}'")]
    SchemaMismatch { component: &'static str },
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

#[cfg(all(test, feature = "cook"))]
#[path = "../tests/support/camera.rs"]
mod camera_fixture;

#[cfg(all(test, feature = "cook"))]
#[test]
fn cooked_cameras_use_builtin_native_registration_and_require_a_transform() {
    use bevy_ecs::world::World;
    use nara_reflect::ComponentSchemaCatalog;

    use crate::{
        authoring::SceneDocument, components::Camera2dSource, cook::cook_flattened_scene,
        spatial::Transform2d,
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
            world.get::<Camera2dSource>(entity).copied(),
            row.typed().unwrap()
        );
        assert_eq!(
            world.get::<Transform2d>(entity),
            Some(&Transform2d::IDENTITY)
        );
    }
}
#[cfg(any(feature = "cook", all(feature = "runtime", any(unix, windows))))]
pub mod boot;
