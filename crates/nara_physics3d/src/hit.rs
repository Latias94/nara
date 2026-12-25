use nara_core::Vec3;
use nara_ecs::Entity;

/// The nearest collider hit by a ray.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RayHit3d {
    pub entity: Entity,
    pub distance: f32,
    pub point: Vec3,
    pub normal: Vec3,
}
