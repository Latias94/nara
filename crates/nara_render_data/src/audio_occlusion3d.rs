use nara_core::CollisionLayerMask;
use nara_ecs::Component;
use nara_reflect::Schema;

/// Optional per-emitter settings for physics-based 3D audio occlusion.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.AudioOcclusionProbe3d",
    version = 1,
    group = "Audio",
    default,
    authoring_initial
)]
pub struct AudioOcclusionProbe3d {
    /// Radius of a cross of four offset rays in the plane perpendicular to the listener–source
    /// line, in scene units. Zero casts only the center ray.
    #[schema(range(min_inclusive = 0.0))]
    pub spread_radius: f32,
    pub collision_mask: CollisionLayerMask,
    /// Exclude the emitter's nearest ancestor body (including itself) and owned ragdoll proxies.
    pub ignore_source_body: bool,
    /// Exclude the listener's nearest ancestor body (including itself) and owned ragdoll proxies.
    pub ignore_listener_body: bool,
}

impl Default for AudioOcclusionProbe3d {
    fn default() -> Self {
        Self {
            spread_radius: 0.0,
            collision_mask: CollisionLayerMask::ALL,
            ignore_source_body: true,
            ignore_listener_body: true,
        }
    }
}
