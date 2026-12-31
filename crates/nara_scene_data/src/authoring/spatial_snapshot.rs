//! Shared spatial reads and optimistic revisions for authored scenes.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
};

use nara_core::{Affine3A, AssetId, DocumentId, EntityUuid};
use nara_reflect::{ComponentSchemaCatalog, ComponentTypeId, Schema};
use serde::{Deserialize, Serialize};

use super::{
    SceneComponent, SceneDocument, SceneEntity,
    compact::Schemas,
    document_digest,
    prefab::{ExpandedScene, PrefabChainId, PrefabGraphEdge, PrefabProvenanceTable},
    preserve_component,
};
use crate::spatial::{GlobalRenderOrder2d, RenderOrder2d, Transform};

pub const AUTHORING_SPATIAL_SNAPSHOT_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuthoringSpatialSnapshot {
    pub snapshot_version: u32,
    pub document_id: DocumentId,
    pub base_scene_rev: String,
    /// Compact shared table of variant/mount prefab chains referenced by
    /// [`SpatialSnapshotEntity::prefab_chain_id`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prefab_chains: Vec<Vec<PrefabGraphEdge>>,
    /// Entries in ascending canonical UUID byte order.
    pub entities: Vec<SpatialSnapshotEntity>,
    pub unresolved_prefabs: Vec<SpatialUnresolvedPrefab>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpatialSnapshotEntity {
    pub entity: EntityUuid,
    pub name: Option<String>,
    pub parent: Option<EntityUuid>,
    /// The instance in the original scene that owns this expanded entity.
    pub prefab_root: Option<EntityUuid>,
    /// The original mount's asset when its identity can be recovered.
    pub prefab_asset: Option<AssetId>,
    /// Index into [`AuthoringSpatialSnapshot::prefab_chains`] for this entity's inheritance/mount
    /// chain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefab_chain_id: Option<PrefabChainId>,
    /// Total overrides and keyed list patches applied to this entity across prefab layers.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub override_count: u32,
    #[serde(default, with = "transform_wire")]
    pub local_transform: Option<Transform>,
    /// Full resolved world affine in twelve column-major floats on the wire.
    #[serde(default, with = "affine_wire")]
    pub world_affine: Option<Affine3A>,
    #[serde(default, with = "local_order_wire")]
    pub local_render_order_2d: Option<RenderOrder2d>,
    #[serde(default, with = "world_order_wire")]
    pub world_render_order_2d: Option<GlobalRenderOrder2d>,
    pub component_types: Vec<String>,
    pub read_dependencies: Vec<EntityUuid>,
    pub unresolved: Vec<String>,
    pub entity_rev: String,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SpatialUnresolvedPrefab {
    UnexpandedInstance {
        instance: EntityUuid,
        asset: AssetId,
    },
    DeferredOverride {
        instance: EntityUuid,
        target: EntityUuid,
        component: ComponentTypeId,
        address: String,
    },
}

impl SpatialUnresolvedPrefab {
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::UnexpandedInstance { asset, .. } => format!("unexpanded prefab {asset}"),
            Self::DeferredOverride {
                instance,
                target,
                component,
                address,
            } => format!(
                "deferred prefab override {address:?} for {component} on {target} from {instance}"
            ),
        }
    }
}

impl AuthoringSpatialSnapshot {
    /// Projects a flattened scene using its prefab mount index, provenance, and diagnostics.
    #[must_use]
    pub fn from_expanded(
        document_id: DocumentId,
        expanded: &ExpandedScene,
        schemas: &ComponentSchemaCatalog,
    ) -> Self {
        Self::build(
            document_id,
            &expanded.document,
            Some(expanded),
            None,
            schemas,
        )
    }

    /// Projects the expansion alongside the scene that produced it. The source supplies the
    /// values of deferred overrides authored in that scene.
    #[must_use]
    pub fn from_expanded_with_source(
        document_id: DocumentId,
        expanded: &ExpandedScene,
        source: &SceneDocument,
        schemas: &ComponentSchemaCatalog,
    ) -> Self {
        Self::build(
            document_id,
            &expanded.document,
            Some(expanded),
            Some(source),
            schemas,
        )
    }

