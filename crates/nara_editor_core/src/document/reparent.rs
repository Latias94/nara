use std::collections::{BTreeMap, BTreeSet, HashMap};

use nara_core::{Affine3A, AssetId, EntityUuid};
use nara_reflect::{ComponentSchemaCatalog, ComponentValue, Schema};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity},
    spatial::{OriginExempt, RenderOrder2d, Transform},
};

use super::{EditorError, EditorRegistry, edits::row_mut, prefabs};

#[derive(Clone, Copy, Default)]
struct WorldPose {
    affine: Affine3A,
    sub_order: f32,
    origin_exempt: bool,
    movable: bool,
}

// Portable catalogs do not export Bevy's native required-component graph. Mirror the
// built-in pose requirements and include SpriteSource, whose hydrated sprite owns a pose.
const SPATIAL_COMPONENTS: &[&str] = &[
    "nara.AreaLight3d",
    "nara.AtmosphereVolume",
    "nara.AudioListener3d",
    "nara.AudioReverbZone3d",
    "nara.Billboard3dSource",
    "nara.Bone2d",
    "nara.BoneSocket",
    "nara.Camera",
    "nara.CanvasGroup2d",
    "nara.ClipMask2d",
    "nara.Collider3dSource",
    "nara.ColliderGeometrySource",
    "nara.Decal3dSource",
    "nara.DirectionalLight",
    "nara.DirectionalLight2d",
    "nara.FloatingOrigin3d",
    "nara.FlyCamera3d",
    "nara.FogVolume3d",
    "nara.FoliageField3dSource",
    "nara.GiDirtyRegion3d",
    "nara.GiEmissiveProxy3d",
    "nara.GpuParticleEmitter2d",
    "nara.GpuParticleEmitter3d",
    "nara.HeroCloudVolume3d",
    "nara.IrradianceProbe3d",
    "nara.LightOccluder2d",
    "nara.LightOccluderShape2d",
    "nara.LodGroup3d",
    "nara.LookAtIk3d",
    "nara.Mesh2dSource",
    "nara.Mesh3d",
    "nara.MeshSkin2d",
    "nara.ModelScene3dSource",
    "nara.MultiMesh2d",
    "nara.MultiMesh3d",
    "nara.OrbitCamera3d",
    "nara.ParallaxLayer2d",
    "nara.ParticleEmitter2d",
    "nara.ParticleEmitter3dSource",
    "nara.PointLight",
    "nara.PointLight2d",
    "nara.RaycastVehicle3d",
    "nara.ReflectionProbe3dSource",
    "nara.RigidBody2d",
    "nara.RigidBody3d",
    "nara.Skeleton2d",
    "nara.SpatialAudio3d",
    "nara.Spline2d",
    "nara.Spline3d",
    "nara.SpotLight",
    "nara.SpotLight2d",
    "nara.SpringArm3d",
    "nara.SpringCollider3d",
    "nara.Sprite3dSource",
    "nara.SpriteSource",
    "nara.StreamingSource3d",
    "nara.StreamingVolume3d",
    "nara.SurfaceAccumulationShelter3d",
    "nara.SurfaceAccumulationWarmSource3d",
    "nara.TelephotoRig",
    "nara.Terrain3dSource",
    "nara.Text2d",
    "nara.TilemapSource",
    "nara.Trail2d",
    "nara.Trail3dSource",
    "nara.Transform",
    "nara.VehicleWheel3d",
    "nara.VirtualCamera",
    "nara.Water3d",
    "nara.WaterExclusion3d",
    "nara.WaterFloater3d",
    "nara.WorldInteractor3d",
    "nara.WorldUi3d",
];

