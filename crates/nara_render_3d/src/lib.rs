//! Three-dimensional cameras, mesh instances, lighting, and physically based rendering.

mod camera;
mod components;
mod environment_map;
pub mod geometry;
mod gpu;
pub mod material;
mod skin;

pub use camera::{Camera3d, MsaaSamples, Projection3d};
pub use components::*;
pub use environment_map::{EnvironmentMap, EnvironmentMapError};
pub use gpu::Gpu3dPass;
pub use material::{Material3d, Material3dShaderError};
pub use skin::{MeshSkin3d, MeshSkinError};

use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::model::register_model_asset_loaders;
use nara_render_core::{ViewDimension, gpu::RenderPassRegistry};

/// Adds camera extraction and the native 3D view pass to the render host.
#[derive(Debug, Default)]
pub struct Render3dPlugin;

pub const RENDER_3D_PLUGIN_ID: PluginId = PluginId::new("nara.render.3d");

impl Plugin for Render3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(RENDER_3D_PLUGIN_ID, PluginCategory::Render).requires_plugins(
                &[
                    nara_scene::spatial::SPATIAL_3D_PLUGIN_ID,
                    nara_asset::ASSET_PLUGIN_ID,
                ],
            );
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        register_model_asset_loaders(app)?;
        camera::install(app)?;
        let world = app.world_mut()?;
        world.init_non_send::<RenderPassRegistry>();
        world
            .non_send_mut::<RenderPassRegistry>()
            .register_view_pass(ViewDimension::ThreeD, Gpu3dPass::default())
            .map_err(|error| PluginError::SetupFailed {
                plugin: RENDER_3D_PLUGIN_ID,
                message: error.to_string(),
            })?;
        Ok(())
    }
}
