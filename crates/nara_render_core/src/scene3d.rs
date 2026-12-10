//! GPU-free 3D camera, presented-mesh, and material runtime contracts shared by
//! `nara_gameplay_3d`, `nara_render_3d`, and `nara_world_3d`.

pub mod camera3d;
pub mod material3d;
pub mod presented_meshes;

pub const RENDER_3D_PLUGIN_ID: nara_app::PluginId = nara_app::PluginId::new("nara.render.3d");

pub use camera3d::{
    Camera3d, Camera3dExtractSet, CameraCut3d, CameraShading3d, CameraShotOverride3d,
    CameraShotOverrides3d, MsaaSamples, install_camera3d_extraction,
};
pub use material3d::{BaseColorRenderImage, StandardMaterial};
pub use nara_render_data::{
    DepthOfFieldSettings, FogGridDimensions, FogVolume3d, FogVolumeBlend3d, FogVolumeShape3d,
    MotionBlurSettings, Projection3d, SsrSettings, TaaSettings, VolumetricFog3d,
};
pub use presented_meshes::{PresentedMeshDraw, PresentedMeshes3d, TargetMeshes, ViewDraws};