    /// Projects authored rows directly. Any unexpanded prefab link is included as a diagnostic.
    #[must_use]
    pub fn from_document_without_prefabs(
        document_id: DocumentId,
        document: &SceneDocument,
        schemas: &ComponentSchemaCatalog,
    ) -> Self {
        Self::build(document_id, document, None, None, schemas)
    }

    #[must_use]
    pub fn entity(&self, id: EntityUuid) -> Option<&SpatialSnapshotEntity> {
        self.entities
            .binary_search_by_key(&id, |entry| entry.entity)
            .ok()
            .and_then(|index| self.entities.get(index))
    }

    #[must_use]
    pub fn entity_rev(&self, id: EntityUuid) -> Option<&str> {
        self.entity(id).map(|entry| entry.entity_rev.as_str())
    }

    /// Includes the requested entities present in the snapshot.
    #[must_use]
    pub fn expected_entity_revs(
        &self,
        entities: impl IntoIterator<Item = EntityUuid>,
    ) -> BTreeMap<EntityUuid, String> {
        entities
            .into_iter()
            .filter_map(|id| self.entity_rev(id).map(|rev| (id, rev.to_owned())))
            .collect()
    }

    /// Includes the requested entities and closes over their spatial read dependencies.
    #[must_use]
    pub fn spatial_read_revs(
        &self,
        entities: impl IntoIterator<Item = EntityUuid>,
    ) -> BTreeMap<EntityUuid, String> {
        let mut revisions = BTreeMap::new();
        let mut seen = BTreeSet::new();
        let mut pending: Vec<_> = entities.into_iter().filter(|&id| seen.insert(id)).collect();
        while let Some(id) = pending.pop() {
            if let Some(entity) = self.entity(id) {
                revisions.insert(id, entity.entity_rev.clone());
                pending.extend(
                    entity
                        .read_dependencies
                        .iter()
                        .copied()
                        .filter(|&id| seen.insert(id)),
                );
            }
        }
        revisions
    }

