//! Three-dimensional cameras, mesh instances, lighting, and physically based rendering.

#[cfg(all(test, not(target_family = "wasm")))]
extern crate self as nara_render_3d;

mod authored;
pub mod camera;
mod components;
mod environment_map;
mod fog;
pub mod geometry;
mod gpu;
mod lightmap;
mod lod;
pub mod material;
mod model_scene;
mod motion;
mod post_process;
mod reflection_probe;
mod render_feature;
mod shadow;
mod skin;
mod sky;
pub mod vfx;
pub use vfx::{GpuParticleEmitter3d, GpuParticleSpawnShape3d};
mod wind;

pub use wind::{WorldWind3d, WorldWind3dView, WorldWindState3d};

mod auto_exposure;
pub use auto_exposure::AutoExposure3d;
pub use camera::{Camera3d, CameraCut3d, CameraShading3d, MsaaSamples, Projection3d};
pub use components::*;
pub use environment_map::{EnvironmentMap, EnvironmentMapError, EnvironmentSettings3d};
pub use fog::{Fog3d, FogMode3d};
pub use gpu::presentation::{PresentedMeshDraw, PresentedMeshes3d};
#[cfg(any(unix, windows))]
pub use gpu::read_pso_manifest;
pub use gpu::{
    Gpu3dPass, GpuDrivenConfig, GpuDrivenMode, GpuDrivenStats, PsoPrewarmReport, PsoPrewarmTarget,
    configure_pso_prewarm,
};
pub use lightmap::*;
pub use lod::{
    LodGroup3d, LodGroup3dHandles, LodLevel3d, LodLevel3dHandles, LodSettings3d, LodState,
    ShadowLodPolicy,
};
pub use material::{
    MATERIAL_3D_HOOK_ABI_VERSION, Material3d, Material3dOptions, Material3dResourceError,
    Material3dResourceLayout, Material3dShaderAsset, Material3dShaderError, MaterialLayoutTier,
};
pub use model_scene::{
    ModelAnimations, ModelInstance3d, ModelNode3d, ModelScene3d, ModelSceneError,
    ModelSceneFailure, ModelSceneOverrides,
};
pub use motion::{MotionVectors3d, TemporalJitter3d, ViewJitter3d, ViewJitters3d, halton_2_3};
pub use nara_render_core::gpu::ViewTemporalContext;
pub use nara_render_core::prelude::OutlineSettings3d;
pub use nara_render_data::{
    AreaLight3d, CameraShake3d, GtaoSettings, LightCookie3d, MaterialInstanceData3d, MultiMesh3d,
    MultiMesh3dInstance, MultiMesh3dInstances, MultiMesh3dInstancesError, OrbitCamera3d,
    ReflectionCapture3d, ReflectionCaptureError, ReflectionCaptureMode, RenderLayers, SpringArm3d,
    SpringArmSweep3d, builtin_render_data_schemas,
};
pub use nara_scene::components::MeshColliderMode;
pub use post_process::{
    DepthOfFieldPass, DepthOfFieldSettings, MotionBlurPass, MotionBlurSettings, SsrPass,
    SsrSettings, TaaPass, TaaSettings, register_camera_post_process,
};
pub use reflection_probe::ReflectionProbe3d;
pub use render_feature::{
    CLOUD_SHADOW_LABEL, CloudShadowProjection, Render3dShared, RenderFeature3d,
    RenderFeature3dCascades, RenderFeature3dLightCookies, RenderFeature3dLighting,
    RenderFeature3dPrepare, RenderFeature3dShadowCasterView, RenderFeature3dStage,
    RenderFeature3dView,
};
pub use shadow::{NotShadowCaster, NotShadowReceiver, ShadowBias3d, ShadowConfig3d};
pub use skin::{MeshSkin3d, MeshSkinError};
pub use sky::{
    AtmosphericSky3d, DayNightCycle3d, DayNightMoonLight, DayNightSample, DayNightSunLight,
    atmospheric_sky_for_view,
};

