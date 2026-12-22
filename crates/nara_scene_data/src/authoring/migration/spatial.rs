use std::collections::{BTreeMap, BTreeSet};

mod requirements;

use nara_core::{Affine2, Affine3A, AssetId, DocumentId, EntityUuid, Quat, Vec2, Vec3};
use nara_reflect::{
    ComponentFieldPath, ComponentSchema, ComponentSchemaCatalog, ComponentTypeId, Schema,
    SchemaValue,
};
use thiserror::Error;

use super::{MigrationDocumentSet, compact};
use crate::{
    authoring::{
        PrefabInstance, RawRon, SceneAssetRecord, SceneComponent, SceneDocument, SceneEntity,
        prefab::{
            PrefabOverridePath, decode_override_value, encode_override_value,
            expand_prefabs_for_editor, resolve_prefab_variant_chain,
        },
    },
    spatial::{RenderOrder2d, Transform},
};

#[derive(Clone, Copy, nara_reflect::Schema)]
#[schema(crate = "nara_reflect", id = "nara.Transform2d", version = 1, default)]
struct PlanarSource {
    translation: Vec2,
    rotation: f32,
    scale: Vec2,
    z: f32,
}

impl Default for PlanarSource {
    fn default() -> Self {
        Self {
            translation: Vec2::ZERO,
            rotation: 0.0,
            scale: Vec2::ONE,
            z: 0.0,
        }
    }
}

impl PlanarSource {
    fn transform(self) -> Transform {
        Transform::from_translation(self.translation.extend(0.0))
            .with_rotation_z(self.rotation)
            .with_scale(self.scale.extend(1.0))
    }
}

#[derive(Clone, Copy, nara_reflect::Schema)]
#[schema(crate = "nara_reflect", id = "nara.Transform3d", version = 1, default)]
struct VolumetricSource {
    translation: Vec3,
    rotation: Quat,
    scale: Vec3,
}

impl Default for VolumetricSource {
    fn default() -> Self {
        Self {
            translation: Vec3::ZERO,
            rotation: Quat::IDENTITY,
            scale: Vec3::ONE,
        }
    }
}

impl From<VolumetricSource> for Transform {
    fn from(value: VolumetricSource) -> Self {
        Self {
            translation: value.translation,
            rotation: value.rotation,
            scale: value.scale,
        }
    }
}

#[derive(Debug, Error)]
pub enum SpatialSourceMigrationError {
    #[error("{location}: {message}")]
    Invalid { location: String, message: String },
    #[error(
        "document {document}, entity {entity}, field {field}: migration changes the effective world pose"
    )]
    WorldPoseChanged {
        document: DocumentId,
        entity: EntityUuid,
        field: &'static str,
    },
}

type Error = SpatialSourceMigrationError;
type Assets = BTreeMap<String, SceneAssetRecord>;
type Components = BTreeMap<ComponentTypeId, SceneComponent>;

fn invalid(location: impl ToString, message: impl ToString) -> Error {
    Error::Invalid {
        location: location.to_string(),
        message: message.to_string(),
    }
}