    fn build(
        document_id: DocumentId,
        document: &SceneDocument,
        expanded: Option<&ExpandedScene>,
        source: Option<&SceneDocument>,
        schemas: &ComponentSchemaCatalog,
    ) -> Self {
        let (schemas, catalog_error) = match Schemas::new(schemas.components()) {
            Ok(schemas) => (Some(schemas), None),
            Err(error) => (None, Some(format!("schema catalog: {error}"))),
        };
        let source_mounts: BTreeMap<_, _> = source
            .into_iter()
            .flat_map(|doc| &doc.entities)
            .filter_map(|row| row.prefab.as_ref().map(|prefab| (row.id, prefab)))
            .collect();
        let rows: BTreeMap<_, _> = document
            .entities
            .iter()
            .map(|row| (row.id, LocalRow::new(row)))
            .collect();
        let unresolved_prefabs = prefab_diagnostics(document, expanded);
        let mut diagnostics_by_entity: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for diagnostic in &unresolved_prefabs {
            let (instance, target, deferred_value) = match diagnostic {
                SpatialUnresolvedPrefab::UnexpandedInstance { instance, .. } => {
                    (*instance, *instance, None)
                }
                SpatialUnresolvedPrefab::DeferredOverride {
                    instance,
                    target,
                    address,
                    ..
                } => {
                    let value = source_mounts
                        .get(instance)
                        .and_then(|mount| mount.overrides.get(address))
                        .map(|raw| raw.as_ron());
                    (*instance, *target, value)
                }
            };
            let note = (diagnostic, deferred_value);
            diagnostics_by_entity
                .entry(instance)
                .or_default()
                .push(note);
            if target != instance {
                diagnostics_by_entity.entry(target).or_default().push(note);
            }
        }

        let mut provenance_table = PrefabProvenanceTable::default();
        let mut entities = Vec::with_capacity(rows.len());
        for local in rows.values() {
            let row = local.row;
            let origin = expanded.and_then(|scene| scene.provenance.get(&row.id));
            let prefab_root = origin
                .map(|origin| origin.instance)
                .or_else(|| row.prefab.as_ref().map(|_| row.id));
            let prefab_mounts = row_mount_chain(expanded, row);
            let prefab_asset = prefab_mounts.first().map(|&(_, asset)| asset);
            let resolved_chain = expanded.and_then(|scene| scene.chain(row.id));
            let prefab_chain_id = resolved_chain.map(|chain| {
                // Re-intern in canonical entity UUID order so reversing input entities produces
                // bit-identical snapshot tables and chain IDs.
                provenance_table.intern(chain.to_vec())
            });
            let override_count = expanded
                .map(|scene| scene.override_count(row.id))
                .unwrap_or_else(|| {
                    row.prefab.as_ref().map_or(0, |mount| {
                        (mount.overrides.len() + mount.keyed_list_patches.len()) as u32
                    })
                });
            let diagnostics = diagnostics_by_entity.remove(&row.id).unwrap_or_default();
            let mut unresolved: Vec<_> = diagnostics
                .iter()
                .map(|(diagnostic, _)| diagnostic.describe())
                .collect();
            if let Some(error) = &catalog_error {
                unresolved.push(error.clone());
            }
            let mut read_dependencies = BTreeSet::new();
            let chain = parent_chain(local, &rows, &mut read_dependencies)
                .map_err(|reason| unresolved.push(reason))
                .ok();
            read_dependencies.extend(prefab_mounts.iter().map(|&(mount, _)| mount));
            for (diagnostic, _) in &diagnostics {
                if let SpatialUnresolvedPrefab::DeferredOverride { instance, .. } = diagnostic {
                    read_dependencies.insert(*instance);
                }
            }

            let (local_transform, world_affine) = poses(
                &local.transform,
                || chain.as_deref().map(world_affine),
                &mut unresolved,
            );
            let (local_render_order_2d, world_render_order_2d) = poses(
                &local.order,
                || chain.as_deref().map(world_order),
                &mut unresolved,
            );
            let ancestor_inputs = chain.as_ref().map(|chain| {
                chain
                    .iter()
                    .skip(1)
                    .map(|ancestor| {
                        let row = ancestor.row;
                        let transform = component_revisions_for::<Transform>(
                            row,
                            schemas.as_ref(),
                            &mut unresolved,
                        );
                        let order = component_revisions_for::<RenderOrder2d>(
                            row,
                            schemas.as_ref(),
                            &mut unresolved,
                        );
                        let mounts = row_mount_chain(expanded, row);
                        read_dependencies.extend(mounts.iter().map(|&(mount, _)| mount));
                        (row.id, row.parent, mounts, transform, order)
                    })
                    .collect::<Vec<_>>()
            });

            let components =
                component_revisions(&row.components, schemas.as_ref(), &mut unresolved);
            let unexpanded_edits = row.prefab.as_ref().map(|prefab| {
                let added = component_revisions(
                    &prefab.added_components,
                    schemas.as_ref(),
                    &mut unresolved,
                );
                let overrides: Vec<_> = prefab
                    .overrides
                    .iter()
                    .map(|(address, value)| (address, value.as_ron()))
                    .collect();
                let override_baselines: Vec<_> = prefab
                    .override_baselines
                    .iter()
                    .map(|(address, baseline)| {
                        (
                            address,
                            baseline.value.as_ref().map(|raw| raw.as_ron()),
                            baseline.removed,
                            baseline.schema_version.get(),
                        )
                    })
                    .collect();
                let keyed_list_patches: Vec<_> = prefab
                    .keyed_list_patches
                    .iter()
                    .map(|(address, patch)| {
                        let inserts: Vec<_> = patch
                            .insert
                            .iter()
                            .map(|ins| (&ins.anchor, ins.value.as_ron()))
                            .collect();
                        let field_patches: Vec<_> = patch
                            .patch
                            .iter()
                            .map(|(key, fields)| {
                                let entries: Vec<_> = fields
                                    .iter()
                                    .map(|(path, raw)| (path, raw.as_ron()))
                                    .collect();
                                (key, entries)
                            })
                            .collect();
                        (
                            address,
                            &patch.remove,
                            inserts,
                            &patch.reorder,
                            field_patches,
                        )
                    })
                    .collect();
                (
                    added,
                    &prefab.removed_components,
                    overrides,
                    override_baselines,
                    keyed_list_patches,
                )
            });
            let component_types = row
                .components
                .keys()
                .chain(
                    row.prefab
                        .iter()
                        .flat_map(|prefab| prefab.added_components.keys()),
                )
                .map(|id| id.as_str().to_owned())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            unresolved.sort_unstable();
            unresolved.dedup();
            read_dependencies.remove(&row.id);

            let mut entry = SpatialSnapshotEntity {
                entity: row.id,
                name: (!row.name.is_empty()).then(|| row.name.clone()),
                parent: row.parent,
                prefab_root,
                prefab_asset,
                prefab_chain_id,
                override_count,
                local_transform,
                world_affine,
                local_render_order_2d,
                world_render_order_2d,
                component_types,
                read_dependencies: read_dependencies.into_iter().collect(),
                unresolved,
                entity_rev: String::new(),
            };
            entry.entity_rev = revision(
                "nara.authoring-spatial-entity",
                &(
                    &entry,
                    origin.map(|origin| &origin.child_path),
                    prefab_mounts,
                    resolved_chain,
                    components,
                    unexpanded_edits,
                    ancestor_inputs,
                    diagnostics,
                ),
            );
            entities.push(entry);
        }

        // Each revision commits to the whole corresponding entry, including its component data.
        let revisions: Vec<_> = entities
            .iter()
            .map(|entry| entry.entity_rev.as_str())
            .collect();
        let prefab_chains = provenance_table.chains;
        let base_scene_rev = revision(
            "nara.authoring-spatial-scene",
            &(document_id, revisions, &prefab_chains, &unresolved_prefabs),
        );
        Self {
            snapshot_version: AUTHORING_SPATIAL_SNAPSHOT_VERSION,
            document_id,
            base_scene_rev,
            prefab_chains,
            entities,
            unresolved_prefabs,
        }
    }
}

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

