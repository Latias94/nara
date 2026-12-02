use std::collections::BTreeMap;

use nara_core::{Affine3A, EntityUuid, Quat};
use nara_physics3d::{Collider3d, PhysicsPose3d};
use nara_reflect::{ComponentTypeId, Schema};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity},
    components::{Collider3dSource, RigidBody3dSource, Sensor3d},
    spatial::Transform3d,
};

use super::{NavBakeError, NavBakeGeometry};

impl NavBakeGeometry {
    /// Appends the solid static colliders of a flattened scene in entity UUID order.
    ///
    /// As in fixed physics, the world affine positions the collider and the authored orientations
    /// rotate it. Visual scale and shear do not change its shape. On failure the previous geometry
    /// is retained. Use [`super::bake_recipe_with_scene_overrides`] for source prefabs.
    pub fn extend_scene_document(&mut self, scene: &SceneDocument) -> Result<(), NavBakeError> {
        scene
            .validate()
            .map_err(|error| NavBakeError::Scene(Box::new(error)))?;
        let rows: BTreeMap<_, _> = scene.entities.iter().map(|row| (row.id, row)).collect();
        let transforms = world_transforms(&rows)?;
        let vertex_count = self.vertices.len();
        let triangle_count = self.indices.len();
        let collider_source = ComponentTypeId::new(Collider3dSource::COMPONENT_ID);
        for row in rows
            .into_values()
            .filter(|row| row.components.contains_key(&collider_source))
        {
            let (affine, orientation) = transforms[&row.id];
            let pose = PhysicsPose3d::new(affine.translation.into(), orientation);
            if let Err(error) = self.extend_scene_collider(row, pose) {
                self.vertices.truncate(vertex_count);
                self.indices.truncate(triangle_count);
                return Err(error);
            }
        }
        Ok(())
    }

    fn extend_scene_collider(
        &mut self,
        row: &SceneEntity,
        pose: PhysicsPose3d,
    ) -> Result<(), NavBakeError> {
        if typed::<Sensor3d>(row)?.is_some() {
            return Ok(());
        }
        if typed::<RigidBody3dSource>(row)?.is_some_and(|body| body.mode != "static") {
            return Ok(());
        }
        let Some(source) = typed::<Collider3dSource>(row)? else {
            return Ok(());
        };
        source
            .validate()
            .map_err(|error| NavBakeError::SceneComponent {
                entity: row.id,
                source: Box::new(error.into()),
            })?;
        let collider =
            Collider3d::from_source(&source).ok_or(NavBakeError::UnsupportedSceneCollider {
                entity: row.id,
                shape: source.shape,
            })?;
        self.extend_collider(&collider, pose)
    }
}

fn world_transforms(
    rows: &BTreeMap<EntityUuid, &SceneEntity>,
) -> Result<BTreeMap<EntityUuid, (Affine3A, Quat)>, NavBakeError> {
    let mut transforms = BTreeMap::new();
    let mut chain = Vec::new();
    for &id in rows.keys() {
        let mut current = Some(id);
        let (mut affine, mut orientation) = (Affine3A::IDENTITY, Quat::IDENTITY);
        while let Some(id) = current {
            if let Some(&cached) = transforms.get(&id) {
                (affine, orientation) = cached;
                break;
            }
            let row = rows[&id];
            chain.push(row);
            current = row.parent;
        }
        for row in chain.drain(..).rev() {
            if row.prefab.is_some() {
                return Err(NavBakeError::UnexpandedPrefab(row.id));
            }
            if let Some(local) = typed::<Transform3d>(row)? {
                if !local.rotation.is_finite() {
                    return Err(NavBakeError::InvalidSceneTransform(row.id));
                }
                affine *= local.affine();
                orientation *= local.orientation();
            }
            if !affine.is_finite() {
                return Err(NavBakeError::InvalidSceneTransform(row.id));
            }
            transforms.insert(row.id, (affine, orientation));
        }
    }
    Ok(transforms)
}

fn typed<T: Schema>(row: &SceneEntity) -> Result<Option<T>, NavBakeError> {
    row.typed().map_err(|error| NavBakeError::SceneComponent {
        entity: row.id,
        source: Box::new(error),
    })
}
