use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_ecs::{IntoScheduleConfigs, World};
use nara_render_core::{DebugDrawDeveloperSet, DeveloperDebugGeometry};
use nara_scene::spatial::{SpatialExtractSet, SpatialSet};

use super::DebugDrawLayers;

#[derive(Default)]
pub(crate) struct DeveloperGeometryPlugin;

impl Plugin for DeveloperGeometryPlugin {
    fn declaration() -> &'static PluginDeclaration {
        static DECLARATION: PluginDeclaration =
            PluginDeclaration::new(PluginId::new("nara.debug-geometry"), PluginCategory::Render);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        // Camera3d republishes directed descendants even while paused. Finish before
        // reflection and planar views so sprite and UI extraction see complete geometry.
        app.configure_sets(
            CoreStage::Extract,
            (
                DebugDrawDeveloperSet::Clear,
                DebugDrawDeveloperSet::Populate,
            )
                .chain()
                .after(SpatialExtractSet::Camera3d),
        )?;
        app.add_systems(
            CoreStage::Extract,
            extract_geometry
                .after(DebugDrawDeveloperSet::Populate)
                .before(SpatialSet::PlanarReflectionViews),
        )?;
        Ok(())
    }
}

fn extract_geometry(world: &mut World) {
    let Some(layers) = world.get_resource::<DebugDrawLayers>().copied() else {
        return;
    };
    world.try_resource_scope(
        |world, mut geometry: nara_ecs::Mut<DeveloperDebugGeometry>| {
            #[cfg(feature = "render-3d")]
            if layers.skeletons {
                nara_render_3d::debug_draw::skeletons(&mut geometry.three_d, world);
            }
            #[cfg(feature = "nav-3d")]
            if layers.navigation {
                nara_nav::debug_draw::navigation(&mut geometry.three_d, world);
            }
        },
    );
}

#[cfg(all(test, feature = "render-3d", feature = "camera-rig-3d"))]
#[path = "../../tests/unit/debug_draw/directed.rs"]
mod directed;

#[cfg(all(test, feature = "nav-3d"))]
#[path = "../../tests/unit/debug_draw/developer.rs"]
mod tests;