fn spatial(row: &SceneEntity, catalog: &ComponentSchemaCatalog) -> bool {
    row.components.keys().any(|id| {
        if SPATIAL_COMPONENTS.binary_search(&id.as_str()).is_ok() {
            return true;
        }
        let requirements = catalog
            .get(id.as_str())
            .and_then(|schema| schema.attributes().get("required_components"));
        let Some(ComponentValue::List(ids)) = requirements else {
            return false;
        };
        ids.iter()
            .filter_map(ComponentValue::as_str)
            .any(|required| SPATIAL_COMPONENTS.binary_search(&required).is_ok())
    })
}

fn exempt(row: &SceneEntity) -> bool {
    row.components
        .keys()
        .any(|id| id.as_str() == OriginExempt::COMPONENT_ID)
}

pub(super) fn domain_changed(
    before: &SceneEntity,
    after: &SceneEntity,
    catalog: &ComponentSchemaCatalog,
) -> bool {
    exempt(before) != exempt(after) || spatial(before, catalog) != spatial(after, catalog)
}

pub(crate) fn validate_domains(
    scene: &SceneDocument,
    catalog: &ComponentSchemaCatalog,
) -> Result<(), EditorError> {
    if scene.entities.iter().any(exempt) {
        worlds(scene, catalog, false)?;
    }
    Ok(())
}

// Resolve each edge once, including when UUID order puts the deepest child first.
fn worlds(
    scene: &SceneDocument,
    catalog: &ComponentSchemaCatalog,
    pose: bool,
) -> Result<HashMap<EntityUuid, WorldPose>, EditorError> {
    let rows: HashMap<_, _> = scene.entities.iter().map(|row| (row.id, row)).collect();
    let mut resolved = HashMap::with_capacity(rows.len());
    let mut chain = Vec::new();
    for row in &scene.entities {
        let mut cursor = Some(row.id);
        let mut result = WorldPose::default();
        while let Some(id) = cursor {
            if let Some(state) = resolved.get(&id) {
                result = *state;
                break;
            }
            if chain.len() >= rows.len() {
                return Err(EditorError::UnrepresentableTransform(id));
            }
            let row = *rows.get(&id).ok_or(EditorError::MissingEntity(id))?;
            chain.push(row);
            cursor = row.parent;
        }
        for row in chain.drain(..).rev() {
            let marked = exempt(row);
            if marked && !result.origin_exempt && result.movable {
                return Err(EditorError::OriginDomainConflict(row.id));
            }
            result.origin_exempt |= marked;
            result.movable |= spatial(row, catalog);
            if pose {
                if let Some(transform) = row.typed::<Transform>()? {
                    result.affine *= transform.affine();
                    if !transform.rotation.is_finite() || !result.affine.is_finite() {
                        return Err(EditorError::UnrepresentableTransform(row.id));
                    }
                }
                if let Some(order) = row.typed::<RenderOrder2d>()? {
                    result.sub_order += order.sub_order;
                    if !result.sub_order.is_finite() {
                        return Err(EditorError::UnrepresentableRenderOrder(row.id));
                    }
                }
            }
            resolved.insert(row.id, result);
        }
    }
    Ok(resolved)
}

fn inverse_parent(affine: Affine3A, parent: Option<EntityUuid>) -> Result<Affine3A, EditorError> {
    let Some(parent) = parent else {
        return Ok(Affine3A::IDENTITY);
    };
    let determinant = affine.matrix3.determinant();
    if !determinant.is_finite() || determinant == 0.0 {
        return Err(EditorError::SingularParent(parent));
    }
    let inverse = affine.inverse();
    if !inverse.is_finite()
        || inverse
            .matrix3
            .to_cols_array()
            .iter()
            .any(|value| value.abs() > 1e7)
    {
        return Err(EditorError::SingularParent(parent));
    }
    Ok(inverse)
}

fn preserves_affine(expected: Affine3A, actual: Affine3A) -> bool {
    expected.translation.abs_diff_eq(actual.translation, 1e-3)
        && expected
            .matrix3
            .to_cols_array()
            .into_iter()
            .zip(actual.matrix3.to_cols_array())
            .all(|(expected, actual)| {
                expected.is_finite()
                    && actual.is_finite()
                    && (expected - actual).abs() <= 1e-5 * expected.abs().max(actual.abs()).max(1.0)
            })
}