/// Common cameras, meshes, materials, lighting, and world-space effects for 3D scenes.
pub mod prelude {
    pub use crate::vfx::{
        Billboard3d, BillboardAlignment3d, Decal3d, DecalCoverage3d, DecalMaterial3d,
        EmissionShape3d, GpuParticleEmitter3d, GpuParticleSpawnShape3d, LifetimeCurve,
        NotDecalReceiver, ParticleEmitter3d, ParticleSettings3d, ParticleShape3d, Ribbon3d,
        Trail3d, TrailSettings3d, VfxBlend3d, VfxBlendMode, VfxSimulationSet,
    };
    pub use crate::{
        AmbientLight, AreaLight3d, AtmosphericSky3d, AutoExposure3d, BaseColorRenderImage,
        CLOUD_SHADOW_LABEL, Camera3d, CameraCut3d, CameraShading3d, CloudShadowProjection,
        DayNightCycle3d, DayNightMoonLight, DayNightSample, DayNightSunLight, DepthOfFieldPass,
        DepthOfFieldSettings, DirectionalLight, EnvironmentMap, EnvironmentSettings3d, Fog3d,
        FogMode3d, GtaoSettings, ImageRef3d, IrradianceProbe3d, IrradianceSh3d, LightCookie3d,
        Lightmap3d, Lightmap3dSource, LightmapAtlas3d, LightmapUvRect, LightmapUvSet, LodGroup3d,
        LodGroup3dHandles, LodLevel3d, LodLevel3dHandles, LodSettings3d, LodState, Material3d,
        Material3dOptions, Material3dShaderAsset, MaterialInstanceData3d, MaterialLayoutTier,
        Mesh3d, MeshColliderMode, MeshSkin3d, ModelAnimations, ModelInstance3d, ModelNode3d,
        ModelScene3d, ModelSceneOverrides, MorphTargetNames3d, MotionBlurPass, MotionBlurSettings,
        MotionVectors3d, MsaaSamples, MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances,
        NotShadowCaster, NotShadowReceiver, Outline3d, OutlineSettings3d, PointLight,
        ProceduralSky, Projection3d, ReflectionCapture3d, ReflectionCaptureMode, ReflectionProbe3d,
        Render3dPlugin, Render3dShared, RenderFeature3d, RenderFeature3dCascades,
        RenderFeature3dLighting, RenderFeature3dPrepare, RenderFeature3dStage, RenderFeature3dView,
        RenderLayers, SELECTION_OUTLINE_3D_PASS_ID, ShadowBias3d, ShadowConfig3d, ShadowLodPolicy,
        SkinnedMesh, Skybox, SpotLight, SsrPass, SsrSettings, StandardMaterial, TaaPass,
        TaaSettings, TemporalJitter3d, ViewTemporalContext, WorldWind3d, WorldWind3dView,
        WorldWindState3d, geometry, set_weight_by_name,
    };
    pub use nara_render_core::prelude::{
        ColorGradingLut, ColorGradingSettings, FxaaSettings, HdrSettings, PostProcessSettings,
    };
    pub use nara_scene::spatial::{GlobalTransform3d, Transform3d, Visibility};
}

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

pub use nara_render_core::scene3d::RENDER_3D_PLUGIN_ID;

/// The stock `Outline3d` composite, configured by [`OutlineSettings3d`].
pub const SELECTION_OUTLINE_3D_PASS_ID: PassId = PassId("3d.selection_outline");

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
        nara_render_core::scene3d::install_camera3d_extraction(app)?;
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
                SelectionOutline::from_3d_mask(Outline3d::MASK_LABEL),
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
            app.register_asset_loader(nara_render_core::material::Material3dShaderLoader)?;
        }
        nara_render_data::register_render_data_schemas(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: RENDER_3D_PLUGIN_ID,
                message: error.to_string(),
            }
        })
    }
}

#[doc(hidden)]
pub(crate) mod shader;
