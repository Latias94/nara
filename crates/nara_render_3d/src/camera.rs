//! 3D camera and view extraction contracts.

pub use nara_render_data::camera3d::{
    Camera3d, Camera3dExtractSet, CameraCut3d, CameraShading3d, CameraShotOverride3d,
    CameraShotOverrides3d, MsaaSamples, Projection3d,
};

#[cfg(test)]
#[path = "../tests/unit/camera/tests.rs"]
mod tests;
