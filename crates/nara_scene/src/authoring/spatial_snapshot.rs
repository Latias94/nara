//! Shared spatial reads and optimistic revisions for authored scenes.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
};

use nara_core::{Affine2, Affine3A, AssetId, DocumentId, EntityUuid, Mat3, Vec3};
use nara_reflect::{ComponentSchemaCatalog, ComponentTypeId, Schema};
use serde::{Deserialize, Serialize};

use super::{
    SceneComponent, SceneDocument, SceneEntity, compact::Schemas, document_digest,
    prefab::ExpandedScene, preserve_component,
};
use crate::{
    prefab_identity::child_id,
    spatial::{Transform2d, Transform3d},
};

pub const AUTHORING_SPATIAL_SNAPSHOT_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuthoringSpatialSnapshot {
    pub snapshot_version: u32,
    pub document_id: DocumentId,
    pub base_scene_rev: String,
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
    #[serde(default, with = "transform_3d")]
    pub local_transform_3d: Option<Transform3d>,
    /// The resolved world pose when the entity has a known 3D transform and a finite TRS result.
    #[serde(default, with = "transform_3d")]
    pub world_transform_3d: Option<Transform3d>,
    #[serde(default, with = "transform_2d")]
    pub local_transform_2d: Option<Transform2d>,
    /// The resolved planar pose and depth when the entity has a known 2D transform and finite TRS.
    #[serde(default, with = "transform_2d")]
    pub world_transform_2d: Option<Transform2d>,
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
    fn describe(&self) -> String {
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
    /// Projects a flattened scene using its public prefab provenance and diagnostics.
    /// Use [`Self::from_expanded_with_source`] when the original mount IDs are available.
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
    /// exact top-level mount asset IDs and the values of deferred overrides authored in that scene.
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
        let schemas = Schemas::new(schemas.components()).ok();
        let source_mounts: BTreeMap<_, _> = source
            .into_iter()
            .flat_map(|doc| &doc.entities)
            .filter_map(|row| row.prefab.as_ref().map(|prefab| (row.id, prefab)))
            .collect();
        let mut mount_assets: BTreeMap<_, _> = source_mounts
            .iter()
            .map(|(&instance, mount)| (instance, mount.asset))
            .collect();
        if let Some(expanded) = expanded {
            resolve_mount_assets(expanded, &mut mount_assets);
        }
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

        let mut entities = Vec::with_capacity(rows.len());
        for local in rows.values() {
            let row = local.row;
            let origin = expanded.and_then(|scene| scene.provenance.get(&row.id));
            let prefab_root = origin
                .map(|origin| origin.instance)
                .or_else(|| row.prefab.as_ref().map(|_| row.id));
            let prefab_asset = prefab_root
                .and_then(|root| mount_assets.get(&root).copied())
                .or_else(|| row.prefab.as_ref().map(|prefab| prefab.asset));
            let prefab_mounts = origin.map(|origin| {
                let mut mount = origin.instance;
                let mut mounts = Vec::new();
                for &segment in &origin.child_path {
                    let Some(child) = child_id(mount, segment) else {
                        break;
                    };
                    mount = child;
                    mounts.extend(mount_assets.get(&mount).map(|&asset| (mount, asset)));
                }
                mounts
            });
            let diagnostics = diagnostics_by_entity.remove(&row.id).unwrap_or_default();
            let mut unresolved: Vec<_> = diagnostics
                .iter()
                .map(|(diagnostic, _)| diagnostic.describe())
                .collect();
            let mut read_dependencies = BTreeSet::new();
            let chain = parent_chain(local, &rows, &mut read_dependencies)
                .map_err(|reason| unresolved.push(reason))
                .ok();
            if let Some(origin) = origin {
                read_dependencies.insert(origin.instance);
            }
            read_dependencies.extend(prefab_mounts.iter().flatten().map(|&(mount, _)| mount));
            for ancestor in chain.iter().flatten().skip(1) {
                if let Some(origin) =
                    expanded.and_then(|scene| scene.provenance.get(&ancestor.row.id))
                {
                    read_dependencies.insert(origin.instance);
                }
            }
            for (diagnostic, _) in &diagnostics {
                if let SpatialUnresolvedPrefab::DeferredOverride { instance, .. } = diagnostic {
                    read_dependencies.insert(*instance);
                }
            }
            read_dependencies.remove(&row.id);

            let (local_transform_3d, world_transform_3d) = poses(
                &local.transform_3d,
                || chain.as_deref().map(world_3d),
                &mut unresolved,
            );
            let (local_transform_2d, world_transform_2d) = poses(
                &local.transform_2d,
                || chain.as_deref().map(world_2d),
                &mut unresolved,
            );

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
                (added, &prefab.removed_components, overrides)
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

            let mut entry = SpatialSnapshotEntity {
                entity: row.id,
                name: (!row.name.is_empty()).then(|| row.name.clone()),
                parent: row.parent,
                prefab_root,
                prefab_asset,
                local_transform_3d,
                world_transform_3d,
                local_transform_2d,
                world_transform_2d,
                component_types,
                read_dependencies: read_dependencies.into_iter().collect(),
                unresolved,
                entity_rev: String::new(),
            };
            entry.entity_rev = revision(
                "nara.authoring-spatial-entity",
                &(
                    &entry,
                    origin.map(|origin| (&origin.child_path, prefab_mounts)),
                    components,
                    unexpanded_edits,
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
        let base_scene_rev = revision(
            "nara.authoring-spatial-scene",
            &(document_id, revisions, &unresolved_prefabs),
        );
        Self {
            snapshot_version: AUTHORING_SPATIAL_SNAPSHOT_VERSION,
            document_id,
            base_scene_rev,
            entities,
            unresolved_prefabs,
        }
    }
}

fn resolve_mount_assets(expanded: &ExpandedScene, mounts: &mut BTreeMap<EntityUuid, AssetId>) {
    // Every nested mount is a projected row. The root's local UUID identifies its outermost
    // definition even when that definition delegates the expanded root to another prefab.
    let assets: BTreeSet<_> = expanded
        .asset_hints
        .keys()
        .copied()
        .chain(mounts.values().copied())
        .collect();
    for &instance in expanded.provenance.keys() {
        if let std::collections::btree_map::Entry::Vacant(slot) = mounts.entry(instance)
            && let Some(local_root) = expanded.local_entity_reference(instance, instance)
            && let Some(asset) = unique_mount_asset(expanded, instance, local_root, &assets)
        {
            slot.insert(asset);
        }
    }
}

fn unique_mount_asset(
    expanded: &ExpandedScene,
    instance: EntityUuid,
    local_root: EntityUuid,
    assets: &BTreeSet<AssetId>,
) -> Option<AssetId> {
    let mut matching = assets.iter().copied().filter(|&asset| {
        expanded.local_entity_reference_in(instance, asset, instance) == Some(local_root)
    });
    let asset = matching.next()?;
    matching.next().is_none().then_some(asset)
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
    transform_3d: Result<Option<Transform3d>, String>,
    transform_2d: Result<Option<Transform2d>, String>,
}

impl<'a> LocalRow<'a> {
    fn new(row: &'a SceneEntity) -> Self {
        Self {
            row,
            transform_3d: read_transform(row, |value: &Transform3d| {
                value.translation.is_finite()
                    && value.rotation.is_finite()
                    && value.scale.is_finite()
            }),
            transform_2d: read_transform(row, |value: &Transform2d| {
                value.translation.is_finite()
                    && value.rotation.is_finite()
                    && value.scale.is_finite()
                    && value.z.is_finite()
            }),
        }
    }
}

fn read_transform<T: Schema>(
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

fn world_3d(chain: &[&LocalRow<'_>]) -> Result<Transform3d, String> {
    let affine = compose_chain(
        chain,
        Affine3A::IDENTITY,
        |row| &row.transform_3d,
        |parent, local| parent * local.affine(),
    )?;
    Transform3d::try_from_affine(affine).ok_or_else(|| world_error("3d", affine))
}

fn world_2d(chain: &[&LocalRow<'_>]) -> Result<Transform2d, String> {
    let (affine, z) = compose_chain(
        chain,
        (Affine2::IDENTITY, 0.0),
        |row| &row.transform_2d,
        |(parent, z), local| (parent * local.affine(), z + local.z),
    )?;
    // Embed XY in 3D to use the same finite, signed-scale and shear checks as 3D transforms.
    let embedded = Affine3A::from_mat3_translation(
        Mat3::from_cols(
            affine.matrix2.x_axis.extend(0.0),
            affine.matrix2.y_axis.extend(0.0),
            Vec3::Z,
        ),
        affine.translation.extend(z),
    );
    let transform =
        Transform3d::try_from_affine(embedded).ok_or_else(|| world_error("2d", embedded))?;
    let x = transform.rotation * Vec3::X;
    Ok(Transform2d {
        translation: affine.translation,
        rotation: x.y.atan2(x.x),
        scale: transform.scale.truncate(),
        z,
    })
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

fn world_error(dimension: &str, affine: Affine3A) -> String {
    if affine.is_finite() {
        format!(
            "world Transform{dimension} cannot be represented as translation, rotation and scale"
        )
    } else {
        format!("non-finite world Transform{dimension}")
    }
}

fn poses<T: Copy>(
    local: &Result<Option<T>, String>,
    world: impl FnOnce() -> Option<Result<T, String>>,
    unresolved: &mut Vec<String>,
) -> (Option<T>, Option<T>) {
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
        .map(|(id, record)| {
            let version = record.version();
            let value = match record {
                SceneComponent::Known { value, .. } => {
                    // Use stable asset IDs and the same defaults and set ordering as source RON.
                    if let Some(canonical) = schemas
                        .and_then(|schemas| schemas.matching(id, version))
                        .and_then(|schema| preserve_component(value, schema, &BTreeMap::new()).ok())
                    {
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
        })
        .collect()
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

mod transform_3d {
    use nara_core::{Quat, Vec3};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::Transform3d;

    #[derive(Serialize, Deserialize)]
    #[serde(remote = "Transform3d")]
    struct Fields {
        translation: Vec3,
        rotation: Quat,
        scale: Vec3,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(transparent)]
    struct Wire(#[serde(with = "Fields")] Transform3d);

    pub(super) fn serialize<S: Serializer>(
        value: &Option<Transform3d>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.map(Wire).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Transform3d>, D::Error> {
        Ok(Option::<Wire>::deserialize(deserializer)?.map(|wire| wire.0))
    }
}

mod transform_2d {
    use nara_core::Vec2;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::Transform2d;

    #[derive(Serialize, Deserialize)]
    #[serde(remote = "Transform2d")]
    struct Fields {
        translation: Vec2,
        rotation: f32,
        scale: Vec2,
        z: f32,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(transparent)]
    struct Wire(#[serde(with = "Fields")] Transform2d);

    pub(super) fn serialize<S: Serializer>(
        value: &Option<Transform2d>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.map(Wire).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Transform2d>, D::Error> {
        Ok(Option::<Wire>::deserialize(deserializer)?.map(|wire| wire.0))
    }
}

#[cfg(test)]
mod tests;
