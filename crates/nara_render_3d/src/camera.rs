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

pub fn install_pbr_view_extraction(app: &mut App) -> Result<(), PluginError> {
    CanvasCandidate::install(app)?;
    nara_render_data_3d::install_pbr_view_extraction(app)
}

#[cfg(test)]
#[path = "../tests/unit/extract/camera/tests.rs"]
mod tests;