/// Atomically rewrites scene documents, prefab layers and track targets. Supply referenced prefab
/// sources in the same set so both versions can be expanded and compared before committing.
/// Track targets carry paths only. Pass the source entity IDs bound to retired depth tracks
/// in `depth_track_targets` so the migration can keep their order component even at zero depth.
/// The animation source migrator converts the corresponding keys.
pub fn migrate_spatial_sources(
    sources: &mut MigrationDocumentSet,
    schemas: &ComponentSchemaCatalog,
    depth_track_targets: &BTreeSet<EntityUuid>,
) -> Result<(), SpatialSourceMigrationError> {
    let schemas = super::camera::with_legacy(schemas).map_err(|e| invalid("camera catalog", e))?;
    let catalog = |mut builtins: Vec<ComponentSchema>| {
        builtins.extend(
            schemas
                .components()
                .iter()
                .filter(|schema| {
                    !matches!(
                        schema.id().as_str(),
                        PlanarSource::COMPONENT_ID | VolumetricSource::COMPONENT_ID
                    ) && schema.id().as_str() != Transform::COMPONENT_ID
                        && schema.id().as_str() != RenderOrder2d::COMPONENT_ID
                })
                .cloned(),
        );
        ComponentSchemaCatalog::from_components(builtins).map_err(|e| invalid("spatial catalog", e))
    };
    let schema =
        |result: Result<ComponentSchema, _>| result.map_err(|e| invalid("spatial catalog", e));
    let unified = vec![
        schema(Transform::type_schema())?,
        schema(RenderOrder2d::type_schema())?,
    ];
    let new_catalog = catalog(unified.clone())?;
    let mut old = unified;
    old.push(schema(PlanarSource::type_schema())?);
    old.push(schema(VolumetricSource::type_schema())?);
    let old_catalog = catalog(old)?;
    let mut original = sources.clone();
    for document in original
        .documents
        .iter_mut()
        .chain(original.prefabs.values_mut())
    {
        let location = document.id;
        let assets = &document.assets;
        for row in document.entities.iter_mut().chain(
            document
                .variant
                .iter_mut()
                .flat_map(|v| &mut v.added_children),
        ) {
            bind_retired(&mut row.components, assets, &old_catalog)
                .map_err(|e| invalid(format!("document {location}, entity {}", row.id), e))?;
            if let Some(mount) = &mut row.prefab {
                bind_retired(&mut mount.added_components, assets, &old_catalog)
                    .map_err(|e| invalid(format!("document {location}, mount {}", row.id), e))?;
            }
        }
    }
    let mut staged = original.clone();
    let mut depth_targets = depth_track_targets.clone();
    for doc in original.documents.iter().chain(original.prefabs.values()) {
        for row in doc
            .entities
            .iter()
            .chain(doc.variant.iter().flat_map(|v| &v.added_children))
        {
            if let Some(mount) = &row.prefab {
                let owns_planar =
                    [&row.components, &mount.added_components]
                        .iter()
                        .any(|records| {
                            records.contains_key(&ComponentTypeId::new(PlanarSource::COMPONENT_ID))
                        });
                collect_depth_targets(
                    mount.asset,
                    &mount.overrides,
                    &original,
                    &old_catalog,
                    &mut depth_targets,
                    owns_planar.then_some(row.id),
                )?;
            }
        }
        if let Some(variant) = &doc.variant {
            collect_depth_targets(
                variant.base_prefab,
                &variant.overrides,
                &original,
                &old_catalog,
                &mut depth_targets,
                None,
            )?;
        }
    }
    let context = MigrationContext {
        sources: &original,
        old_catalog: &old_catalog,
        new_catalog: &new_catalog,
        depth_targets: &depth_targets,
    };
    for document in staged
        .documents
        .iter_mut()
        .chain(staged.prefabs.values_mut())
    {
        let id = document.id;
        for row in document.entities.iter_mut().chain(
            document
                .variant
                .iter_mut()
                .flat_map(|v| &mut v.added_children),
        ) {
            let location = format!("document {id}, entity {}", row.id);
            let needs_depth = depth_targets.contains(&row.id);
            if let Some(mount) = &mut row.prefab {
                context
                    .rewrite_mount_components(
                        &mut row.components,
                        mount,
                        needs_depth,
                        &document.assets,
                    )
                    .map_err(|e| invalid(&location, e))?;
                rewrite_overrides(
                    &mut mount.overrides,
                    &document.assets,
                    &old_catalog,
                    &new_catalog,
                )
                .map_err(|e| invalid(&location, e))?;
            } else {
                rewrite_components(&mut row.components, needs_depth)
                    .map_err(|e| invalid(&location, e))?;
            }
        }
        if let Some(variant) = &mut document.variant {
            rewrite_overrides(
                &mut variant.overrides,
                &document.assets,
                &old_catalog,
                &new_catalog,
            )
            .map_err(|e| invalid(id, e))?;
        }
    }
    let mut tracks = Vec::new();
    for track in &staged.animation_tracks {
        if !retired(&track.component) {
            tracks.push(track.clone());
            continue;
        }
        for (component, path) in spatial_track_destinations(&track.component, &track.field_path) {
            let mut next = track.clone();
            next.component = component;
            next.field_path = path;
            tracks.push(next);
        }
    }
    staged.animation_tracks = tracks;
    staged.path_versions.retain(|id, _| !retired(id));
    if *sources == staged {
        return Ok(());
    }

    let load_before = |id| {
        original
            .prefabs
            .get(&id)
            .cloned()
            .ok_or("missing prefab source")
    };
    let load_after = |id| {
        staged
            .prefabs
            .get(&id)
            .cloned()
            .ok_or("missing prefab source")
    };
    for (before, after) in original.documents.iter().zip(&staged.documents) {
        let a = expand_prefabs_for_editor(before, &old_catalog, load_before)
            .map_err(|e| invalid(before.id, e))?;
        let b = expand_prefabs_for_editor(after, &new_catalog, load_after)
            .map_err(|e| invalid(after.id, e))?;
        validate_poses(&a.document, &b.document)?;
    }
    for (&asset, before) in &original.prefabs {
        let a = resolve_prefab_variant_chain(asset, before, &old_catalog, load_before)
            .map_err(|e| invalid(before.id, e))?;
        let b =
            resolve_prefab_variant_chain(asset, &staged.prefabs[&asset], &new_catalog, load_after)
                .map_err(|e| invalid(before.id, e))?;
        let a = expand_prefabs_for_editor(&a, &old_catalog, load_before)
            .map_err(|e| invalid(before.id, e))?;
        let b = expand_prefabs_for_editor(&b, &new_catalog, load_after)
            .map_err(|e| invalid(before.id, e))?;
        validate_poses(&a.document, &b.document)?;
    }
    // Decoding old camera columns is only for inspecting effective spatial requirements.
    // Spatial migration preserves row order, prefab ownership and non-spatial payloads.
    let restore = |raw: &Components, out: &mut Components| {
        for (id, value) in raw {
            if super::camera::legacy_id(id.as_str()) {
                out.insert(id.clone(), value.clone());
            }
        }
    };
    for (raw, out) in sources
        .documents
        .iter()
        .chain(sources.prefabs.values())
        .zip(
            staged
                .documents
                .iter_mut()
                .chain(staged.prefabs.values_mut()),
        )
    {
        let rows = raw
            .entities
            .iter()
            .chain(raw.variant.iter().flat_map(|v| &v.added_children));
        for (a, b) in rows.zip(
            out.entities
                .iter_mut()
                .chain(out.variant.iter_mut().flat_map(|v| &mut v.added_children)),
        ) {
            debug_assert_eq!(a.id, b.id);
            restore(&a.components, &mut b.components);
            if let (Some(a), Some(b)) = (&a.prefab, &mut b.prefab) {
                restore(&a.added_components, &mut b.added_components);
            }
        }
    }
    *sources = staged;
    Ok(())
}