fn row_mount_chain(
    expanded: Option<&ExpandedScene>,
    row: &SceneEntity,
) -> Vec<(EntityUuid, AssetId)> {
    if let Some(scene) = expanded
        && let Some(origin) = scene.provenance.get(&row.id)
    {
        return scene.mount_chain(origin.instance, &origin.child_path);
    }
    row.prefab
        .iter()
        .map(|prefab| (row.id, prefab.asset))
        .collect()
}

fn prefab_diagnostics(
    document: &SceneDocument,
    expanded: Option<&ExpandedScene>,
) -> Vec<SpatialUnresolvedPrefab> {
    let mut diagnostics: Vec<_> = document
        .entities
        .iter()
        .filter_map(|row| {
            row.prefab
                .as_ref()
                .map(|prefab| SpatialUnresolvedPrefab::UnexpandedInstance {
                    instance: row.id,
                    asset: prefab.asset,
                })
        })
        .collect();
    if let Some(expanded) = expanded {
        diagnostics.extend(expanded.deferred_overrides.iter().map(|deferred| {
            SpatialUnresolvedPrefab::DeferredOverride {
                instance: deferred.instance,
                target: deferred.target,
                component: deferred.component.clone(),
                address: deferred.address.clone(),
            }
        }));
    }
    diagnostics.sort_unstable();
    diagnostics.dedup();
    diagnostics
}

struct LocalRow<'a> {
    row: &'a SceneEntity,
    transform: Result<Option<Transform>, String>,
    order: Result<Option<RenderOrder2d>, String>,
}

impl<'a> LocalRow<'a> {
    fn new(row: &'a SceneEntity) -> Self {
        Self {
            row,
            transform: read_component(row, finite_transform),
            order: read_component(row, |value: &RenderOrder2d| {
                value.sub_order.is_finite() && value.y_sort_offset.is_none_or(f32::is_finite)
            }),
        }
    }
}

fn finite_transform(value: &Transform) -> bool {
    value.translation.is_finite() && value.rotation.is_finite() && value.scale.is_finite()
}

fn read_component<T: Schema>(
    row: &SceneEntity,
    finite: impl FnOnce(&T) -> bool,
) -> Result<Option<T>, String> {
    let id = ComponentTypeId::new(T::COMPONENT_ID);
    let record = row
        .components
        .get(&id)
        .or_else(|| row.prefab.as_ref()?.added_components.get(&id));
    let value = record
        .map(SceneComponent::typed::<T>)
        .transpose()
        .map_err(|error| format!("{id}: {error}"))?;
    if value.as_ref().is_some_and(|value| !finite(value)) {
        return Err(format!("non-finite local {id}"));
    }
    Ok(value)
}

