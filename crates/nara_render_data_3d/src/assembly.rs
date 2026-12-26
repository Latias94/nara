//! Headless, GPU-free ECS spawner for multi-part 3D mesh assemblies.
//!
//! Uses only neutral asset and scene descriptors (`AssetSlot<MeshAsset>`,
//! `AssetSlot<Material3dAsset>`, `Transform`, `Name`, shadow flags, `RenderLayers`) so
//! `nara_render_data_3d` stays free of procedural geometry dependencies.

use std::collections::BTreeSet;
use std::convert::Infallible;

use nara_asset::{
    AssetSlot, Handle,
    model::{Material3dAsset, MeshAsset},
};
use nara_ecs::{Component, Entity, EntityWorldMut, World};
use nara_render_data::RenderLayers;
use nara_scene::{
    Name,
    spatial::{ChildOf, Transform},
};

use crate::{Mesh3d, NotShadowCaster, NotShadowReceiver, StandardMaterial};

/// Neutral descriptor for spawning one child mesh entity within a 3D assembly.
#[derive(Debug, Clone, PartialEq)]
pub struct MeshAssemblyPartSpec {
    pub name: String,
    pub mesh: AssetSlot<MeshAsset>,
    pub material: AssetSlot<Material3dAsset>,
    pub cast_shadows: bool,
    pub receive_shadows: bool,
    pub local_transform: Transform,
    pub layers: Option<RenderLayers>,
}

impl MeshAssemblyPartSpec {
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        mesh: Handle<MeshAsset>,
        material: Handle<Material3dAsset>,
    ) -> Self {
        Self::from_slots(name, AssetSlot::handle(mesh), AssetSlot::handle(material))
    }

    #[must_use]
    pub fn from_slots(
        name: impl Into<String>,
        mesh: AssetSlot<MeshAsset>,
        material: AssetSlot<Material3dAsset>,
    ) -> Self {
        Self {
            name: name.into(),
            mesh,
            material,
            cast_shadows: true,
            receive_shadows: true,
            local_transform: Transform::IDENTITY,
            layers: None,
        }
    }

    #[must_use]
    pub const fn with_cast_shadows(mut self, enabled: bool) -> Self {
        self.cast_shadows = enabled;
        self
    }

    #[must_use]
    pub const fn with_receive_shadows(mut self, enabled: bool) -> Self {
        self.receive_shadows = enabled;
        self
    }

    #[must_use]
    pub const fn with_local_transform(mut self, transform: Transform) -> Self {
        self.local_transform = transform;
        self
    }

    #[must_use]
    pub fn with_layers(mut self, layers: impl Into<RenderLayers>) -> Self {
        self.layers = Some(layers.into());
        self
    }
}

/// One child entity created by [`spawn_mesh_assembly`] or [`try_spawn_mesh_assembly`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnedAssemblyPart3d {
    pub name: String,
    pub entity: Entity,
}

/// Handle record for the child entities spawned under an assembly root.
#[derive(Debug, Clone, PartialEq, Eq, Component)]
pub struct SpawnedMeshAssembly3d {
    pub root: Entity,
    pub parts: Vec<SpawnedAssemblyPart3d>,
}

impl SpawnedMeshAssembly3d {
    #[must_use]
    pub fn part(&self, name: &str) -> Option<Entity> {
        self.parts
            .iter()
            .find(|part| part.name == name)
            .map(|part| part.entity)
    }

    /// Despawns every part entity owned by this assembly handle.
    pub fn despawn(self, world: &mut World) {
        for part in self.parts.into_iter().rev() {
            let _ = world.despawn(part.entity);
        }
    }
}

/// Validation failure while spawning a [`MeshAssemblyPartSpec`] list.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MeshAssemblySpawnError {
    #[error("assembly parent entity {0} does not exist")]
    MissingParent(Entity),
    #[error("mesh assembly requires at least one part")]
    EmptyAssembly,
    #[error("assembly part {index} must have a non-empty name")]
    EmptyPartName { index: usize },
    #[error("assembly part {index} repeats name '{name}'")]
    DuplicatePartName { index: usize, name: String },
    #[error("assembly part {index} ('{name}') has a non-finite or zero-rotation transform")]
    InvalidTransform { index: usize, name: String },
}

/// Error returned by [`try_spawn_mesh_assembly`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MeshAssemblyTrySpawnError<E> {
    #[error(transparent)]
    Spawn(#[from] MeshAssemblySpawnError),
    #[error("assembly part {index} ('{name}') configurator failed: {source}")]
    PartCallback {
        index: usize,
        name: String,
        #[source]
        source: E,
    },
}

