//! Cross-column migration runs against a private copy of the entire prefab graph.
use super::*;
use crate::{
    authoring::{
        PrefabInstance,
        prefab::{expand_prefabs_for_editor, resolve_prefab_variant_chain},
    },
    components::{CameraKind, CameraSource},
};
use nara_core::{Vec2, Vec3};
use nara_reflect::{Schema, SchemaValue};
mod catalog;
use catalog::*;
type Columns = BTreeMap<ComponentTypeId, SceneComponent>;

type Assets = BTreeMap<String, SceneAssetRecord>;
#[derive(Debug, Error)]
#[error("camera migration blocked at {location}: {reason}")]
pub struct CameraSourceMigrationError {
    pub location: String,
    pub reason: String,
}
fn fail(place: impl ToString, reason: impl ToString) -> CameraSourceMigrationError {
    CameraSourceMigrationError {
        location: place.to_string(),
        reason: reason.to_string(),
    }
}
pub(super) fn legacy_id(id: &str) -> bool {
    IDS.iter().any(|p| p.0 == id)
}
fn relevant(id: &ComponentTypeId) -> bool {
    IDS.iter().any(|p| p.0 == id.as_str() || p.1 == id.as_str())
}
pub(super) fn with_legacy(
    schemas: &ComponentSchemaCatalog,
) -> Result<ComponentSchemaCatalog, String> {
    let mut all = schemas.components().to_vec();
    for schema in legacy()
        .map_err(|e| e.to_string())?
        .into_iter()
        .chain([CameraSource::type_schema().map_err(|e| e.to_string())?])
    {
        if schemas.get(schema.id().as_str()).is_none() {
            all.push(schema);
        }
    }
    ComponentSchemaCatalog::from_components(all).map_err(|e| e.to_string())
}
fn bind(
    columns: &mut Columns,
    catalog: &ComponentSchemaCatalog,
    assets: &Assets,
) -> Result<(), String> {
    for (id, record) in columns {
        if spatial::retired(id) {
            return Err("run migrate-spatial first".into());
        }
        if matches!(id.as_str(), "nara.Camera2d" | "nara.Camera3d") {
            return Err(format!("UnknownRetiredShape {id}, rewrite explicitly"));
        }
        if !legacy_id(id.as_str()) {
            continue;
        }
        let schema = catalog
            .get(id.as_str())
            .ok_or_else(|| format!("UnknownRetiredShape {id}, rewrite explicitly"))?;
        if record.version() != schema.version() {
            return Err(format!("unsupported version of {id}"));
        }
        let v = match record {
            SceneComponent::Unknown(raw) => compact::decode_component(&raw.raw, schema, assets)
                .map_err(|e| format!("{id}: {e}"))?,
            SceneComponent::Known { value, .. } => schema
                .with_defaults(value.clone())
                .map_err(|e| e.to_string())?,
        };
        *record = SceneComponent::known(schema.version(), v);
    }
    Ok(())
}
fn take<T: Schema>(c: &mut Columns) -> Result<Option<T>, String> {
    c.remove(&ComponentTypeId::new(T::COMPONENT_ID))
        .map(|v| v.typed::<T>())
        .transpose()
        .map_err(|e| e.to_string())
}
fn insert(c: &mut Columns, id: &str, record: SceneComponent) -> Result<(), String> {
    if c.insert(ComponentTypeId::new(id), record).is_some() {
        return Err(format!("conflicting {id} columns, split the entity"));
    }
    Ok(())
}
fn encode<T: SchemaValue>(v: T) -> Result<ComponentValue, String> {
    v.encode().map_err(|e| e.to_string())
}
fn fold(c: &mut Columns) -> Result<(), String> {
    let has = |name: &str| c.contains_key(&ComponentTypeId::new(name));
    let flat_brain = has(FlatBrain::COMPONENT_ID);
    let pbr_brain = has(PbrBrain::COMPONENT_ID);
    let needs_follow = (has(Bounds::COMPONENT_ID) || has(Framing::COMPONENT_ID))
        && !has(Follow::COMPONENT_ID)
        && !has("nara.CameraFollow");
    let flat = take::<Planar>(c)?;
    let pbr = take::<Spatial>(c)?;
    let lens = take::<Projection>(c)?;
    if lens.is_some() && pbr.is_none() {
        return Err("orphan projection requires a 3D camera".into());
    }
    if (flat.is_some() || flat_brain) && (pbr.is_some() || pbr_brain) {
        return Err("conflicting camera dimensions, split the entity".into());
    }
    let camera = if let Some(v) = flat {
        Some(CameraSource {
            enabled: v.active,
            orthographic_height: Some(v.viewport_height),
            clear_color: v.clear_color,
            order: v.order,
            ..CameraSource::flat_2d()
        })
    } else if let Some(v) = pbr {
        let l = lens.unwrap_or_default();
        Some(CameraSource {
            enabled: v.enabled,
            order: v.order,
            clear_color: v.clear_color,
            aspect_ratio: v.aspect_ratio,
            msaa_4x: v.msaa_4x,
            orthographic_height: l.orthographic_height,
            fov_y: l.fov_y,
            near: l.near,
            far: l.far,
            ..CameraSource::pbr_3d()
        })
    } else if flat_brain || pbr_brain {
        let k = ComponentTypeId::new(CameraSource::COMPONENT_ID);
        if let Some(record) = c.get(&k) {
            let v = record.typed::<CameraSource>().map_err(|e| e.to_string())?;
            if (v.pipeline == CameraKind::Pbr3d) != pbr_brain {
                return Err("brain dimension conflict".into());
            }
            None
        } else {
            Some(if flat_brain {
                CameraSource::flat_2d()
            } else {
                CameraSource::pbr_3d()
            })
        }
    } else {
        None
    };
    if let Some(camera) = camera {
        camera.validate().map_err(|e| e.to_string())?;
        insert(
            c,
            CameraSource::COMPONENT_ID,
            SceneComponent::known(
                CameraSource::type_schema()
                    .map_err(|e| e.to_string())?
                    .version(),
                camera.encode_component().map_err(|e| e.to_string())?,
            ),
        )?;
    }
    if needs_follow {
        insert(
            c,
            "nara.CameraFollow",
            SceneComponent::known(
                Follow::type_schema().map_err(|e| e.to_string())?.version(),
                Follow::default()
                    .encode_component()
                    .map_err(|e| e.to_string())?,
            ),
        )?;
    }
    for (old, new) in IDS {
        let Some(record) = c.remove(&ComponentTypeId::new(old)) else {
            continue;
        };
        let SceneComponent::Known {
            version,
            value: ComponentValue::Map(mut fields),
        } = record
        else {
            return Err(format!("UnknownRetiredShape {old}"));
        };
        match old {
            FlatShot::COMPONENT_ID | PbrShot::COMPONENT_ID => {
                let flat = old == FlatShot::COMPONENT_ID;
                fields.insert(
                    "kind".into(),
                    encode(if flat {
                        CameraKind::Flat2d
                    } else {
                        CameraKind::Pbr3d
                    })?,
                );
                let height = fields.remove("viewport_height").unwrap_or_default();
                fields.insert("height".into(), height);
                fields.entry("zoom".into()).or_default();
                let value = fields.entry("projection".into()).or_default();
                if *value != ComponentValue::Null {
                    let old = OldProjection::decode((&*value).into(), "projection")
                        .map_err(|e| e.to_string())?;
                    *value = encode(match old {
                        OldProjection::Perspective { fov_y, near, far } => {
                            ProjectionValue::Perspective { fov_y, near, far }
                        }
                        OldProjection::Orthographic {
                            viewport_height,
                            near,
                            far,
                        } => ProjectionValue::Orthographic {
                            height: viewport_height,
                            zoom: 1.,
                            near,
                            far,
                        },
                    })?;
                }
            }
            FlatShake::COMPONENT_ID => {
                let t = Vec2::decode((&fields["max_translation"]).into(), "max_translation")
                    .map_err(|e| e.to_string())?;
                let z = f32::decode((&fields["max_rotation"]).into(), "max_rotation")
                    .map_err(|e| e.to_string())?;
                fields.insert("max_translation".into(), encode(t.extend(0.))?);
                fields.insert("max_rotation".into(), encode(Vec3::new(0., 0., z))?);
            }
            Bounds::COMPONENT_ID => {
                let get = |k: &str| Vec2::decode((&fields[k]).into(), k).map_err(|e| e.to_string());
                let min = get("min")?;
                let max = get("max")?;
                if !min.cmple(max).all() {
                    return Err("invalid bounds".into());
                }
                fields =
                    BTreeMap::from([("bounds".into(), encode(BoundsValue::Rect { min, max })?)]);
            }
            _ => {}
        }
        insert(
            c,
            new,
            SceneComponent::known(version, ComponentValue::Map(fields)),
        )?;
    }
    Ok(())
}