fn parent_chain<'a>(
    local: &'a LocalRow<'a>,
    rows: &'a BTreeMap<EntityUuid, LocalRow<'a>>,
    ancestors: &mut BTreeSet<EntityUuid>,
) -> Result<Vec<&'a LocalRow<'a>>, String> {
    let mut chain = vec![local];
    let mut next = local.row.parent;
    while let Some(id) = next {
        if id == local.row.id || !ancestors.insert(id) {
            return Err(format!("parent cycle at {id}"));
        }
        let Some(parent) = rows.get(&id) else {
            return Err(format!("missing parent {id}"));
        };
        chain.push(parent);
        next = parent.row.parent;
    }
    Ok(chain)
}

fn world_affine(chain: &[&LocalRow<'_>]) -> Result<Affine3A, String> {
    let affine = compose_chain(
        chain,
        Affine3A::IDENTITY,
        |row| &row.transform,
        |parent, local| parent * local.affine(),
    )?;
    affine
        .is_finite()
        .then_some(affine)
        .ok_or_else(|| "non-finite world affine".to_owned())
}

fn world_order(chain: &[&LocalRow<'_>]) -> Result<GlobalRenderOrder2d, String> {
    let sub_order = compose_chain(
        chain,
        0.0,
        |row| &row.order,
        |parent, local| parent + local.sub_order,
    )?;
    let local = chain[0]
        .order
        .as_ref()
        .ok()
        .and_then(|order| *order)
        .unwrap_or_default();
    sub_order
        .is_finite()
        .then_some(GlobalRenderOrder2d {
            layer: local.layer,
            sub_order,
            y_sort_offset: local.y_sort_offset,
            sort_group: local.sort_group,
        })
        .ok_or_else(|| "non-finite world painter order".to_owned())
}

fn compose_chain<T: Copy, A>(
    chain: &[&LocalRow<'_>],
    identity: A,
    read: impl for<'a> Fn(&'a LocalRow<'_>) -> &'a Result<Option<T>, String>,
    compose: impl Fn(A, T) -> A,
) -> Result<A, String> {
    chain
        .iter()
        .rev()
        .try_fold(identity, |parent, row| match read(row) {
            Ok(Some(local)) => Ok(compose(parent, *local)),
            Ok(None) => Ok(parent),
            Err(reason) => Err(format!("ancestor {} has {reason}", row.row.id)),
        })
}

fn poses<T: Copy, U>(
    local: &Result<Option<T>, String>,
    world: impl FnOnce() -> Option<Result<U, String>>,
    unresolved: &mut Vec<String>,
) -> (Option<T>, Option<U>) {
    match local {
        Ok(Some(local)) => {
            let world =
                world().and_then(|pose| pose.map_err(|reason| unresolved.push(reason)).ok());
            (Some(*local), world)
        }
        Ok(None) => (None, None),
        Err(reason) => {
            unresolved.push(reason.clone());
            (None, None)
        }
    }
}

#[derive(Serialize)]
enum ComponentRevision<'a> {
    Canonical(String),
    Unbound(String),
    Opaque {
        type_id: &'a ComponentTypeId,
        raw: &'a str,
    },
    Unencodable,
}

type ComponentRevisionEntry<'a> = (&'a ComponentTypeId, u32, ComponentRevision<'a>);

fn component_revisions<'a>(
    components: &'a BTreeMap<ComponentTypeId, SceneComponent>,
    schemas: Option<&Schemas<'_>>,
    unresolved: &mut Vec<String>,
) -> Vec<ComponentRevisionEntry<'a>> {
    components
        .iter()
        .map(|(id, record)| component_revision(id, record, schemas, unresolved))
        .collect()
}

fn component_revisions_for<'a, T: Schema>(
    row: &'a SceneEntity,
    schemas: Option<&Schemas<'_>>,
    unresolved: &mut Vec<String>,
) -> Vec<ComponentRevisionEntry<'a>> {
    row.components
        .iter()
        .chain(row.prefab.iter().flat_map(|mount| &mount.added_components))
        .filter(|(id, _)| id.as_str() == T::COMPONENT_ID)
        .map(|(id, record)| component_revision(id, record, schemas, unresolved))
        .collect()
}

