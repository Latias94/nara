//! Camera controllers, virtual shots, and viewport-scoped input for 2D and 3D scenes.

#[cfg(any(feature = "2d", feature = "3d"))]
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
#[cfg(feature = "2d")]
pub mod rig2d;
#[cfg(feature = "3d")]
pub mod rig3d;

#[cfg(any(feature = "2d", feature = "3d"))]
pub use input::CameraInputTarget;
#[cfg(feature = "2d")]
pub use rig2d::*;
#[cfg(feature = "3d")]
pub use rig3d::*;

/// Camera lens optics and tracking for 3D rigs.
pub mod prelude {
    #[cfg(feature = "3d")]
    pub use crate::{CameraLens3d, LensTrack3d, sync_lens_to_camera};
}

/// Schemas for the enabled dimensions' authored camera components.
#[cfg(any(feature = "2d", feature = "3d"))]
pub fn builtin_camera_rig_schemas()
-> Result<Vec<nara_reflect::ComponentSchema>, nara_reflect::ComponentCodecError> {
    let mut schemas = Vec::new();
    #[cfg(feature = "2d")]
    schemas.extend(rig2d::schemas()?);
    #[cfg(feature = "3d")]
    schemas.extend(rig3d::schemas()?);
    Ok(schemas)
}

#[cfg(any(feature = "2d", feature = "3d"))]
fn exact_step(time: nara_ecs::Res<nara_app::FixedTime>) -> bool {
    time.is_exact_frame()
}