fn selected(c: &Columns) -> Columns {
    c.iter()
        .filter(|(k, _)| relevant(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}
fn patch(
    mount: &mut PrefabInstance,
    row: &mut Columns,
    src: &MigrationDocumentSet,
    cat: &ComponentSchemaCatalog,
    assets: &Assets,
) -> Result<(), String> {
    let mut paths = BTreeMap::<Vec<EntityUuid>, Vec<_>>::new();
    for (key, raw) in mount.overrides.clone() {
        if spatial::retired_path(&key) {
            return Err("run migrate-spatial first".into());
        }
        if !IDS.iter().any(|(old, _)| key.contains(old)) {
            continue;
        }
        let path = PrefabOverridePath::parse(&key, cat).map_err(|e| format!("{key}: {e}"))?;
        if !legacy_id(path.component().as_str()) {
            continue;
        }
        let value =
            decode_override_value(&path, &raw, cat, assets).map_err(|e| format!("{key}: {e}"))?;
        paths
            .entry(path.child_path().to_vec())
            .or_default()
            .push((path, value));
        mount.overrides.remove(&key);
    }
    if row
        .keys()
        .chain(mount.added_components.keys())
        .chain(&mount.removed_components)
        .any(relevant)
    {
        paths.entry(vec![]).or_default();
    }
    if paths.is_empty() {
        return Ok(());
    }
    let (root, base) = spatial::expand_mounted_asset(mount.asset, src, cat)?;
    for (child, edits) in paths {
        let target = base
            .resolve_target(root, &child)
            .ok_or_else(|| format!("missing target {child:?}"))?;
        let mut before = selected(&target.components);
        let mut after = before.clone();
        let mut local = BTreeSet::new();
        if child.is_empty() {
            for k in mount
                .removed_components
                .clone()
                .iter()
                .filter(|k| relevant(k))
            {
                mount.removed_components.remove(k);
                after.remove(k);
                if k.as_str() == Spatial::COMPONENT_ID {
                    after.remove(&ComponentTypeId::new(Projection::COMPONENT_ID));
                }
            }
            local.extend(row.keys().filter(|k| relevant(k)).cloned());
            for map in [&mut *row, &mut mount.added_components] {
                for (k, v) in selected(map) {
                    map.remove(&k);
                    insert(&mut after, k.as_str(), v)?;
                }
            }
        }
        for (path, value) in edits {
            let record = after
                .get_mut(path.component())
                .ok_or_else(|| format!("missing {}", path.component()))?;
            let SceneComponent::Known { value: fields, .. } = record else {
                return Err("opaque camera".into());
            };
            fields
                .set_path(path.field(), value)
                .map_err(|e| e.to_string())?;
        }
        fold(&mut before)?;
        fold(&mut after)?;
        for k in before.keys().filter(|k| !after.contains_key(*k)) {
            mount.removed_components.insert(k.clone());
        }
        for (k, v) in after {
            let Some(prior) = before.get(&k) else {
                if local
                    .iter()
                    .any(|id| id == &k || IDS.contains(&(id.as_str(), k.as_str())))
                {
                    row.insert(k, v);
                } else {
                    mount.added_components.insert(k, v);
                }
                continue;
            };
            if prior == &v {
                continue;
            }
            let schema = cat
                .get(k.as_str())
                .ok_or_else(|| format!("missing target schema {k}"))?;
            for field in schema.fields() {
                let value = v
                    .value()
                    .ok_or("opaque destination")?
                    .get_path(field.path())
                    .map_err(|e| e.to_string())?;
                if prior.value().and_then(|v| v.get_path(field.path()).ok()) == Some(value) {
                    continue;
                }
                let dest = PrefabOverridePath::new(child.clone(), k.clone(), field.path().clone())
                    .map_err(|e| e.to_string())?;
                let key = dest.canonical_key(cat);
                let raw =
                    encode_override_value(&dest, value, cat, assets).map_err(|e| e.to_string())?;
                if mount.overrides.insert(key.clone(), raw).is_some() {
                    return Err(format!("override collision {key}"));
                }
            }
        }
    }
    Ok(())
}
/// Resolve every use of the track against the original expanded instances. A shared clip
/// cannot be rewritten if even one instance lacks its exact source column.
pub fn camera_track_destination<'a>(
    component: &str,
    path: &str,
    resolve: impl FnOnce() -> Vec<&'a crate::authoring::SceneEntity>,
) -> Result<(String, String), String> {
    let key = ComponentTypeId::new(component);
    if spatial::retired(&key) {
        return Err(format!("run migrate-spatial first for {component}.{path}"));
    }
    let Some(&(_, id)) = IDS.iter().find(|p| p.0 == component) else {
        return Ok((component.into(), path.into()));
    };
    let targets = resolve();
    if targets.is_empty() {
        return Err(format!("unresolved binding {component}.{path}"));
    }
    let catalog = with_legacy(&Default::default())?;
    for row in targets {
        let mut columns = row.components.clone();
        if row.prefab.is_some() || !columns.contains_key(&key) {
            return Err(format!(
                "unverified instance {} for {component}.{path}, split the clip",
                row.id
            ));
        }
        bind(&mut columns, &catalog, &Default::default())
            .and_then(|()| fold(&mut columns))
            .map_err(|e| format!("instance {} for {component}.{path}: {e}", row.id))?;
        if !columns.contains_key(&ComponentTypeId::new(id)) {
            return Err(format!("missing destination {id} on {}", row.id));
        }
    }
    let field = match (component, path) {
        ("nara.Camera2d" | "nara.Camera3d", _) => {
            return Err(format!("UnknownRetiredShape {component}"));
        }
        (Planar::COMPONENT_ID, "active") => "enabled",
        (Planar::COMPONENT_ID, "viewport_height") => "orthographic_height",
        (FlatShot::COMPONENT_ID, "viewport_height") => "height",
        (Bounds::COMPONENT_ID, _) | (PbrShot::COMPONENT_ID, "projection") => {
            return Err(format!("ambiguous enum branch {component}.{path}"));
        }
        (FlatShake::COMPONENT_ID, "max_rotation") => "max_rotation.z",
        _ => path,
    };
    let root = path.split('.').next().unwrap_or_default();
    if path != root {
        let axis = path.strip_prefix(root).unwrap_or_default();
        let supported = match root {
            "clear_color" => matches!(axis, ".r" | ".g" | ".b" | ".a"),
            "deadzone" | "margin" | "look_ahead" => matches!(axis, ".x" | ".y"),
            "max_translation" | "max_rotation" if component == PbrShake::COMPONENT_ID => {
                matches!(axis, ".x" | ".y" | ".z")
            }
            "max_translation" => matches!(axis, ".x" | ".y"),
            _ => false,
        };
        if !supported {
            return Err(format!("ambiguous camera binding {component}.{path}"));
        }
    }
    if !legacy().map_err(|e| e.to_string())?.iter().any(|s| {
        s.id().as_str() == component && s.fields().iter().any(|f| f.path().to_string() == root)
    }) {
        return Err(format!("unknown binding {component}.{path}"));
    }
    Ok((id.into(), field.into()))
}
fn snapshot(
    src: &MigrationDocumentSet,
    cat: &ComponentSchemaCatalog,
) -> Result<Vec<SceneDocument>, CameraSourceMigrationError> {
    let load = |id| src.prefabs.get(&id).cloned().ok_or("missing prefab");
    let mut result = Vec::new();
    let mut check = |doc: &SceneDocument| {
        let mut expanded =
            expand_prefabs_for_editor(doc, cat, load).map_err(|e| fail(doc.id, e))?;
        for row in &mut expanded.document.entities {
            let columns = row.components.keys().cloned().collect::<Vec<_>>();
            fold(&mut row.components).map_err(|e| {
                fail(
                    format!(
                        "{} {:?} {} {:?}",
                        doc.id,
                        expanded.provenance.get(&row.id),
                        row.id,
                        columns
                    ),
                    e,
                )
            })?;
        }
        result.push(expanded.document);
        Ok::<_, CameraSourceMigrationError>(())
    };
    for doc in &src.documents {
        check(doc)?;
    }
    for (&id, doc) in &src.prefabs {
        check(&resolve_prefab_variant_chain(id, doc, cat, load).map_err(|e| fail(id, e))?)?;
    }
    Ok(result)
}
pub fn migrate_camera_sources(
    src: &mut MigrationDocumentSet,
    schemas: &ComponentSchemaCatalog,
) -> Result<(), CameraSourceMigrationError> {
    migrate_camera_sources_with_bindings(src, schemas, |_| Vec::new())
}

fn prepare_camera_graph(
    src: &MigrationDocumentSet,
    schemas: &ComponentSchemaCatalog,
) -> Result<(MigrationDocumentSet, ComponentSchemaCatalog), CameraSourceMigrationError> {
    for (id, version) in &src.path_versions {
        if spatial::retired(id) {
            return Err(fail(id, "run migrate-spatial first"));
        }
        if legacy_id(id.as_str())
            && (*version != 1 || matches!(id.as_str(), "nara.Camera2d" | "nara.Camera3d"))
        {
            return Err(fail(
                id,
                format!("unsupported retired path schema v{version}"),
            ));
        }
    }
    let cat = with_legacy(schemas).map_err(|e| fail("catalog", e))?;
    let mut original = src.clone();
    for doc in original
        .documents
        .iter_mut()
        .chain(original.prefabs.values_mut())
    {
        for row in doc
            .entities
            .iter_mut()
            .chain(doc.variant.iter_mut().flat_map(|v| &mut v.added_children))
        {
            for map in std::iter::once(&mut row.components)
                .chain(row.prefab.iter_mut().map(|m| &mut m.added_components))
            {
                bind(map, &cat, &doc.assets)
                    .map_err(|e| fail(format!("{} {}", doc.id, row.id), e))?;
            }
        }
    }
    // An inherited projection belongs to its physical camera. Normalize removals before
    // expanding instances so the old snapshot never observes an artificial orphan.
    let camera = ComponentTypeId::new(Spatial::COMPONENT_ID);
    let projection = ComponentTypeId::new(Projection::COMPONENT_ID);
    let graph = original.clone();
    for doc in original
        .documents
        .iter_mut()
        .chain(original.prefabs.values_mut())
    {
        for row in doc
            .entities
            .iter_mut()
            .chain(doc.variant.iter_mut().flat_map(|v| &mut v.added_children))
        {
            let Some(mount) = &mut row.prefab else {
                continue;
            };
            if mount.removed_components.iter().any(spatial::retired) {
                return Err(fail(doc.id, "run migrate-spatial first"));
            }
            if !mount.removed_components.contains(&camera) {
                continue;
            }
            let location = format!("{} {} {}", doc.id, mount.asset, row.id);
            if row.components.contains_key(&projection)
                || mount.added_components.contains_key(&projection)
            {
                return Err(fail(location, "independent projection on removed camera"));
            }
            let (root, base) = spatial::expand_mounted_asset(mount.asset, &graph, &cat)
                .map_err(|e| fail(&location, e))?;
            if base
                .resolve_target(root, &[])
                .is_some_and(|r| r.components.contains_key(&projection))
            {
                mount.removed_components.insert(projection.clone());
            }
        }
    }
    for (asset, layer) in &original.prefabs {
        let Some(variant) = &layer.variant else {
            continue;
        };
        for field in variant
            .overrides
            .keys()
            .filter(|k| k.starts_with(Projection::COMPONENT_ID))
        {
            let mut chain = vec![asset.to_string()];
            let mut base = variant.base_prefab;
            let mut seen = BTreeSet::new();
            while seen.insert(base)
                && let Some(doc) = original.prefabs.get(&base)
            {
                chain.push(base.to_string());
                if let Some(next) = &doc.variant {
                    base = next.base_prefab;
                    continue;
                }
                if let Some(row) = doc.entities.iter().find(|r| r.parent.is_none())
                    && let Some(mount) = &row.prefab
                    && (row.components.contains_key(&projection)
                        || mount.added_components.contains_key(&projection))
                {
                    chain.extend([row.id.to_string(), mount.asset.to_string()]);
                    return Err(fail(
                        chain.join(" -> "),
                        format!(
                            "{field} spans a mounted camera and a local projection, split the instance or move the projection to the camera owner"
                        ),
                    ));
                }
                break;
            }
        }
    }
    Ok((original, cat))
}

/// Original rows and mount provenance after binding the legacy camera descriptors.
pub struct CameraBindingSnapshot {
    pub templates: BTreeMap<AssetId, SceneDocument>,
    pub scenes: Vec<crate::authoring::prefab::ExpandedScene>,
    pub prefabs: BTreeMap<AssetId, crate::authoring::prefab::ExpandedScene>,
}

pub fn camera_binding_snapshot(
    src: &MigrationDocumentSet,
    schemas: &ComponentSchemaCatalog,
) -> Result<CameraBindingSnapshot, CameraSourceMigrationError> {
    let (original, cat) = prepare_camera_graph(src, schemas)?;
    let load = |id| original.prefabs.get(&id).cloned().ok_or("missing prefab");
    let expand = |doc: &SceneDocument| {
        expand_prefabs_for_editor(doc, &cat, load).map_err(|e| fail(doc.id, e))
    };
    let scenes = original
        .documents
        .iter()
        .map(expand)
        .collect::<Result<_, _>>()?;
    let mut templates = BTreeMap::new();
    let mut prefabs = BTreeMap::new();
    for (&id, doc) in &original.prefabs {
        let template =
            resolve_prefab_variant_chain(id, doc, &cat, load).map_err(|e| fail(id, e))?;
        prefabs.insert(id, expand(&template)?);
        templates.insert(id, template);
    }
    Ok(CameraBindingSnapshot {
        templates,
        scenes,
        prefabs,
    })
}

/// The resolver supplies every original expanded target of each track, including shared uses.
pub fn migrate_camera_sources_with_bindings<'a>(
    src: &mut MigrationDocumentSet,
    schemas: &ComponentSchemaCatalog,
    mut resolve: impl FnMut(&str) -> Vec<&'a crate::authoring::SceneEntity>,
) -> Result<(), CameraSourceMigrationError> {
    let (original, cat) = prepare_camera_graph(src, schemas)?;
    let expected = snapshot(&original, &cat)?;
    let mut next = original.clone();
    for doc in next.documents.iter_mut().chain(next.prefabs.values_mut()) {
        for row in doc
            .entities
            .iter_mut()
            .chain(doc.variant.iter_mut().flat_map(|v| &mut v.added_children))
        {
            if let Some(mount) = &mut row.prefab {
                patch(mount, &mut row.components, &original, &cat, &doc.assets)
            } else {
                fold(&mut row.components)
            }
            .map_err(|e| fail(format!("{} {}", doc.id, row.id), e))?;
        }
        if let Some(variant) = &mut doc.variant {
            let mut mount = PrefabInstance::new(variant.base_prefab);
            mount.overrides = std::mem::take(&mut variant.overrides);
            patch(
                &mut mount,
                &mut Columns::new(),
                &original,
                &cat,
                &doc.assets,
            )
            .map_err(|e| fail(doc.id, e))?;
            variant.overrides = mount.overrides;
        }
    }
    for track in &mut next.animation_tracks {
        let (id, path) = camera_track_destination(
            track.component.as_str(),
            &track.field_path.to_string(),
            || resolve(&track.track_id),
        )
        .map_err(|e| fail(&track.track_id, e))?;
        track.component = ComponentTypeId::new(id);
        track.field_path = path
            .parse()
            .map_err(|e: nara_reflect::ComponentFieldPathParseError| fail(&track.track_id, e))?;
    }
    next.path_versions.retain(|id, _| !legacy_id(id.as_str()));
    if expected != snapshot(&next, &cat)? {
        return Err(fail(
            "expanded graph",
            "migration changed effective components or hierarchy",
        ));
    }
    *src = next;
    Ok(())
}

#[cfg(test)]
mod tests;