pub(super) fn retired_path(key: &str) -> bool {
    key.contains(PlanarSource::COMPONENT_ID) || key.contains(VolumetricSource::COMPONENT_ID)
}

pub(super) fn retired(id: &ComponentTypeId) -> bool {
    matches!(
        id.as_str(),
        PlanarSource::COMPONENT_ID | VolumetricSource::COMPONENT_ID
    )
}

fn is_depth(component: &ComponentTypeId, path: &ComponentFieldPath) -> bool {
    component.as_str() == PlanarSource::COMPONENT_ID && path.to_string() == "z"
}

/// Maps a spatial animation binding. Whole planar translation and scale return X and Y in order.
#[must_use]
pub fn spatial_track_destinations(
    component: &ComponentTypeId,
    path: &ComponentFieldPath,
) -> Vec<(ComponentTypeId, ComponentFieldPath)> {
    let id = ComponentTypeId::new(Transform::COMPONENT_ID);
    if component.as_str() == VolumetricSource::COMPONENT_ID {
        return vec![(id, path.clone())];
    }
    if component.as_str() != PlanarSource::COMPONENT_ID {
        return vec![(component.clone(), path.clone())];
    }
    match path.to_string().as_str() {
        "z" => vec![(
            ComponentTypeId::new(RenderOrder2d::COMPONENT_ID),
            ComponentFieldPath::from_fields(["sub_order"]),
        )],
        "rotation" => vec![(id, ComponentFieldPath::from_fields(["rotation_z"]))],
        field @ ("translation" | "scale") => ["x", "y"]
            .into_iter()
            .map(|axis| (id.clone(), ComponentFieldPath::from_fields([field, axis])))
            .collect(),
        _ => vec![(id, path.clone())],
    }
}

