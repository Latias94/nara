use crate::{
    DayNightCycle3d, Gpu3dPass, GpuDrivenConfig, Material3dShaderAsset, Outline3d,
    OutlineSettings3d, ShadowConfig3d, ViewJitters3d, WorldWindState3d, authored, lod, model_scene,
    register_camera_post_process, sky, vfx,
};

use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError};
use nara_asset::{AssetAppExt, AssetServer, model::register_model_asset_loaders};
use nara_ecs::{
    IntoScheduleConfigs, With, bevy_ecs::schedule::common_conditions::any_match_filter,
};
use nara_render_core::{
    ViewDimension,
    gpu::{PostProcessStage, RenderPassRegistry, SelectionOutline},
    graph::PassId,
    runtime_integration::RenderExtractSet,
};
use nara_scene::spatial::{InheritedVisibility, propagate_spatial_3d};

/// Adds camera extraction and the native 3D view pass to the render host.
#[derive(Debug, Default)]
pub struct Render3dPlugin;

use crate::RENDER_3D_PLUGIN_ID;

/// The stock `Outline3d` composite, configured by [`OutlineSettings3d`].
pub const SELECTION_OUTLINE_3D_PASS_ID: PassId = PassId("3d.selection_outline");

/// Composites the colored mesh mask using the world's [`OutlineSettings3d`].
pub fn selection_outline_3d() -> SelectionOutline {
    SelectionOutline::from_colored_view_mask(Outline3d::MASK_LABEL, |world| {
        world
            .get_resource::<OutlineSettings3d>()
            .copied()
            .unwrap_or_default()
            .width_px
    })
}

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
        nara_render_data::register_render_data_schemas(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: RENDER_3D_PLUGIN_ID,
                message: error.to_string(),
            }
        })?;
        register_model_asset_loaders(app)?;
        authored::register_dependency_kinds(app)?;
        model_scene::install(app)?;
        crate::camera::install_camera3d_extraction(app)?;
        lod::install(app)?;
        vfx::install(app)?;
        app.register_required_components::<DayNightCycle3d, InheritedVisibility>(
            RENDER_3D_PLUGIN_ID,
        )?;
        app.init_resource::<sky::SceneDayNight3d>()?;
        app.add_systems(CoreStage::Update, sky::advance_day_night)?;
        app.add_systems(
            CoreStage::Extract,
            (
                sky::update_day_night,
                sky::propagate_celestial_lights.run_if(any_match_filter::<With<DayNightCycle3d>>),
            )
                .chain()
                .after(propagate_spatial_3d)
                .before(RenderExtractSet::AdditionalViews),
        )?;
        app.init_resource::<ShadowConfig3d>()?;
        app.init_resource::<WorldWindState3d>()?;
        app.init_resource::<GpuDrivenConfig>()?;
        app.init_resource::<ViewJitters3d>()?;
        let world = app.world_mut()?;
        let jitters = world.resource::<ViewJitters3d>().clone();
        world.init_non_send::<RenderPassRegistry>();
        let mut registry = world.non_send_mut::<RenderPassRegistry>();
        registry
            .register_view_pass(ViewDimension::ThreeD, Gpu3dPass::with_view_jitters(jitters))
            .map_err(|error| PluginError::SetupFailed {
                plugin: RENDER_3D_PLUGIN_ID,
                message: error.to_string(),
            })?;
        register_camera_post_process(&mut registry).map_err(|error| PluginError::SetupFailed {
            plugin: RENDER_3D_PLUGIN_ID,
            message: error.to_string(),
        })?;
        registry
            .register_post_process(
                SELECTION_OUTLINE_3D_PASS_ID,
                PostProcessStage::AfterToneMapping,
                selection_outline_3d(),
            )
            .map_err(|error| PluginError::SetupFailed {
                plugin: RENDER_3D_PLUGIN_ID,
                message: error.to_string(),
            })?;
        Ok(())
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        if let Some(server) = app.world().get_resource::<AssetServer>()
            && !server.loader_registry().contains::<Material3dShaderAsset>()
        {
            app.register_asset_loader(crate::Material3dShaderLoader)?;
        }
        nara_render_data::register_render_data_schemas(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: RENDER_3D_PLUGIN_ID,
                message: error.to_string(),
            }
        })
    }
}
