use crate::{DebugDraw2d, DebugDraw3d, DebugDrawPass};
use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_ecs::Resource;

use super::RenderPassRegistry;

/// Visibility switches for the developer geometry supplied by game plugins.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Resource)]
pub struct DebugDrawLayers {
    pub colliders: bool,
    pub skeletons: bool,
    pub navigation: bool,
    pub shadow_frustums: bool,
}

/// Engine-generated geometry. The application-owned `DebugDraw2d` and `DebugDraw3d` queues
/// can be maintained independently, including navigation geometry gated by `DebugDrawLayers`.
#[derive(Default, Resource)]
pub struct DeveloperDebugGeometry {
    pub two_d: DebugDraw2d,
    pub three_d: DebugDraw3d,
}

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
            .init_resource::<DebugDraw3d>()?
            .init_resource::<DebugDrawLayers>()?
            .init_resource::<DeveloperDebugGeometry>()?;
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
