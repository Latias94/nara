//! Optional world-space line overlays for game render hosts.

#[cfg(feature = "wgpu")]
mod pass;
#[cfg(feature = "wgpu")]
mod projection;
#[cfg(all(test, feature = "wgpu"))]
#[path = "../tests/unit/debug_draw.rs"]
mod tests;

use nara_app::{App, Plugin, PluginDeclaration, PluginError};

pub use nara_render_frame::debug_draw::{
    DEBUG_DRAW_PLUGIN_ID, DebugDraw2d, DebugDraw3d, DebugDrawDeveloperSet, DebugDrawLayers,
    DebugDrawSnapshot, DebugLines, DeveloperDebugGeometry, FrozenDebugDrawFrame, Line,
};
#[cfg(feature = "wgpu")]
pub use pass::DebugDrawPass;

/// Installs the drawing queues and developer schedule, plus the GPU overlay when available.
#[derive(Debug, Default)]
pub struct DebugDrawPlugin;

impl Plugin for DebugDrawPlugin {
    fn declaration() -> &'static PluginDeclaration {
        nara_render_frame::DebugDrawPlugin::declaration()
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        nara_render_frame::DebugDrawPlugin.build(app)?;
        #[cfg(feature = "wgpu")]
        {
            use crate::gpu::RenderPassRegistry;

            let world = app.world_mut()?;
            world.init_non_send::<RenderPassRegistry>();
            DebugDrawPass::default()
                .register(&mut world.non_send_mut::<RenderPassRegistry>())
                .map_err(|error| PluginError::SetupFailed {
                    plugin: DEBUG_DRAW_PLUGIN_ID,
                    message: error.to_string(),
                })?;
        }
        Ok(())
    }
}
