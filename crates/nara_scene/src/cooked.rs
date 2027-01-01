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

mod error;
#[cfg(feature = "runtime")]
mod filter;
mod prepared;

pub use error::CookedSceneError;
#[cfg(feature = "runtime")]
use filter::{filter_animation_targets, subtree_keep_mask, surviving_keep_mask};
pub(crate) use prepared::validate_live_origin_domains;
pub use prepared::{PreparedScene, PreparedSceneRow};

mod prefab;
pub(crate) mod registry;
pub(crate) mod wire;

#[cfg(feature = "runtime")]
use std::collections::BTreeSet;
use std::{borrow::Cow, collections::BTreeMap, sync::Arc};

use nara_asset::AssetProductRef;
use nara_core::EntityUuid;
use nara_ecs::{ChildOf, Component, Entity, World};
use nara_reflect::ComponentSchemaCatalog;
#[cfg(feature = "runtime")]
use nara_reflect::ComponentTypeId;

pub use {
    prefab::{CookedPrefab, PreparedPrefab},
    registry::CookedRegistry,
};

use nara_scene_data::AnimationTargetBindings;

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
            rollback_spawned(world, entities.values().copied());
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

pub(crate) fn rollback_spawned(world: &mut World, entities: impl Iterator<Item = Entity>) {
    let spawned: std::collections::BTreeSet<_> = entities.collect();
    for &entity in &spawned {
        let external: Vec<_> = world
            .get::<crate::spatial::Children>(entity)
            .into_iter()
            .flatten()
            .copied()
            .filter(|child| !spawned.contains(child))
            .collect();
        for child in external {
            if let Ok(mut target) = world.get_entity_mut(child) {
                target.remove::<ChildOf>();
            }
        }
    }
    for entity in spawned {
        if let Ok(target) = world.get_entity_mut(entity) {
            target.despawn();
        }
    }
    world.flush();
}

#[cfg(feature = "runtime")]
mod incremental;
#[cfg(feature = "runtime")]
pub(crate) use incremental::{IncrementalPrepareStep, IncrementalScenePrepare, SceneLayout};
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
