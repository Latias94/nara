use nara_core::Vec3;
use nara_ecs::Component;
use nara_scene::spatial::Transform;

use crate::gpu::ibl::EnvironmentMap;
use nara_render_data_3d::{ReflectionCapture3d, ReflectionCaptureMode};

/// Supplies local specular lighting inside a box placed by the entity's 3D transform.
/// The renderer prefilters a supplied linear environment or captures the surrounding scene.
#[derive(Clone, Debug, Component)]
#[require(Transform)]
pub struct ReflectionProbe3d {
    pub environment: Option<EnvironmentMap>,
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
            environment: Some(environment),
            half_extents,
            edge_blend: 0.25,
            priority: 0,
        }
    }

    #[must_use]
    pub const fn with_edge_blend(mut self, edge_blend: f32) -> Self {
        self.edge_blend = edge_blend;
        self
    }

    #[must_use]
    pub const fn with_priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }

    /// Builds a probe and its capture settings for spawning together. Static settings select
    /// on-demand capture. Views use their own environment until the first capture completes.
    #[must_use]
    pub fn dynamic(
        half_extents: Vec3,
        mut capture: ReflectionCapture3d,
    ) -> (Self, ReflectionCapture3d) {
        if capture.mode == ReflectionCaptureMode::Static {
            capture.mode = ReflectionCaptureMode::OnDemand;
        }
        (
            Self {
                environment: None,
                half_extents,
                edge_blend: 0.25,
                priority: 0,
            },
            capture,
        )
    }
}
