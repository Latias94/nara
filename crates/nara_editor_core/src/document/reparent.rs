use std::collections::BTreeMap;

use nara_core::{Affine2, Affine3A, AssetId, EntityUuid, Mat3, Vec3};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity},
    spatial::{Transform2d, Transform3d},
};

use super::{EditorError, EditorRegistry, edits::row_mut, prefabs};

#[derive(Default)]
struct World {
    planar: Affine2,
    depth: f32,
    spatial: Affine3A,
}

fn world(scene: &SceneDocument, mut node: Option<EntityUuid>) -> Result<World, EditorError> {
    let mut result = World::default();
    let mut remaining = scene.entities.len();
    while let Some(id) = node {
        // A preceding command in the same batch may have introduced a cycle.
        remaining = remaining
            .checked_sub(1)
            .ok_or(EditorError::UnrepresentableTransform(id))?;
        let row = prefabs::row(scene, id).ok_or(EditorError::MissingEntity(id))?;
        if let Some(transform) = row.typed::<Transform2d>()? {
            result.planar = transform.affine() * result.planar;
            result.depth += transform.z;
        }
        if let Some(transform) = row.typed::<Transform3d>()? {
            result.spatial = transform.affine() * result.spatial;
        }
        node = row.parent;
    }
    Ok(result)
}

fn check_parent(determinant: f32, parent: Option<EntityUuid>) -> Result<(), EditorError> {
    if let Some(parent) = parent
        && (!determinant.is_finite() || determinant == 0.)
    {
        return Err(EditorError::SingularParent(parent));
    }
    Ok(())
}

fn planar_trs(local: Affine2, z: f32) -> Option<Transform2d> {
    // Match the spatial snapshot's signed-scale and shear policy.
    let embedded = Affine3A::from_mat3_translation(
        Mat3::from_cols(
            local.matrix2.x_axis.extend(0.),
            local.matrix2.y_axis.extend(0.),
            Vec3::Z,
        ),
        local.translation.extend(z),
    );
    let transform = Transform3d::try_from_affine(embedded)?;
    let x = transform.rotation * Vec3::X;
    Some(Transform2d {
        translation: local.translation,
        rotation: x.y.atan2(x.x),
        scale: transform.scale.truncate(),
        z,
    })
}

pub(super) fn preserve_world(
    scene: &mut SceneDocument,
    registry: &EditorRegistry,
    sources: &BTreeMap<AssetId, SceneDocument>,
    entities: Vec<EntityUuid>,
    parent: Option<EntityUuid>,
) -> Result<(), EditorError> {
    let expanded = prefabs::expand(scene, sources, registry)?;
    let view = expanded
        .as_ref()
        .map_or(&*scene, |projection| &projection.document);
    let destination = world(view, parent)?;
    // Resolve every source against the original hierarchy, including selections
    // containing both an ancestor and its child. Publish one scene patch.
    let mut updates = Vec::new();
    for id in entities {
        let row = prefabs::row(view, id).ok_or(EditorError::MissingEntity(id))?;
        if row.parent == parent {
            continue;
        }
        let old = world(view, Some(id))?;
        let mut changes = SceneEntity::new(id, &row.name);
        if row.typed::<Transform2d>()?.is_some() {
            check_parent(destination.planar.matrix2.determinant(), parent)?;
            let local = destination.planar.inverse() * old.planar;
            let transform = planar_trs(local, old.depth - destination.depth)
                .ok_or(EditorError::UnrepresentableTransform(id))?;
            changes.set(&transform)?;
        }
        if row.typed::<Transform3d>()?.is_some() {
            check_parent(destination.spatial.matrix3.determinant(), parent)?;
            let local = destination.spatial.inverse() * old.spatial;
            let transform = Transform3d::try_from_affine(local)
                .ok_or(EditorError::UnrepresentableTransform(id))?;
            changes.set(&transform)?;
        }
        updates.push(changes);
    }
    for changes in updates {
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
        row_mut(scene, changes.id)?.parent = parent;
    }
    Ok(())
}