fn collect_depth_targets(
    asset: AssetId,
    overrides: &BTreeMap<String, RawRon>,
    sources: &MigrationDocumentSet,
    catalog: &ComponentSchemaCatalog,
    targets: &mut BTreeSet<EntityUuid>,
    local_root: Option<EntityUuid>,
) -> Result<(), Error> {
    for address in overrides.keys() {
        let Ok(path) = PrefabOverridePath::parse(address, catalog) else {
            continue;
        };
        if !is_depth(path.component(), path.field()) {
            continue;
        }
        if path.child_path().is_empty()
            && let Some(root) = local_root
        {
            targets.insert(root);
            continue;
        }
        retain_depth_target(asset, path.child_path(), sources, catalog, targets)
            .map_err(|error| invalid(address, error))?;
    }
    Ok(())
}

fn retain_depth_target(
    asset: AssetId,
    path: &[EntityUuid],
    sources: &MigrationDocumentSet,
    catalog: &ComponentSchemaCatalog,
    targets: &mut BTreeSet<EntityUuid>,
) -> Result<(), String> {
    let (root, expanded) = expand_mounted_asset(asset, sources, catalog)?;
    let load = |id| {
        sources
            .prefabs
            .get(&id)
            .cloned()
            .ok_or("missing prefab source")
    };
    let target = expanded
        .resolve_target(root, path)
        .ok_or("missing prefab target")?;
    let planar = ComponentTypeId::new(PlanarSource::COMPONENT_ID);
    for (mount, asset) in expanded.mount_chain(root, path) {
        if let Some(local) = expanded.local_entity_reference_in(mount, asset, target.id) {
            let source = load(asset)?;
            let resolved = resolve_prefab_variant_chain(asset, &source, catalog, load)
                .map_err(|e| e.to_string())?;
            if resolved.entities.iter().any(|row| {
                row.id == local
                    && (row.components.contains_key(&planar)
                        || requirements::implicit_poses(&row.components).0
                        || row.prefab.as_ref().is_some_and(|mount| {
                            mount.added_components.contains_key(&planar)
                                || requirements::implicit_poses(&mount.added_components).0
                        }))
            }) {
                targets.insert(local);
                return Ok(());
            }
        }
    }
    Err("prefab depth override has no authored planar transform".to_owned())
}

pub(super) fn expand_mounted_asset(
    asset: AssetId,
    sources: &MigrationDocumentSet,
    catalog: &ComponentSchemaCatalog,
) -> Result<(EntityUuid, crate::authoring::prefab::ExpandedScene), String> {
    let load = |id| {
        sources
            .prefabs
            .get(&id)
            .cloned()
            .ok_or("missing prefab source")
    };
    let source = load(asset)?;
    let resolved =
        resolve_prefab_variant_chain(asset, &source, catalog, load).map_err(|e| e.to_string())?;
    let root = resolved
        .entities
        .iter()
        .find(|row| row.parent.is_none())
        .ok_or("missing prefab root")?
        .id;
    let mut wrapper = SceneDocument::new(source.id);
    let mut mount = SceneEntity::new(root, "");
    mount.prefab = Some(PrefabInstance::new(asset));
    wrapper.entities.push(mount);
    let expanded = expand_prefabs_for_editor(&wrapper, catalog, load).map_err(|e| e.to_string())?;
    Ok((root, expanded))
}

struct MigrationContext<'a> {
    sources: &'a MigrationDocumentSet,
    old_catalog: &'a ComponentSchemaCatalog,
    new_catalog: &'a ComponentSchemaCatalog,
    depth_targets: &'a BTreeSet<EntityUuid>,
}

