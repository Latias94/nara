//! The stock 3D renderer and its camera effects.

pub use nara_post_process_3d::*;
pub use nara_render_3d::*;

use nara_app::{App, Plugin, PluginDeclaration, PluginError};
use nara_render_core::gpu::RenderPassRegistry;

/// Installs the stock 3D view pipeline and camera effects.
#[derive(Debug, Default)]
pub struct Render3dPlugin;

impl Plugin for Render3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        nara_render_3d::Render3dPlugin::declaration()
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        nara_render_3d::Render3dPlugin.build(app)?;
        register_camera_post_process(&mut app.world_mut()?.non_send_mut::<RenderPassRegistry>())
            .map_err(|error| PluginError::SetupFailed {
                plugin: RENDER_3D_PLUGIN_ID,
                message: error.to_string(),
            })
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        nara_render_3d::Render3dPlugin.finish(app)
    }
}

pub mod prelude {
    pub use super::Render3dPlugin;
    pub use nara_post_process_3d::{DepthOfFieldPass, MotionBlurPass, SsrPass, TaaPass};
    pub use nara_render_3d::prelude::*;
}
