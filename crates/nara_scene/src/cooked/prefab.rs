use std::collections::{BTreeMap, BTreeSet};
#[cfg(feature = "runtime")]
use std::sync::Arc;

use nara_asset::AssetProductRef;
use nara_core::EntityUuid;
use nara_reflect::{ComponentFieldPath, ComponentTypeId, Schema};

use nara_scene_data::AnimationTargetBindings;

use crate::prefab_identity::{
    MAX_EXPANDED_ENTITIES, MAX_PREFAB_DEPTH, PREFAB_LINEAGE_COMPONENTS, PrefabRootBindings,
    child_id,
};

use super::{
    CookedRegistry, CookedRows, CookedSceneError, PreparedScene, UnknownComponentPolicy,
    wire::{self, EntityRow, Reader},
};

const SLOT_BYTES: usize = 16 + 4 + 4 + 16;

/// Structurally validated NPRF v1 data. Component payloads borrow the original bytes.
///
/// The little-endian header holds `NPRF`, version `u16`, zero flags `u16`, entity count `u32`,
/// root slot `u32`, column count `u32`, and the 16-byte NSCN schema digest. The NSCN immediate and
/// deferred dependency lists follow, then 40-byte slots in ascending template UUID order. Each slot
/// holds its
/// template UUID, ECS parent slot (`i32`), namespace parent slot (`i32`), and authored UUID
/// segment. Both parent slots are `-1` only on the explicit root. Other slots derive their UUID
/// from their namespace parent, which is not necessarily their ECS parent.
///
/// Columns and animation bindings use NSCN framing. The animation owner and resolved target
/// UUIDs are in template space. Authored animation target keys are not instance-specific.
/// The optional `nara.PrefabRootBindings` column preserves the precedence of the instance UUID
/// over lookup keys resolved through a nested mount's fallback scope.
#[derive(Debug)]
pub struct CookedPrefab<'a> {
    rows: CookedRows<'a>,
    root_slot: usize,
    order: Vec<usize>,
    slots: Vec<NamespaceSlot>,
    mount_bindings: MountBindings,
}

#[derive(Debug)]
struct NamespaceSlot {
    parent: Option<usize>,
    segment: EntityUuid,
}

#[derive(Debug, Default)]
struct MountBindings {
    fields: BTreeMap<u64, BTreeMap<usize, MountFields>>,
    animation: BTreeSet<EntityUuid>,
}

type MountFields = BTreeMap<ComponentFieldPath, EntityUuid>;

impl MountBindings {
    fn take_column(rows: &mut CookedRows<'_>) -> Result<Self, CookedSceneError> {
        let component = PrefabRootBindings::COMPONENT_ID;
        let hash = wire::type_hash(component);
        let Ok(index) = rows
            .columns
            .binary_search_by_key(&hash, |column| column.type_hash)
        else {
            return Ok(Self::default());
        };
        let column = rows.columns.remove(index);
        let schema = PrefabRootBindings::type_schema()
            .map_err(|source| CookedSceneError::Schema { component, source })?;
        if column.schema_hash != *schema.postcard_schema_hash().as_bytes() {
            return Err(CookedSceneError::SchemaMismatch { component });
        }
        let mut result = Self::default();
        column.read_rows(rows.entities.len(), |slot, payload| {
            let entity = rows.entities[slot].id;
            let bindings = PrefabRootBindings::decode_postcard(payload).map_err(|source| {
                CookedSceneError::Component {
                    component,
                    entity,
                    source,
                }
            })?;
            for field in bindings.fields {
                let ty = ComponentTypeId::try_new(&field.component)
                    .map_err(|_| CookedSceneError::Format("invalid NPRF mount component ID"))?;
                let ty = wire::type_hash(ty.as_str());
                let path: ComponentFieldPath = field
                    .path
                    .parse()
                    .map_err(|_| CookedSceneError::Format("invalid NPRF mount field path"))?;
                let authored = field
                    .authored
                    .parse()
                    .map_err(|_| CookedSceneError::Format("invalid NPRF mount lookup UUID"))?;
                if rows
                    .columns
                    .binary_search_by_key(&ty, |column| column.type_hash)
                    .is_err()
                    || result
                        .fields
                        .entry(ty)
                        .or_default()
                        .entry(slot)
                        .or_default()
                        .insert(path, authored)
                        .is_some()
                {
                    return Err(CookedSceneError::Format("invalid NPRF mount field binding"));
                }
            }
            if bindings.animation_fallback {
                if !rows
                    .animation_targets
                    .players()
                    .get(&entity)
                    .is_some_and(|order| {
                        order.len() < AnimationTargetBindings::MAX_SCOPES_PER_PLAYER
                    })
                {
                    return Err(CookedSceneError::Format(
                        "invalid NPRF fallback animation scope",
                    ));
                }
                result.animation.insert(entity);
            }
            Ok(())
        })?;
        for column in &rows.columns {
            if let Some(fields) = result.fields.get(&column.type_hash) {
                let mut unmatched = fields.len();
                column.read_rows(rows.entities.len(), |slot, _| {
                    unmatched -= usize::from(fields.contains_key(&slot));
                    Ok(())
                })?;
                if unmatched != 0 {
                    return Err(CookedSceneError::Format(
                        "NPRF mount field binding has no component row",
                    ));
                }
            }
        }
        Ok(result)
    }
}