impl MigrationContext<'_> {
    fn rewrite_mount_components(
        &self,
        components: &mut Components,
        mount: &mut PrefabInstance,
        needs_depth: bool,
        assets: &Assets,
    ) -> Result<(), String> {
        let legacy_edits = components
            .keys()
            .chain(mount.added_components.keys())
            .chain(&mount.removed_components)
            .any(retired);
        if !legacy_edits && !needs_depth {
            return Ok(());
        }
        let (root_id, base) = expand_mounted_asset(mount.asset, self.sources, self.old_catalog)?;
        let root = base
            .resolve_target(root_id, &[])
            .ok_or("missing prefab root")?;
        let planar = ComponentTypeId::new(PlanarSource::COMPONENT_ID);
        let volume = ComponentTypeId::new(VolumetricSource::COMPONENT_ID);
        let transform = ComponentTypeId::new(Transform::COMPONENT_ID);
        let order = ComponentTypeId::new(RenderOrder2d::COMPONENT_ID);
        let spatial = [&planar, &volume, &transform, &order];
        let mut inherited: Components = root
            .components
            .iter()
            .filter(|(id, _)| spatial.contains(id))
            .map(|(id, record)| (id.clone(), record.clone()))
            .collect();
        let inherited_depth = base
            .mount_chain(root_id, &[])
            .into_iter()
            .any(|(mount, asset)| {
                base.local_entity_reference_in(mount, asset, root_id)
                    .is_some_and(|id| self.depth_targets.contains(&id))
            });
        let mut migrated_base = inherited.clone();
        rewrite_components(&mut migrated_base, inherited_depth)?;
        if !legacy_edits {
            if !components.contains_key(&order) && !mount.added_components.contains_key(&order) {
                if migrated_base.contains_key(&order) {
                    mount.removed_components.remove(&order);
                } else {
                    write(components, &RenderOrder2d::default())?;
                }
            }
            return Ok(());
        }
        let mut scene_owned = BTreeSet::new();
        let mut owned = BTreeSet::new();
        for &id in &spatial {
            if mount.removed_components.remove(id) {
                inherited.remove(id);
            }
            if components.contains_key(id) {
                scene_owned.insert(id.clone());
            }
            for records in [&mut *components, &mut mount.added_components] {
                if let Some(record) = records.remove(id) {
                    if inherited.insert(id.clone(), record).is_some() {
                        return Err(format!("duplicate component {id} on prefab root"));
                    }
                    owned.insert(id.clone());
                }
            }
        }
        let mut edited = BTreeSet::new();
        for (key, raw) in &mount.overrides {
            let Ok(path) = PrefabOverridePath::parse(key, self.old_catalog) else {
                continue;
            };
            if !path.child_path().is_empty() || !spatial.contains(&path.component()) {
                continue;
            }
            let record = inherited
                .get_mut(path.component())
                .ok_or_else(|| format!("missing component at override {key}"))?;
            let mut value = record
                .value()
                .ok_or("opaque root spatial component")?
                .clone();
            let replacement = decode_override_value(&path, raw, self.old_catalog, assets)
                .map_err(|e| e.to_string())?;
            value
                .set_path(path.field(), replacement)
                .map_err(|e| format!("override {key}: {e}"))?;
            *record = SceneComponent::known(record.version(), value);
            edited.insert(key.clone());
        }
        let retains_depth = inherited_depth && inherited.contains_key(&planar);
        rewrite_components(&mut inherited, needs_depth || retains_depth)?;
        for key in edited {
            mount.overrides.remove(&key);
        }
        for (id, source_ids) in [
            (&transform, &[&planar, &volume, &transform][..]),
            (&order, &[&planar, &order][..]),
        ] {
            let owns_fields = source_ids.iter().any(|id| owned.contains(*id));
            let owned_by_row = source_ids.iter().any(|id| scene_owned.contains(*id));
            match (migrated_base.get(id), inherited.remove(id)) {
                (Some(_), None) => {
                    mount.removed_components.insert(id.clone());
                }
                (None, Some(record)) if owned_by_row || (id == &order && needs_depth) => {
                    components.insert(id.clone(), record);
                }
                (None, Some(record)) => {
                    mount.added_components.insert(id.clone(), record);
                }
                (Some(before), Some(after)) => {
                    self.transfer_root_fields(
                        id,
                        before,
                        &after,
                        &mut mount.overrides,
                        assets,
                        owns_fields,
                    )?;
                }
                (None, None) => {}
            }
        }
        Ok(())
    }

    fn transfer_root_fields(
        &self,
        id: &ComponentTypeId,
        before: &SceneComponent,
        after: &SceneComponent,
        overrides: &mut BTreeMap<String, RawRon>,
        assets: &Assets,
        owns_fields: bool,
    ) -> Result<(), String> {
        if before == after && !owns_fields {
            return Ok(());
        }
        let schema = self
            .new_catalog
            .get(id.as_str())
            .ok_or("missing destination schema")?;
        let before = before.value().ok_or("opaque inherited spatial component")?;
        let after = after.value().ok_or("opaque spatial component")?;
        for field in schema.fields() {
            let current = after.get_path(field.path()).map_err(|e| e.to_string())?;
            if !owns_fields
                && before
                    .get_path(field.path())
                    .is_ok_and(|old| old == current)
            {
                continue;
            }
            let path = PrefabOverridePath::new([], id.clone(), field.path().clone())
                .map_err(|e| e.to_string())?;
            let raw = encode_override_value(&path, current, self.new_catalog, assets)
                .map_err(|e| e.to_string())?;
            overrides.insert(path.canonical_key(self.new_catalog), raw);
        }
        Ok(())
    }
}