pub(super) fn preserve_world(
    scene: &mut SceneDocument,
    registry: &EditorRegistry,
    sources: &BTreeMap<AssetId, SceneDocument>,
    entities: Vec<EntityUuid>,
    parent: Option<EntityUuid>,
) -> Result<(), EditorError> {
    let expanded = prefabs::expand_preview(scene, sources, registry)?;
    let view = expanded
        .as_ref()
        .map_or(&*scene, |projection| &projection.document);
    let moving = entities.into_iter().collect::<BTreeSet<_>>();
    let mut proposed = view.clone();
    for &id in &moving {
        row_mut(&mut proposed, id)?.parent = parent;
    }
    proposed.validate()?;
    let before = worlds(view, registry.catalog(), true)?;
    let destination = parent.map(|id| before[&id]).unwrap_or_default();
    let mut updates = BTreeMap::new();
    for &id in &moving {
        let row = prefabs::row(view, id).ok_or(EditorError::MissingEntity(id))?;
        if row.parent == parent {
            continue;
        }
        let old = before[&id];
        let sub_order = old.sub_order - destination.sub_order;
        if !sub_order.is_finite() || destination.sub_order + sub_order != old.sub_order {
            return Err(EditorError::UnrepresentableRenderOrder(id));
        }
        let mut order = row.typed::<RenderOrder2d>()?;
        if order.is_some() || sub_order != 0.0 {
            let order = order.get_or_insert_default();
            order.sub_order = sub_order;
            updates
                .entry(id)
                .or_insert_with(|| SceneEntity::new(id, &row.name))
                .set(order)?;
            row_mut(&mut proposed, id)?.set(order)?;
        }
    }
    let mut children = HashMap::<_, Vec<_>>::new();
    for row in &proposed.entities {
        if let Some(parent) = row.parent {
            children.entry(parent).or_default().push(row.id);
        }
    }
    let mut pending = moving.iter().copied().collect::<Vec<_>>();
    while let Some(id) = pending.pop() {
        let row = prefabs::row(view, id).ok_or(EditorError::MissingEntity(id))?;
        if moving.contains(&id) && row.parent == parent {
            continue;
        }
        // Relay nodes stay transform-free. Compensate the first authored pose on each branch.
        if !spatial(row, registry.catalog()) {
            if let Some(descendants) = children.get(&id) {
                pending.extend(
                    descendants
                        .iter()
                        .copied()
                        .filter(|child| !moving.contains(child)),
                );
            }
            continue;
        }
        let old = before[&id];
        let local = inverse_parent(destination.affine, parent)? * old.affine;
        let transform =
            Transform::try_from_affine(local).ok_or(EditorError::UnrepresentableTransform(id))?;
        if !preserves_affine(old.affine, destination.affine * transform.affine()) {
            return Err(EditorError::UnrepresentableTransform(id));
        }
        updates
            .entry(id)
            .or_insert_with(|| SceneEntity::new(id, &row.name))
            .set(&transform)?;
        row_mut(&mut proposed, id)?.set(&transform)?;
    }
    let after = worlds(&proposed, registry.catalog(), true)?;
    for row in &proposed.entities {
        if before[&row.id].origin_exempt != after[&row.id].origin_exempt {
            return Err(EditorError::OriginDomainConflict(row.id));
        }
    }
    for changes in updates.into_values() {
        for (component, value) in changes.components {
            prefabs::set_component(
                scene,
                sources,
                registry,
                expanded.as_ref(),
                changes.id,
                &component,
                &value,
            )?;
        }
    }
    for id in moving {
        row_mut(scene, id)?.parent = parent;
    }
    Ok(())
}