/// Spawns parented child entities for each [`MeshAssemblyPartSpec`] under `parent`.
///
/// Each child carries `ChildOf(parent)`, `Name`, `Mesh3d`, `StandardMaterial`, `Transform`,
/// optional `RenderLayers`, and `NotShadowCaster` / `NotShadowReceiver` markers when disabled.
/// Failure on any part rolls back every previously spawned child entity atomically.
pub fn spawn_mesh_assembly(
    world: &mut World,
    parent: Entity,
    parts: &[MeshAssemblyPartSpec],
) -> Result<SpawnedMeshAssembly3d, MeshAssemblySpawnError> {
    match try_spawn_mesh_assembly(world, parent, parts, |_, _, _| Ok::<(), Infallible>(())) {
        Ok(spawned) => Ok(spawned),
        Err(MeshAssemblyTrySpawnError::Spawn(err)) => Err(err),
        Err(MeshAssemblyTrySpawnError::PartCallback { source, .. }) => match source {},
    }
}

/// Spawns parented child entities for each [`MeshAssemblyPartSpec`] under `parent`, invoking
/// `on_part` on each newly created child entity.
///
/// All parts are validated before any child entity is spawned or `on_part` is invoked.
/// If `on_part` fails mid-spawn, every child entity already created in this call is despawned
/// immediately, leaving zero leaked entities.
pub fn try_spawn_mesh_assembly<E>(
    world: &mut World,
    parent: Entity,
    parts: &[MeshAssemblyPartSpec],
    mut on_part: impl FnMut(&mut EntityWorldMut<'_>, usize, &MeshAssemblyPartSpec) -> Result<(), E>,
) -> Result<SpawnedMeshAssembly3d, MeshAssemblyTrySpawnError<E>> {
    if world.get_entity(parent).is_err() {
        return Err(MeshAssemblySpawnError::MissingParent(parent).into());
    }
    if parts.is_empty() {
        return Err(MeshAssemblySpawnError::EmptyAssembly.into());
    }

    let mut seen_names = BTreeSet::new();
    for (index, part) in parts.iter().enumerate() {
        validate_part(index, part, &mut seen_names)?;
    }

    let mut spawned = Vec::with_capacity(parts.len());

    let result: Result<(), MeshAssemblyTrySpawnError<E>> = (|| {
        for (index, part) in parts.iter().enumerate() {
            let mut entity = world.spawn((
                ChildOf(parent),
                Name::new(part.name.clone()),
                Mesh3d(part.mesh.clone()),
                StandardMaterial(part.material.clone()),
                part.local_transform,
            ));
            if let Some(layers) = part.layers {
                entity.insert(layers);
            }
            if !part.cast_shadows {
                entity.insert(NotShadowCaster);
            }
            if !part.receive_shadows {
                entity.insert(NotShadowReceiver);
            }
            let entity_id = entity.id();
            spawned.push(SpawnedAssemblyPart3d {
                name: part.name.clone(),
                entity: entity_id,
            });
            if let Err(source) = on_part(&mut entity, index, part) {
                return Err(MeshAssemblyTrySpawnError::PartCallback {
                    index,
                    name: part.name.clone(),
                    source,
                });
            }
        }
        Ok(())
    })();

    if let Err(err) = result {
        for part in spawned.into_iter().rev() {
            let _ = world.despawn(part.entity);
        }
        return Err(err);
    }

    Ok(SpawnedMeshAssembly3d {
        root: parent,
        parts: spawned,
    })
}

fn validate_part<'a>(
    index: usize,
    part: &'a MeshAssemblyPartSpec,
    seen_names: &mut BTreeSet<&'a str>,
) -> Result<(), MeshAssemblySpawnError> {
    if part.name.trim().is_empty() {
        return Err(MeshAssemblySpawnError::EmptyPartName { index });
    }
    if !seen_names.insert(part.name.as_str()) {
        return Err(MeshAssemblySpawnError::DuplicatePartName {
            index,
            name: part.name.clone(),
        });
    }
    if !valid_transform(&part.local_transform) {
        return Err(MeshAssemblySpawnError::InvalidTransform {
            index,
            name: part.name.clone(),
        });
    }
    Ok(())
}

fn valid_transform(transform: &Transform) -> bool {
    transform.translation.is_finite()
        && transform.scale.is_finite()
        && transform.rotation.is_finite()
        && transform.rotation.length_squared() > 0.0
}
