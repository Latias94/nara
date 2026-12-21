//! Camera controllers, virtual shots, and viewport-scoped input for 2D and 3D scenes.
//!
//! Use `schema-2d` or `schema-3d` to collect authored schemas without an app or renderer.
//! The `2d` and `3d` features also expose the corresponding runtime types and plugins.

#[cfg(any(feature = "schema-2d", feature = "schema-3d"))]
macro_rules! collect_schemas {
    ($($component:ty),+;) => {{
        use nara_reflect::Schema as _;
        Ok(vec![$(<$component>::type_schema()?),+])
    }};
}

#[cfg(any(feature = "2d", feature = "3d"))]
macro_rules! register_schemas {
    ($($component:ty),+; $app:expr, $plugin:expr) => {{
        $(nara_scene::register_builtin_scene_component::<$component>($app)
            .map_err(|error| nara_app::PluginError::SetupFailed {
                plugin: $plugin,
                message: error.to_string(),
            })?;)+
        Ok(())
    }};
}

#[cfg(any(feature = "2d", feature = "3d"))]
mod blend;
#[cfg(any(feature = "2d", feature = "3d"))]
mod effects;
#[cfg(any(feature = "2d", feature = "3d"))]
mod input;
#[cfg(feature = "schema-2d")]
pub mod rig2d;
#[cfg(feature = "schema-3d")]
pub mod rig3d;
#[cfg(any(feature = "schema-2d", feature = "schema-3d"))]
mod schema_values;

#[cfg(any(feature = "2d", feature = "3d"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, nara_ecs::SystemSet)]
struct CameraRig3dSet;

#[cfg(feature = "2d")]
fn projected_pose(global: &nara_scene::spatial::GlobalTransform) -> Option<nara_core::Affine2> {
    let (origin, x, y, _) = global.affine_2d_axes();
    (origin.is_finite()
        && x.is_finite()
        && y.is_finite()
        && x.as_dvec2().perp_dot(y.as_dvec2()) != 0.0)
        .then(|| nara_core::Affine2::from_cols(x, y, origin))
}

#[cfg(any(feature = "2d", feature = "3d"))]
pub use blend::{CameraBlendState, CameraBlendTransition, CameraTransition};
#[cfg(any(feature = "2d", feature = "3d"))]
pub use input::CameraInputTarget;
#[cfg(feature = "3d")]
pub use nara_render_data::CameraPresentationPoses3d;
#[cfg(feature = "schema-2d")]
pub use rig2d::*;
#[cfg(feature = "schema-3d")]
pub use rig3d::*;

/// Camera controls, tracking, and virtual shots for the enabled dimensions.
pub mod prelude {
    #[cfg(feature = "physics-3d")]
    pub use crate::SpringArmCollision3d;
    #[cfg(any(feature = "2d", feature = "3d"))]
    pub use crate::{CameraBlendState, CameraBlendTransition, CameraInputTarget, CameraTransition};
    #[cfg(feature = "2d")]
    pub use crate::{
        CameraBounds2d, CameraBrain2d, CameraFraming2d, CameraRig2d, CameraRig2dPlugin,
        CameraShake2d, CameraShake2dState, CameraTarget2d, CameraTargetGroup2d, CameraTracking2d,
        PixelArtPreset2d, PixelArtRect2d, PixelArtViewport2d, VirtualCamera2d,
    };
    #[cfg(feature = "3d")]
    pub use crate::{
        CameraBrain3d, CameraLens3d, CameraPresentationPoses3d, CameraRig3dPlugin, CameraShake3d,
        CameraShake3dState, CameraShot3d, CameraTarget3d, FlyCamera3d, FlyCameraCommand3d,
        LensTrack3d, LensTracks, OrbitCamera3d, OrbitCameraState3d, SpringArm3d, SpringArmState3d,
        SpringArmSweep3d, VirtualCamera3d, sync_lens_to_camera,
    };
    #[cfg(feature = "2d")]
    pub use nara_render_2d::camera::CameraShot2d;
}

/// Schemas for the enabled dimensions' authored camera components.
#[cfg(any(feature = "schema-2d", feature = "schema-3d"))]
pub fn builtin_camera_rig_schemas()
-> Result<Vec<nara_reflect::ComponentSchema>, nara_reflect::ComponentCodecError> {
    let mut schemas = Vec::new();
    #[cfg(feature = "schema-2d")]
    schemas.extend(rig2d::schemas()?);
    #[cfg(feature = "schema-3d")]
    schemas.extend(rig3d::schemas()?);
    Ok(schemas)
}

#[cfg(any(feature = "2d", feature = "3d"))]
fn exact_step(time: nara_ecs::Res<nara_app::FixedTime>) -> bool {
    time.is_exact_frame()
}