fn bind_retired(
    components: &mut Components,
    assets: &Assets,
    catalog: &ComponentSchemaCatalog,
) -> Result<(), String> {
    for (id, component) in components.iter_mut().filter(|(id, _)| {
        retired(id) || super::camera::legacy_id(id.as_str()) && catalog.get(id.as_str()).is_some()
    }) {
        let schema = catalog.get(id.as_str()).unwrap();
        if component.version() != schema.version() {
            return Err(format!("unsupported source version for {id}"));
        }
        let value = match component {
            SceneComponent::Unknown(raw) => {
                compact::decode_component(&raw.raw, schema, assets).map_err(|e| e.to_string())?
            }
            SceneComponent::Known { value, .. } => schema
                .with_defaults(value.clone())
                .map_err(|e| e.to_string())?,
        };
        *component = SceneComponent::known(schema.version(), value);
    }
    Ok(())
}

fn read<T: Schema>(components: &Components) -> Result<Option<T>, String> {
    components
        .get(&ComponentTypeId::new(T::COMPONENT_ID))
        .map(SceneComponent::typed::<T>)
        .transpose()
        .map_err(|e| e.to_string())
}

fn write<T: Schema>(components: &mut Components, value: &T) -> Result<(), String> {
    let schema = T::type_schema().map_err(|e| e.to_string())?;
    let record = SceneComponent::known(
        schema.version(),
        value.encode_component().map_err(|e| e.to_string())?,
    );
    components.insert(schema.id().clone(), record);
    Ok(())
}

fn equivalent(a: Transform, b: Transform) -> bool {
    a.translation == b.translation
        && a.scale == b.scale
        && (a.rotation == b.rotation || a.rotation == -b.rotation)
}

fn rewrite_components(components: &mut Components, needs_depth: bool) -> Result<(), String> {
    let planar = read::<PlanarSource>(components)?;
    if components.keys().any(retired)
        && let Some(local) = select_local(components)?
    {
        write(components, &local)?;
    }
    if needs_depth || planar.is_some_and(|planar| planar.z != 0.0) {
        let order = read::<RenderOrder2d>(components)?.unwrap_or(RenderOrder2d {
            sub_order: planar.map_or(0.0, |local| local.z),
            ..Default::default()
        });
        if planar.is_some_and(|local| order.sub_order != local.z) {
            return Err("conflicting RenderOrder2d.sub_order".to_owned());
        }
        write(components, &order)?;
    }
    components.retain(|id, _| !retired(id));
    Ok(())
}