pub(super) struct PrefabRemap {
    pub(super) ids: BTreeMap<EntityUuid, EntityUuid>,
    pub(super) root: EntityUuid,
}

pub(super) struct PrefabPreparation<'a> {
    mount_bindings: &'a MountBindings,
    pub(super) remap: Option<PrefabRemap>,
}

impl PrefabPreparation<'_> {
    pub(super) fn mount_fields(&self, type_hash: u64, slot: usize) -> Option<&MountFields> {
        self.mount_bindings.fields.get(&type_hash)?.get(&slot)
    }

    pub(super) fn remap_animation(
        &self,
        remap: &PrefabRemap,
        original: &AnimationTargetBindings,
    ) -> AnimationTargetBindings {
        let mut scopes: Vec<_> = original
            .scopes()
            .iter()
            .map(|scope| {
                scope
                    .iter()
                    .map(|(&authored, template)| (authored, remap.ids[template]))
                    .collect()
            })
            .collect();
        let outer_scope = scopes.len() as u32;
        if !self.mount_bindings.animation.is_empty() {
            scopes.push(BTreeMap::from([(remap.root, remap.root)]));
        }
        let players = original
            .players()
            .iter()
            .map(|(template, order)| {
                let mut order = order.clone();
                if self.mount_bindings.animation.contains(template) {
                    order.insert(order.len() - 1, outer_scope);
                }
                (remap.ids[template], order)
            })
            .collect();
        AnimationTargetBindings::from_parts(scopes, players)
            .expect("remapped bindings preserve validated scope indices")
    }
}

