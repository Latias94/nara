//! Shared primitive meshes and child parts inheriting the parent shadow mobility.

use nara::prelude::*;
use std::sync::Arc;

use crate::DemoResult;

pub(super) struct Primitives {
    pub(super) cube: Arc<MeshAsset>,
    pub(super) cylinder: Arc<MeshAsset>,
    pub(super) post: Arc<MeshAsset>,
    pub(super) cone: Arc<MeshAsset>,
    pub(super) sphere: Arc<MeshAsset>,
    pub(super) stone: Arc<MeshAsset>,
}

impl Primitives {
    pub(super) fn new() -> DemoResult<Self> {
        Ok(Self {
            cube: geometry::cuboid(Vec3::ONE)?,
            cylinder: geometry::cylinder(0.5, 1.0, 40)?,
            post: geometry::cylinder(0.5, 1.0, 10)?,
            cone: geometry::cone(0.5, 1.0, 24)?,
            sphere: geometry::sphere(0.5, 18, 12)?,
            stone: geometry::sphere(0.5, 7, 5)?,
        })
    }
}

pub(super) fn matte([r, g, b]: [f32; 3], roughness: f32) -> StandardMaterial {
    StandardMaterial::matte(Color::rgb(r, g, b), roughness)
}

// Only the tower and landing are fixed. Boat rigs and ranger limbs have moving parents.
fn part_mobility(world: &World, parent: Entity) -> ShadowMobility3d {
    world
        .get::<ShadowMobility3d>(parent)
        .copied()
        .unwrap_or_default()
}

pub(super) fn part(
    world: &mut World,
    parent: Entity,
    mesh: &Arc<MeshAsset>,
    material: &StandardMaterial,
    position: Vec3,
    size: Vec3,
) -> Entity {
    world
        .spawn((
            ChildOf(parent),
            Mesh3d::from_mesh(Arc::clone(mesh)),
            part_mobility(world, parent),
            material.clone(),
            Transform {
                scale: size,
                ..Transform::from_translation(position)
            },
        ))
        .id()
}

pub(super) fn rod(
    world: &mut World,
    parent: Entity,
    mesh: &Arc<MeshAsset>,
    material: &StandardMaterial,
    a: Vec3,
    b: Vec3,
    diameter: f32,
) {
    let delta = b - a;
    world.spawn((
        ChildOf(parent),
        Mesh3d::from_mesh(Arc::clone(mesh)),
        part_mobility(world, parent),
        material.clone(),
        Transform {
            translation: (a + b) * 0.5,
            rotation: Quat::from_rotation_arc(Vec3::Y, delta.normalize()),
            scale: Vec3::new(diameter, delta.length(), diameter),
        },
    ));
}
