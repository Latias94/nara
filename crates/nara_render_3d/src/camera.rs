//! PBR camera dispatch and presentation-only shot resolution.

use nara_app::{App, PluginError};
use nara_render_core::CanvasCandidate;
pub use nara_render_core::view::PbrViewSet;
pub use nara_render_data::{
    Camera, CameraCut3d, CameraPipeline, CameraProjection, CameraShading3d, CameraShotOverrides,
    MsaaSamples, Pbr3dCameraConfig, ShotOverride,
};
pub use nara_render_data_3d::{
    ActiveCameraLenses, CameraEntityExclusions3d, CameraLightingCut3d, PbrViewPose, PbrViewPoses,
};

/// Controls the shadow maps produced for one camera. Absence inherits the scene policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, nara_ecs::Component)]
pub enum CameraShadows3d {
    /// Use the scene's directional and local shadow settings.
    #[default]
    Inherit,
    /// Skip both directional and local shadow maps.
    Disabled,
    /// Limit cascade size and optionally omit local shadows for secondary views.
    Reduced {
        max_cascade_resolution: u32,
        local_shadows: bool,
    },
}

#[cfg(any(feature = "wgpu", test))]
impl CameraShadows3d {
    pub(crate) fn local_enabled(self) -> bool {
        matches!(
            self,
            Self::Inherit
                | Self::Reduced {
                    local_shadows: true,
                    ..
                }
        )
    }

    pub(crate) fn cascade_resolution(self, scene: u32, device_limit: u32) -> u32 {
        let cap = match self {
            Self::Inherit => u32::MAX,
            Self::Disabled => 0,
            Self::Reduced {
                max_cascade_resolution,
                ..
            } => max_cascade_resolution
                .max(nara_render_data_3d::ShadowConfig3d::MIN_CASCADE_RESOLUTION),
        };
        scene.min(device_limit).min(cap)
    }
}

pub fn install_pbr_view_extraction(app: &mut App) -> Result<(), PluginError> {
    CanvasCandidate::install(app)?;
    nara_render_data_3d::install_pbr_view_extraction(app)
}

#[cfg(test)]
#[path = "../tests/unit/extract/camera/tests.rs"]
mod tests;
