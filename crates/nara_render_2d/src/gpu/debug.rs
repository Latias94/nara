use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_render_core::{DebugDraw2d, DebugDraw3d, DebugDrawPass};

use super::RenderPassRegistry;

/// Installs 2D and 3D debug drawing resources and a post-composite overlay.
#[derive(Debug, Default)]
pub struct DebugDrawPlugin;

const ID: PluginId = PluginId::new("nara.render.debug-draw");

impl Plugin for DebugDrawPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration = PluginDeclaration::new(ID, PluginCategory::Render);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<DebugDraw2d>()?
            .init_resource::<DebugDraw3d>()?;
        let world = app.world_mut()?;
        world.init_non_send::<RenderPassRegistry>();
        DebugDrawPass::default()
            .register(&mut world.non_send_mut::<RenderPassRegistry>())
            .map_err(|error| PluginError::SetupFailed {
                plugin: ID,
                message: error.to_string(),
            })
    }
}