fn component_revision<'a>(
    id: &'a ComponentTypeId,
    record: &'a SceneComponent,
    schemas: Option<&Schemas<'_>>,
    unresolved: &mut Vec<String>,
) -> ComponentRevisionEntry<'a> {
    let version = record.version();
    let value = match record {
        SceneComponent::Known { value, .. } => {
            // Use stable asset IDs and the same defaults and set ordering as source RON.
            let canonical = schemas
                .and_then(|schemas| schemas.matching(id, version))
                .and_then(
                    |schema| match preserve_component(value, schema, &BTreeMap::new()) {
                        Ok(raw) => Some(raw),
                        Err(error) => {
                            unresolved.push(format!("component {id}: {error}"));
                            None
                        }
                    },
                );
            if let Some(canonical) = canonical {
                ComponentRevision::Canonical(canonical.as_ron().to_owned())
            } else if let Ok(encoded) = ron::Options::default()
                .with_recursion_limit(256)
                .to_string(value)
            {
                ComponentRevision::Unbound(encoded)
            } else {
                unresolved.push(format!("component {id} exceeds revision encoding limits"));
                ComponentRevision::Unencodable
            }
        }
        SceneComponent::Unknown(opaque) => ComponentRevision::Opaque {
            type_id: &opaque.type_id,
            raw: opaque.raw.as_ron(),
        },
    };
    (id, version.get(), value)
}

fn revision(domain: &str, value: &impl Serialize) -> String {
    // Only bounded-depth snapshot metadata and already encoded component strings reach this step.
    let material = ron::to_string(&(domain, AUTHORING_SPATIAL_SNAPSHOT_VERSION, value))
        .expect("snapshot revision metadata is serializable as compact RON");
    let mut hex = String::with_capacity(64);
    for byte in document_digest(material.as_bytes()) {
        write!(hex, "{byte:02x}").expect("writing to a String cannot fail");
    }
    hex
}

mod transform_wire {
    use nara_core::{Quat, Vec3};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::Transform;

    #[derive(Serialize, Deserialize)]
    #[serde(remote = "Transform")]
    struct Fields {
        translation: Vec3,
        rotation: Quat,
        scale: Vec3,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(transparent)]
    struct Wire(#[serde(with = "Fields")] Transform);

    pub(super) fn serialize<S: Serializer>(
        value: &Option<Transform>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.map(Wire).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Transform>, D::Error> {
        Option::<Wire>::deserialize(deserializer)?
            .map(|wire| {
                super::finite_transform(&wire.0)
                    .then_some(wire.0)
                    .ok_or_else(|| serde::de::Error::custom("non-finite local transform"))
            })
            .transpose()
    }
}

mod affine_wire {
    use nara_core::Affine3A;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(
        value: &Option<Affine3A>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value
            .as_ref()
            .map(Affine3A::to_cols_array)
            .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Affine3A>, D::Error> {
        Option::<[f32; 12]>::deserialize(deserializer)?
            .map(|cols| {
                let affine = Affine3A::from_cols_array(&cols);
                affine
                    .is_finite()
                    .then_some(affine)
                    .ok_or_else(|| serde::de::Error::custom("non-finite world affine"))
            })
            .transpose()
    }
}

macro_rules! order_wire {
    ($module:ident, $order:ident, $remote:literal) => {
        mod $module {
            use super::$order;
            use serde::{Deserialize, Deserializer, Serialize, Serializer};

            #[derive(Serialize, Deserialize)]
            #[serde(remote = $remote)]
            struct Fields {
                layer: i32,
                sub_order: f32,
                y_sort_offset: Option<f32>,
                sort_group: Option<i32>,
            }

            #[derive(Serialize, Deserialize)]
            #[serde(transparent)]
            struct Wire(#[serde(with = "Fields")] $order);

            pub(super) fn serialize<S: Serializer>(
                value: &Option<$order>,
                serializer: S,
            ) -> Result<S::Ok, S::Error> {
                value.map(Wire).serialize(serializer)
            }

            pub(super) fn deserialize<'de, D: Deserializer<'de>>(
                deserializer: D,
            ) -> Result<Option<$order>, D::Error> {
                Option::<Wire>::deserialize(deserializer)?
                    .map(|wire| {
                        let order = wire.0;
                        if order.sub_order.is_finite()
                            && order.y_sort_offset.is_none_or(f32::is_finite)
                        {
                            Ok(order)
                        } else {
                            Err(serde::de::Error::custom("non-finite painter order"))
                        }
                    })
                    .transpose()
            }
        }
    };
}

order_wire!(local_order_wire, RenderOrder2d, "RenderOrder2d");
order_wire!(world_order_wire, GlobalRenderOrder2d, "GlobalRenderOrder2d");
