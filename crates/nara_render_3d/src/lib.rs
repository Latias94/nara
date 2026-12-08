//! Three-dimensional cameras, mesh instances, lighting, and physically based rendering.

#[cfg(all(test, not(target_family = "wasm")))]
extern crate self as nara_render_3d;

mod authored;
mod camera;
#[cfg(feature = "interaction")]
pub mod camera_rig;
mod components;
mod environment_map;
mod fog;
pub mod geometry;
mod gpu;
mod lightmap;
mod lod;
pub mod material;
mod model_scene;
#[cfg(feature = "interaction")]
pub mod picking;
mod pose;
mod reflection_probe;
mod render_feature;
mod shadow;
mod skin;
mod sky;
pub mod vfx;

pub use camera::{Camera3d, CameraShading3d, MsaaSamples, Projection3d};
#[cfg(all(feature = "interaction", feature = "physics"))]
pub use camera_rig::SpringArmCollision3d;
#[cfg(feature = "interaction")]
pub use camera_rig::{
    CameraBrain3d, CameraRig3dPlugin, CameraShake3dState, CameraTarget3d, FlyCamera3d,
    OrbitCameraState3d, SpringArmState3d, VirtualCamera3d,
};
pub use components::*;
pub use environment_map::{EnvironmentMap, EnvironmentMapError, EnvironmentSettings3d};
pub use fog::{Fog3d, FogMode3d};
pub use gpu::{
    Gpu3dPass, GpuDrivenConfig, GpuDrivenMode, GpuDrivenStats, PsoPrewarmReport, PsoPrewarmTarget,
    Render3dShared, configure_pso_prewarm,
};
#[cfg(any(unix, windows))]
pub use gpu::{open_archive_with_pso, read_pso_manifest};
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
pub use nara_render_data::{
    CameraShake3d, GtaoSettings, OrbitCamera3d, RenderLayers, SpringArm3d, SpringArmSweep3d,
};
pub use nara_scene::components::MeshColliderMode;
#[cfg(feature = "interaction")]
pub use picking::{Pickable3d, PointerPickEvent3d, RayPick3d, RayPick3dPlugin};
pub use pose::{
    BoneSocket, BoneSocketTarget, IkPole3d, LookAtIk3d, POSE_POST_PROCESS_PLUGIN_ID,
    PosePostProcessPlugin, PosePostProcessSet, TwoBoneIk3d,
};
pub use reflection_probe::ReflectionProbe3d;
pub use render_feature::{
    RenderFeature3d, RenderFeature3dCascades, RenderFeature3dLighting, RenderFeature3dPrepare,
    RenderFeature3dShadowCasterView, RenderFeature3dStage, RenderFeature3dView,
};
pub use shadow::{NotShadowCaster, NotShadowReceiver, ShadowBias3d, ShadowConfig3d};
pub use skin::{MeshSkin3d, MeshSkinError};
pub use sky::{
    AtmosphericSky3d, DayNightCycle3d, DayNightMoonLight, DayNightSample, DayNightSunLight,
};

use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::{AssetAppExt, AssetServer, model::register_model_asset_loaders};
use nara_ecs::{
    IntoScheduleConfigs, With, bevy_ecs::schedule::common_conditions::any_match_filter,
};
use nara_render_core::{
    ViewDimension, gpu::RenderPassRegistry, runtime_integration::RenderExtractSet,
};
use nara_scene::spatial::propagate_spatial_3d;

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
        nara_render_data::register_render_data_schemas(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: RENDER_3D_PLUGIN_ID,
                message: error.to_string(),
            }
        })?;
        register_model_asset_loaders(app)?;
        model_scene::install(app)?;
        pose::install(app)?;
        camera::install(app)?;
        lod::install(app)?;
        vfx::install(app)?;
        app.add_systems(CoreStage::Update, sky::advance_day_night)?;
        app.add_systems(
            CoreStage::Extract,
            (sky::update_day_night, sky::propagate_celestial_lights)
                .chain()
                .after(propagate_spatial_3d)
                .before(RenderExtractSet::AdditionalViews)
                .run_if(any_match_filter::<(With<Camera3d>, With<DayNightCycle3d>)>),
        )?;
        app.init_resource::<ShadowConfig3d>()?;
        app.init_resource::<GpuDrivenConfig>()?;
        #[cfg(feature = "interaction")]
        app.init_resource::<gpu::presentation::PresentedMeshes3d>()?;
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
