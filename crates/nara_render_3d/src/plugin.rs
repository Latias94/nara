use crate::{
    DayNightCycle3d, Gpu3dPass, GpuDrivenConfig, Outline3d, OutlineSettings3d, Shader3dAsset,
    ShadowConfig3d, ViewJitters3d, authored, lod, model_scene, sky,
};

use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError};
use nara_asset::{AssetAppExt, AssetLoadSet, AssetServer};
use nara_ecs::{
    IntoScheduleConfigs, With, bevy_ecs::schedule::common_conditions::any_match_filter,
};
use nara_post_process::SelectionOutline;
use nara_render_core::{
    gpu::{PostProcessStage, RenderPassRegistry, WgpuRenderError},
    graph::PassId,
    runtime_integration::RenderExtractSet,
};
use nara_scene::{
    SceneUpdateSet,
    spatial::{InheritedVisibility, SpatialExtractSet},
};

/// Adds camera extraction and the native 3D view pass to the render host.
#[derive(Debug, Default)]
pub struct Render3dCorePlugin;

/// Standalone 3D stack for an app without asset, spatial or shared renderer plugins.
/// Hosts that already supply these dependencies can install [`Render3dCorePlugin`] directly.
///
/// On native platforms the stock renderer, effects and debug overlay can all
/// move to the render thread. Check the registry before starting a host.
///
/// ```
/// # #[cfg(not(target_family = "wasm"))]
/// # {
/// use nara_render_core::gpu::RenderPassRegistry;
/// let mut app = nara_app::App::new();
/// app.add_plugins(nara_render_3d::Render3dPlugins).unwrap();
/// app.add_plugins((
///     nara_post_process::PostProcessPlugin,
///     nara_post_process_3d::PostProcess3dPlugin,
/// )).unwrap();
/// #[cfg(feature = "debug-draw")]
/// app.add_plugins(nara_render_core::DebugDrawPlugin).unwrap();
/// assert!(app.world().non_send::<RenderPassRegistry>().supports_pipelined_execution());
/// # }
/// ```
#[derive(Debug, Default)]
pub struct Render3dPlugins;

impl nara_app::PluginGroup for Render3dPlugins {
    fn build(self) -> nara_app::PluginGroupBuilder {
        nara_app::PluginGroupBuilder::new()
            .add(nara_asset::AssetPlugin)
            .add(nara_render_core::image::ImagePlugin)
            .add(nara_scene::spatial::SpatialPlugin)
            .add_default::<nara_render_core::RenderPlugin>()
            .add(Render3dCorePlugin)
    }
}

use crate::RENDER_3D_CORE_PLUGIN_ID;

/// The stock `Outline3d` composite, configured by [`OutlineSettings3d`].
pub const SELECTION_OUTLINE_3D_PASS_ID: PassId = PassId("3d.selection_outline");

/// Composites the colored mesh mask using each camera's [`OutlineSettings3d`].
pub fn selection_outline_3d() -> SelectionOutline {
    SelectionOutline::from_colored_view_mask(Outline3d::MASK_LABEL, |world, view| {
        let settings = world
            .get::<OutlineSettings3d>(view.camera_entity)
            .copied()
            .unwrap_or_default();
        if settings.is_active() {
            settings.width_px
        } else {
            0.0
        }
    })
}

impl Plugin for Render3dCorePlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(RENDER_3D_CORE_PLUGIN_ID, PluginCategory::Render)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
                .requires_plugins(&[
                    nara_scene::spatial::SPATIAL_PLUGIN_ID,
                    nara_asset::ASSET_PLUGIN_ID,
                ]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        nara_render_data::register_render_data_schemas(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: RENDER_3D_CORE_PLUGIN_ID,
                message: error.to_string(),
            }
        })?;
        nara_render_data_3d::register_render_data_3d_schemas(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: RENDER_3D_CORE_PLUGIN_ID,
                message: error.to_string(),
            }
        })?;
        if let Some(server) = app.world().get_resource::<AssetServer>()
            && !server.loader_registry().contains::<Shader3dAsset>()
        {
            app.register_asset_loader(crate::Shader3dLoader)?;
        }
        crate::Material3dPropertyAnimationPlugin.build(app)?;
        nara_render_data::install_camera_sources(app)?;
        authored::register_dependency_kinds(app)?;
        model_scene::install_model_scenes(app)?;
        app.insert_resource(model_scene::ModelCameraInstantiator3d(|entity, camera| {
            entity.insert(crate::Camera {
                pipeline: nara_render_data::CameraPipeline::Pbr3d(
                    nara_render_data::Pbr3dCameraConfig {
                        aspect_ratio: camera.aspect_ratio,
                        ..Default::default()
                    },
                ),
                enabled: camera.enabled,
                projection: camera.projection,
                ..crate::Camera::pbr_3d()
            });
        }))?;
        app.add_systems(
            CoreStage::TaskUpdate,
            (authored::hydrate, authored::request_mesh_products)
                .chain()
                .after(AssetLoadSet::Publish)
                .after(SceneUpdateSet)
                .after(nara_render_data::CameraHydrationSet)
                .before(model_scene::ModelSceneUpdateSet)
                .in_set(nara_scene::spatial::SpatialTaskSet::Render3d),
        )?;
        crate::camera::install_pbr_view_extraction(app)?;
        crate::atmosphere::install(app)?;
        lod::install(app)?;
        app.register_required_components::<DayNightCycle3d, InheritedVisibility>(
            RENDER_3D_CORE_PLUGIN_ID,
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
                .in_set(SpatialExtractSet::Sky)
                .before(RenderExtractSet::AdditionalViews),
        )?;
        app.init_resource::<ShadowConfig3d>()?;
        app.init_resource::<crate::ShadowFilterMode>()?;
        app.init_resource::<GpuDrivenConfig>()?;
        app.init_resource::<ViewJitters3d>()?;
        app.init_resource::<crate::gpu::lighting::CookieWarnings>()?;
        let world = app.world_mut()?;
        let jitters = world.resource::<ViewJitters3d>().clone();
        world.init_non_send::<RenderPassRegistry>();
        Gpu3dPass::with_view_jitters(jitters)
            .register(&mut world.non_send_mut::<RenderPassRegistry>())
            .map_err(|error| PluginError::SetupFailed {
                plugin: RENDER_3D_CORE_PLUGIN_ID,
                message: error.to_string(),
            })
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        nara_render_data::register_render_data_schemas(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: RENDER_3D_CORE_PLUGIN_ID,
                message: error.to_string(),
            }
        })?;
        nara_render_data_3d::register_render_data_3d_schemas(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: RENDER_3D_CORE_PLUGIN_ID,
                message: error.to_string(),
            }
        })
    }
}

impl Gpu3dPass {
    /// Installs the stock 3D view and its selection outline on a render host.
    pub fn register(self, registry: &mut RenderPassRegistry) -> Result<(), WgpuRenderError> {
        let mut passes = RenderPassRegistry::default();
        passes.register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, self)?;
        passes.register_post_process(
            SELECTION_OUTLINE_3D_PASS_ID,
            PostProcessStage::AfterToneMapping,
            selection_outline_3d(),
        )?;
        registry.append(&mut passes)
    }
}