impl<'a> CookedPrefab<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, CookedSceneError> {
        let mut reader = Reader::product(bytes)?;
        reader.versioned(wire::PREFAB_MAGIC)?;
        let count = reader.read_u32()? as usize;
        let root_slot = reader.read_u32()? as usize;
        let column_count = reader.read_u32()? as usize;
        let digest = reader.read_array()?;
        if count > MAX_EXPANDED_ENTITIES || root_slot >= count {
            return Err(CookedSceneError::Format(
                "invalid NPRF entity count or root slot",
            ));
        }
        let (assets, deferred_assets) = reader.asset_tables()?;
        reader.expect_minimum(count, SLOT_BYTES)?;
        let mut entities = wire::reserved::<EntityRow>(count)?;
        let mut slots = wire::reserved(count)?;
        let mut segments = BTreeSet::new();
        for slot in 0..count {
            let id = reader.read_uuid()?;
            if entities.last().is_some_and(|previous| previous.id >= id) {
                return Err(CookedSceneError::Format(
                    "NPRF template UUIDs must be strictly ascending",
                ));
            }
            let is_root = slot == root_slot;
            let parent = reader.read_i32()?;
            let parent = parent_slot(parent, count, is_root)
                .ok_or(CookedSceneError::InvalidParent { entity: id, parent })?;
            let namespace = reader.read_i32()?;
            let namespace = parent_slot(namespace, count, is_root).ok_or(
                CookedSceneError::InvalidNamespaceParent {
                    entity: id,
                    parent: namespace,
                },
            )?;
            let segment = reader.read_uuid()?;
            if let Some(parent_slot) = namespace
                && !segments.insert((parent_slot, segment))
            {
                return Err(CookedSceneError::DuplicateNamespaceSegment {
                    parent_slot,
                    segment,
                });
            }
            entities.push(EntityRow { id, parent });
            slots.push(NamespaceSlot {
                parent: namespace,
                segment,
            });
        }

        wire::hierarchy_order(
            count,
            |slot| entities[slot].parent,
            |slot| CookedSceneError::HierarchyCycle(entities[slot].id),
        )?;
        let order = wire::hierarchy_order(
            count,
            |slot| slots[slot].parent,
            |slot| CookedSceneError::NamespaceCycle(entities[slot].id),
        )?;
        let mut depths = wire::reserved(count)?;
        depths.resize(count, 0);
        for &slot in &order {
            if let Some(parent) = slots[slot].parent {
                depths[slot] = depths[parent] + 1;
                if depths[slot] > MAX_PREFAB_DEPTH {
                    return Err(CookedSceneError::Format(
                        "NPRF namespace chain exceeds the prefab depth limit",
                    ));
                }
            }
        }
        let mut rows = CookedRows::parse_tail(
            reader,
            column_count,
            digest,
            assets,
            deferred_assets,
            entities,
        )?;
        for component in PREFAB_LINEAGE_COMPONENTS {
            if rows
                .columns
                .binary_search_by_key(&wire::type_hash(component), |column| column.type_hash)
                .is_ok()
            {
                return Err(CookedSceneError::ReservedPrefabComponent(component));
            }
        }
        if !rows
            .animation_targets
            .scopes()
            .iter()
            .flat_map(BTreeMap::values)
            .all(|&target| rows.contains_entity(target))
        {
            return Err(CookedSceneError::Format(
                "NPRF animation scope refers to a missing template entity",
            ));
        }
        let mount_bindings = MountBindings::take_column(&mut rows)?;
        Ok(Self {
            rows,
            root_slot,
            order,
            slots,
            mount_bindings,
        })
    }

    #[must_use]
    pub fn root_slot(&self) -> u32 {
        self.root_slot as u32
    }

    #[must_use]
    pub fn entity_count(&self) -> usize {
        self.slots.len()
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

    /// Validates native columns and their references without deriving an instance namespace.
    pub fn prepare_template(
        &self,
        registry: &CookedRegistry,
        unknown: UnknownComponentPolicy,
    ) -> Result<PreparedScene<'_>, CookedSceneError> {
        self.rows.prepare(
            registry,
            unknown,
            Some(&PrefabPreparation {
                mount_bindings: &self.mount_bindings,
                remap: None,
            }),
        )
    }

    pub fn prepare(
        &self,
        registry: &CookedRegistry,
        instance_uuid: EntityUuid,
    ) -> Result<PreparedPrefab<'_>, CookedSceneError> {
        self.prepare_with_policy(registry, instance_uuid, UnknownComponentPolicy::Reject)
    }

    /// Derives IDs and decodes and remaps native components before any ECS insertion.
    pub fn prepare_with_policy(
        &self,
        registry: &CookedRegistry,
        instance_uuid: EntityUuid,
        unknown: UnknownComponentPolicy,
    ) -> Result<PreparedPrefab<'_>, CookedSceneError> {
        let mut derived = vec![instance_uuid; self.slots.len()];
        let mut seen = BTreeSet::from([instance_uuid]);
        for &slot in &self.order {
            let metadata = &self.slots[slot];
            let Some(parent) = metadata.parent else {
                continue;
            };
            let namespace = derived[parent];
            let segment = metadata.segment;
            let id = child_id(namespace, segment)
                .ok_or(CookedSceneError::InvalidPrefabUuid { namespace, segment })?;
            if !seen.insert(id) {
                return Err(CookedSceneError::PrefabUuidCollision(id));
            }
            derived[slot] = id;
        }
        #[cfg(feature = "runtime")]
        let prefab_targets = Arc::new(self.build_prefab_targets(&derived));
        let prefab = PrefabPreparation {
            mount_bindings: &self.mount_bindings,
            remap: Some(PrefabRemap {
                ids: self
                    .rows
                    .entities
                    .iter()
                    .map(|row| row.id)
                    .zip(derived)
                    .collect(),
                root: instance_uuid,
            }),
        };
        Ok(PreparedPrefab {
            scene: self.rows.prepare(registry, unknown, Some(&prefab))?,
            root_uuid: instance_uuid,
            #[cfg(feature = "runtime")]
            prefab_targets,
        })
    }

    #[cfg(feature = "runtime")]
    fn build_prefab_targets(&self, derived: &[EntityUuid]) -> AnimationTargetBindings {
        let mut slot_children = vec![Vec::new(); self.slots.len()];
        for (slot, meta) in self.slots.iter().enumerate() {
            if let Some(parent) = meta.parent {
                slot_children[parent].push(slot);
            }
        }
        let mut scope_indices = vec![None; self.slots.len()];
        let mut scopes = Vec::new();
        for slot in 0..self.slots.len() {
            if slot != self.root_slot && slot_children[slot].is_empty() {
                continue;
            }
            let mut scope = BTreeMap::new();
            if slot == self.root_slot {
                scope.insert(self.slots[slot].segment, derived[slot]);
            }
            for &child in &slot_children[slot] {
                scope.insert(self.slots[child].segment, derived[child]);
            }
            if !scope.is_empty() {
                scope_indices[slot] = Some(scopes.len() as u32);
                scopes.push(scope);
            }
        }
        let mut players = BTreeMap::new();
        for (slot, &target) in derived.iter().enumerate() {
            let mut order = Vec::new();
            let mut cursor = Some(slot);
            while let Some(current) = cursor {
                if let Some(index) = scope_indices[current] {
                    order.push(index);
                }
                cursor = self.slots[current].parent;
            }
            if !order.is_empty() {
                players.insert(target, order);
            }
        }
        AnimationTargetBindings::from_parts(scopes, players)
            .expect("remapped bindings preserve validated scope indices")
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn child_path(&self, mut slot: usize) -> Vec<EntityUuid> {
        let mut path = Vec::new();
        while let Some(parent) = self.slots[slot].parent {
            path.push(self.slots[slot].segment);
            slot = parent;
        }
        path.reverse();
        path
    }
}

fn parent_slot(parent: i32, count: usize, root: bool) -> Option<Option<usize>> {
    match (root, parent) {
        (true, wire::ROOT_PARENT) => Some(None),
        (false, index) if index >= 0 && (index as usize) < count => Some(Some(index as usize)),
        _ => None,
    }
}

/// Fully decoded prefab rows in the instance's UUID space.
pub struct PreparedPrefab<'a> {
    scene: PreparedScene<'a>,
    root_uuid: EntityUuid,
    #[cfg(feature = "runtime")]
    prefab_targets: Arc<AnimationTargetBindings>,
}

impl<'a> PreparedPrefab<'a> {
    #[must_use]
    pub fn root_uuid(&self) -> EntityUuid {
        self.root_uuid
    }

    #[must_use]
    pub fn scene(&self) -> &PreparedScene<'a> {
        &self.scene
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn into_parts(self) -> (PreparedScene<'a>, Arc<AnimationTargetBindings>) {
        (self.scene, self.prefab_targets)
    }
}
