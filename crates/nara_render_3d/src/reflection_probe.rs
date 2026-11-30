use nara_core::Vec3;
use nara_ecs::Component;
use nara_scene::spatial::Transform3d;

use crate::EnvironmentMap;

/// Supplies local specular lighting inside a box placed by the entity's 3D transform.
/// The renderer prefilters the supplied linear environment on the GPU.
#[derive(Clone, Debug, Component)]
#[require(Transform3d)]
pub struct ReflectionProbe3d {
    pub environment: EnvironmentMap,
    /// Distances from the center to each face in the entity's local axes.
    pub half_extents: Vec3,
    /// Fraction of the half extent over which reflections fade near each face.
    /// Zero gives a hard boundary.
    pub edge_blend: f32,
    /// Higher values take precedence where probes overlap. At equal priority, smaller
    /// probes take precedence.
    pub priority: i32,
}

impl ReflectionProbe3d {
    #[must_use]
    pub fn new(environment: EnvironmentMap, half_extents: Vec3) -> Self {
        Self {
            environment,
            half_extents,
            edge_blend: 0.25,
            priority: 0,
        }
    }
}
