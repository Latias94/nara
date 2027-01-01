use nara_ecs::Component;
use nara_reflect::Schema;
use nara_render_data::CameraShading3d;

/// Optional camera override for open-world rendering diagnostics.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Component, Schema)]
#[schema(
    id = "nara.RenderDebugView3d",
    version = 1,
    group = "Rendering",
    default
)]
#[repr(u32)]
pub enum RenderDebugView3d {
    /// Follow the camera's ordinary shading mode.
    #[default]
    #[schema(discriminant = 0)]
    None = 0,
    /// Show directional shadow cascades, their overlap bands and the far region.
    #[schema(discriminant = 5)]
    ShadowCascades = 5,
    /// Map local light and decal counts in each froxel to a thermal ramp.
    #[schema(discriminant = 6)]
    ClusterDensity = 6,
    /// Show mesh LODs, striped transitions, magenta impostors and terrain clipmap rings.
    #[schema(discriminant = 7)]
    LodLevel = 7,
}

impl RenderDebugView3d {
    /// Shared shader selector for mesh and terrain view uniforms.
    #[must_use]
    pub const fn shading_id(self, camera: CameraShading3d) -> u32 {
        match self {
            Self::None => camera as u32,
            mode => mode as u32,
        }
    }
}