fn select_local(components: &Components) -> Result<Option<Transform>, String> {
    let mut candidates = [
        read::<PlanarSource>(components)?.map(PlanarSource::transform),
        read::<VolumetricSource>(components)?.map(Transform::from),
        read::<Transform>(components)?,
    ]
    .into_iter()
    .flatten();
    let local = candidates.next();
    if local.is_some_and(|local| candidates.any(|other| !equivalent(local, other))) {
        return Err("conflicting Transform translation, rotation or scale".to_owned());
    }
    Ok(local)
}

fn rewrite_overrides(
    overrides: &mut BTreeMap<String, RawRon>,
    assets: &Assets,
    old: &ComponentSchemaCatalog,
    new: &ComponentSchemaCatalog,
) -> Result<(), String> {
    for (key, raw) in overrides.clone() {
        let Some(tail) = key.rsplit('/').next() else {
            continue;
        };
        if ![PlanarSource::COMPONENT_ID, VolumetricSource::COMPONENT_ID]
            .iter()
            .any(|id| {
                tail.strip_prefix(id)
                    .is_some_and(|suffix| suffix.starts_with('.') || suffix.starts_with("::"))
            })
        {
            continue;
        }
        let path =
            PrefabOverridePath::parse(&key, old).map_err(|e| format!("override {key}: {e}"))?;
        let field = path.field().to_string();
        let value = decode_override_value(&path, &raw, old, assets)
            .map_err(|e| format!("override {key}: {e}"))?;
        let (id, field, value) = if path.component().as_str() == PlanarSource::COMPONENT_ID {
            match field.as_str() {
                "z" => (RenderOrder2d::COMPONENT_ID, "sub_order".to_owned(), value),
                "rotation" => {
                    let radians =
                        f32::decode((&value).into(), "rotation").map_err(|e| e.to_string())?;
                    (
                        Transform::COMPONENT_ID,
                        field,
                        Quat::from_rotation_z(radians)
                            .encode()
                            .map_err(|e| e.to_string())?,
                    )
                }
                "translation" | "scale" => {
                    let v = Vec2::decode((&value).into(), &field).map_err(|e| e.to_string())?;
                    let value = v
                        .extend(if field == "scale" { 1.0 } else { 0.0 })
                        .encode()
                        .map_err(|e| e.to_string())?;
                    (Transform::COMPONENT_ID, field, value)
                }
                _ => (Transform::COMPONENT_ID, field, value),
            }
        } else {
            (Transform::COMPONENT_ID, field, value)
        };
        let field: ComponentFieldPath = field
            .parse()
            .map_err(|e: nara_reflect::ComponentFieldPathParseError| e.to_string())?;
        let destination = PrefabOverridePath::new(
            path.child_path().iter().copied(),
            ComponentTypeId::new(id),
            field,
        )
        .map_err(|e| e.to_string())?;
        let target = destination.canonical_key(new);
        let replacement = encode_override_value(&destination, &value, new, assets)
            .map_err(|e| format!("override {key}: {e}"))?;
        if overrides
            .get(&target)
            .is_some_and(|existing| existing != &replacement)
        {
            return Err(format!("conflicting override {key} at {target}"));
        }
        overrides.remove(&key);
        overrides.insert(target, replacement);
    }
    Ok(())
}

#[derive(Clone, Copy, Default)]
struct WorldPose {
    planar: Affine2,
    volume: Affine3A,
    unified: Affine3A,
    migrated: Affine3A,
    order: f32,
    migrated_order: f32,
}

fn validate_poses(before: &SceneDocument, after: &SceneDocument) -> Result<(), Error> {
    const WORLD_TRANSLATION_ERROR: f32 = 1e-3;
    const ORDER_ERROR: f32 = 1e-5;
    const BASIS_ERROR: f32 = 1e-5;
    let old: BTreeMap<_, _> = before.entities.iter().map(|row| (row.id, row)).collect();
    let new: BTreeMap<_, _> = after.entities.iter().map(|row| (row.id, row)).collect();
    let has_legacy_pose = old.values().any(|row| row.components.keys().any(retired));
    let required_pose = |components| {
        let (planar, volume) = requirements::implicit_poses(components);
        (planar || volume).then_some(Transform::IDENTITY)
    };
    let mut resolved = BTreeMap::<EntityUuid, WorldPose>::new();
    let mut path = Vec::new();
    for row in old.values() {
        let mut cursor = Some(row.id);
        let mut world = loop {
            let Some(id) = cursor else {
                break WorldPose::default();
            };
            if let Some(&world) = resolved.get(&id) {
                break world;
            }
            let ancestor = old[&id];
            path.push(ancestor);
            cursor = ancestor.parent;
        };
        for ancestor in path.drain(..).rev() {
            let entity = ancestor.id;
            let location = || format!("document {}, entity {entity}", before.id);
            let decode_error = |e| invalid(location(), e);
            let migrated = &new[&entity].components;
            let prior = &ancestor.components;
            select_local(prior).map_err(decode_error)?;
            let (requires_planar, requires_volume) = requirements::implicit_poses(prior);
            let mut planar = read::<PlanarSource>(prior).map_err(decode_error)?;
            let mut volume = read::<VolumetricSource>(prior)
                .map_err(decode_error)?
                .map(Transform::from);
            let mut existing = read::<Transform>(prior).map_err(decode_error)?;
            if has_legacy_pose && existing.is_none() {
                planar = planar.or_else(|| requires_planar.then(PlanarSource::default));
                volume = volume.or_else(|| requires_volume.then_some(Transform::IDENTITY));
            } else if !has_legacy_pose {
                existing = existing.or_else(|| required_pose(prior));
            }
            let next = read::<Transform>(migrated)
                .map_err(decode_error)?
                .or_else(|| required_pose(migrated));
            let local_order = read::<RenderOrder2d>(prior).map_err(decode_error)?;
            let next_order = read::<RenderOrder2d>(migrated).map_err(decode_error)?;
            let changed = |field| Error::WorldPoseChanged {
                document: before.id,
                entity,
                field,
            };
            let compose = |affine: &mut Affine3A, local: Option<Transform>| {
                if let Some(local) = local {
                    *affine *= local.affine();
                }
            };
            if let Some(local) = planar {
                world.planar *= Affine2::from_scale_angle_translation(
                    local.scale,
                    local.rotation,
                    local.translation,
                );
            }
            compose(&mut world.volume, volume);
            compose(&mut world.unified, existing);
            compose(&mut world.migrated, next);
            let planar_affine = Affine3A::from_cols(
                world.planar.matrix2.x_axis.extend(0.0).into(),
                world.planar.matrix2.y_axis.extend(0.0).into(),
                Vec3::Z.into(),
                world.planar.translation.extend(0.0).into(),
            );
            for (present, field, original) in [
                (planar.is_some(), "planar affine", planar_affine),
                (volume.is_some(), "volumetric affine", world.volume),
                (existing.is_some(), "unified affine", world.unified),
            ] {
                if present
                    && (next.is_none()
                        || !original.is_finite()
                        || !world.migrated.is_finite()
                        || !original
                            .translation
                            .abs_diff_eq(world.migrated.translation, WORLD_TRANSLATION_ERROR)
                        || ![
                            original.matrix3.x_axis,
                            original.matrix3.y_axis,
                            original.matrix3.z_axis,
                        ]
                        .into_iter()
                        .zip([
                            world.migrated.matrix3.x_axis,
                            world.migrated.matrix3.y_axis,
                            world.migrated.matrix3.z_axis,
                        ])
                        .all(|(a, b)| {
                            a.abs_diff_eq(
                                b,
                                (BASIS_ERROR * a.abs().max_element().max(1.0)).min(1e-3),
                            )
                        }))
                {
                    return Err(changed(field));
                }
            }
            world.order += local_order.map_or_else(|| planar.map_or(0.0, |p| p.z), |o| o.sub_order);
            world.migrated_order += next_order.map_or(0.0, |o| o.sub_order);
            if !world.order.is_finite()
                || !world.migrated_order.is_finite()
                || (world.order - world.migrated_order).abs() > ORDER_ERROR
            {
                return Err(changed("sub_order"));
            }
            resolved.insert(entity, world);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
