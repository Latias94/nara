//! Three-dimensional cameras, mesh instances, lighting, and physically based rendering.
//!
//! `runtime` exposes camera extraction, material factors, and presented meshes.
//! `wgpu` also enables the 3D renderer and stock passes.

#[cfg(all(test, not(target_family = "wasm")))]
#[cfg(feature = "wgpu")]
extern crate self as nara_render_3d;

#[cfg(feature = "wgpu")]
mod authored;
#[cfg(feature = "runtime")]
pub mod camera;
#[cfg(feature = "wgpu")]
mod components;
#[cfg(feature = "wgpu")]
mod environment_map;
#[cfg(feature = "wgpu")]
mod fog;
#[cfg(feature = "wgpu")]
pub mod geometry;
#[cfg(feature = "wgpu")]
mod gpu;
#[cfg(feature = "wgpu")]
mod lightmap;
#[cfg(feature = "wgpu")]
mod lod;
#[cfg(feature = "wgpu")]
pub mod material;
#[cfg(feature = "wgpu")]
mod material_shader_loader;
#[cfg(feature = "wgpu")]
mod model_scene;
#[cfg(feature = "wgpu")]
mod motion;
#[cfg(feature = "wgpu")]
mod plugin;
#[cfg(feature = "wgpu")]
mod presented_meshes;
#[cfg(feature = "wgpu")]
mod reflection_probe;
#[cfg(feature = "wgpu")]
mod render_feature;
#[cfg(feature = "wgpu")]
mod shadow;
#[cfg(feature = "wgpu")]
mod skin;
#[cfg(feature = "wgpu")]
mod sky;
#[cfg(feature = "wgpu")]
pub mod vfx;
#[cfg(feature = "wgpu")]
pub use vfx::{
    GpuParticleEmitter3d, GpuParticlePlayback, GpuParticlePlaybackMode, GpuParticleSpawnShape3d,
};
#[cfg(feature = "wgpu")]
mod wind;

#[cfg(feature = "wgpu")]
pub use wind::{WindField3d, WorldWind3d};

#[cfg(feature = "wgpu")]
mod auto_exposure;
#[cfg(feature = "wgpu")]
pub use auto_exposure::AutoExposure3d;
#[cfg(feature = "runtime")]
pub use camera::{
    Camera3d, CameraCut3d, CameraLightingCut3d, CameraShading3d, CameraShotOverride3d,
    CameraShotOverrides3d, MsaaSamples, Projection3d,
};
#[cfg(feature = "wgpu")]
pub use components::*;
#[cfg(feature = "wgpu")]
pub use environment_map::{EnvironmentMap, EnvironmentMapError, EnvironmentSettings3d};
#[cfg(feature = "wgpu")]
pub use fog::{Fog3d, FogMode3d};
#[cfg(feature = "wgpu")]
pub use material_shader_loader::Material3dShaderLoader;
#[cfg(feature = "runtime")]
pub use nara_asset::model::{Material3dAsset, Material3dDescriptor};
#[cfg(feature = "runtime")]
pub use nara_render_core::{PresentedMeshDraw, PresentedMeshes3d, TargetMeshes, ViewDraws};
#[cfg(feature = "runtime")]
pub use nara_render_data::{AlphaMode, BlendMode, StandardMaterial, TextureRef};
#[cfg(feature = "runtime")]
pub const RENDER_3D_CORE_PLUGIN_ID: nara_app::PluginId =
    nara_app::PluginId::new("nara.render.3d.core");
#[cfg(all(feature = "wgpu", any(unix, windows)))]
pub use gpu::read_pso_manifest;
#[cfg(feature = "wgpu")]
pub use gpu::{
    Gpu3dPass, GpuDrivenConfig, GpuDrivenMode, GpuDrivenStats, PsoPrewarmReport, PsoPrewarmTarget,
    configure_pso_prewarm,
};
#[cfg(feature = "wgpu")]
pub use lightmap::*;
#[cfg(feature = "wgpu")]
pub use lod::{
    LodGroup3d, LodGroup3dHandles, LodLevel3d, LodLevel3dHandles, LodSettings3d, LodState,
    ShadowLodPolicy,
};
#[cfg(feature = "wgpu")]
pub use material::{
    MATERIAL_3D_HOOK_ABI_VERSION, Material3d, Material3dOptions, Material3dResourceLayout,
    Material3dShaderAsset, MaterialBindingError, MaterialBindings, MaterialBuildError,
    MaterialExtension, MaterialLayoutTier, ShaderCompileError,
};
#[cfg(feature = "wgpu")]
pub use model_scene::{
    ModelAnimations, ModelInstance3d, ModelNode3d, ModelScene3d, ModelSceneError,
    ModelSceneFailure, ModelSceneOverrides,
};
#[cfg(feature = "wgpu")]
pub use motion::{ViewJitter3d, ViewJitters3d, halton_2_3};
#[cfg(feature = "wgpu")]
pub use nara_render_core::gpu::{ViewFrameContext3d, ViewTemporalContext};
#[cfg(feature = "runtime")]
pub use nara_render_data::{
    AreaLight3d, CameraShake3d, DepthOfFieldSettings, GtaoSettings, LightCookie3d,
    MaterialInstanceData3d, MotionBlurSettings, MotionVectors3d, MultiMesh3d, MultiMesh3dInstance,
    MultiMesh3dInstances, MultiMesh3dInstancesError, OrbitCamera3d, OutlineSettings3d,
    ReflectionCapture3d, ReflectionCaptureError, ReflectionCaptureMode, RenderLayers, SpringArm3d,
    SpringArmSweep3d, SsrSettings, TaaSettings, TemporalJitter3d, builtin_render_data_schemas,
};
#[cfg(feature = "wgpu")]
pub use nara_scene::components::MeshColliderMode;
#[cfg(feature = "wgpu")]
pub use plugin::{Render3dCorePlugin, SELECTION_OUTLINE_3D_PASS_ID, selection_outline_3d};
#[cfg(feature = "wgpu")]
pub use reflection_probe::ReflectionProbe3d;
#[cfg(feature = "wgpu")]
pub use render_feature::{
    AtmosphereLut, FeatureDescriptor, FeatureFlags, FeatureHook, FeatureLocation,
    FeatureTextureError, FeatureTextureErrorKind, FeatureTextureRead, FeatureTextureWrite,
    ProjectedLightMask, Render3dShared, RenderFeature3d, RenderFeature3dAppExt,
    RenderFeature3dCascades, RenderFeature3dLightCookies, RenderFeature3dLighting,
    RenderFeature3dPrepare, RenderFeature3dShadowCasterView, RenderFeature3dStage,
    RenderFeature3dView, ViewBlackboard, ViewMetadata,
};
#[cfg(feature = "wgpu")]
pub use shadow::{NotShadowCaster, NotShadowReceiver, ShadowBias3d, ShadowConfig3d};
#[cfg(feature = "wgpu")]
pub use skin::{MeshSkin3d, MeshSkinError};
#[cfg(feature = "wgpu")]
pub use sky::{
    AtmosphericSky3d, DayNightCycle3d, DayNightMoonLight, DayNightSample, DayNightSunLight,
    atmospheric_sky_for_view,
};

/// Common cameras, meshes, materials, lighting, and world-space effects for 3D scenes.
pub mod prelude {
    #[cfg(feature = "wgpu")]
    pub use crate::vfx::{
        Billboard3d, BillboardAlignment3d, Decal3d, DecalCoverage3d, DecalMaterial3d,
        EmissionShape3d, GpuParticleEmitter3d, GpuParticlePlayback, GpuParticlePlaybackMode,
        GpuParticleSpawnShape3d, LifetimeCurve, NotDecalReceiver, ParticleEmitter3d,
        ParticleSettings3d, ParticleShape3d, Ribbon3d, Trail3d, TrailSettings3d, VfxBlend3d,
        VfxBlendMode, VfxSimulationSet,
    };
    #[cfg(feature = "wgpu")]
    pub use crate::{
        AmbientLight, AreaLight3d, AtmosphereLut, AtmosphericSky3d, AutoExposure3d,
        DayNightCycle3d, DayNightMoonLight, DayNightSample, DayNightSunLight, DirectionalLight,
        EnvironmentMap, EnvironmentSettings3d, FeatureDescriptor, FeatureFlags, Fog3d, FogMode3d,
        GtaoSettings, IrradianceProbe3d, IrradianceSh3d, LightCookie3d, Lightmap3d,
        Lightmap3dSource, LightmapAtlas3d, LightmapUvRect, LightmapUvSet, LodGroup3d,
        LodGroup3dHandles, LodLevel3d, LodLevel3dHandles, LodSettings3d, LodState, Material3d,
        Material3dOptions, Material3dShaderAsset, MaterialInstanceData3d, MaterialLayoutTier,
        Mesh3d, MeshColliderMode, MeshSkin3d, ModelAnimations, ModelInstance3d, ModelNode3d,
        ModelScene3d, ModelSceneOverrides, MorphTargetNames3d, MotionVectors3d, MultiMesh3d,
        MultiMesh3dInstance, MultiMesh3dInstances, NotShadowCaster, NotShadowReceiver, Outline3d,
        PointLight, ProceduralSky, ProjectedLightMask, ReflectionCapture3d, ReflectionCaptureMode,
        ReflectionProbe3d, Render3dCorePlugin, Render3dShared, RenderFeature3d,
        RenderFeature3dAppExt, RenderFeature3dCascades, RenderFeature3dLighting,
        RenderFeature3dPrepare, RenderFeature3dStage, RenderFeature3dView, RenderLayers,
        SELECTION_OUTLINE_3D_PASS_ID, ShadowBias3d, ShadowConfig3d, ShadowLodPolicy, SkinnedMesh,
        Skybox, SpotLight, TemporalJitter3d, TextureRef, ViewBlackboard, ViewFrameContext3d,
        ViewMetadata, ViewTemporalContext, WindField3d, WorldWind3d, geometry, set_weight_by_name,
    };
    #[cfg(feature = "runtime")]
    pub use crate::{
        Camera3d, CameraCut3d, CameraLightingCut3d, CameraShading3d, DepthOfFieldSettings,
        Material3dAsset, Material3dDescriptor, MotionBlurSettings, MsaaSamples, OutlineSettings3d,
        Projection3d, SsrSettings, StandardMaterial, TaaSettings,
    };
    #[cfg(feature = "wgpu")]
    pub use nara_render_core::prelude::{
        ColorGradingLut, ColorGradingSettings, FxaaSettings, HdrSettings, SharpenSettings,
    };
    #[cfg(feature = "runtime")]
    pub use nara_scene::spatial::{GlobalTransform3d, Transform3d, Visibility};
}

#[doc(hidden)]
#[cfg(feature = "wgpu")]
pub(crate) mod shader;

#[cfg(all(feature = "wgpu", target_arch = "wasm32", target_os = "unknown"))]
mod web_pso;
#[cfg(all(feature = "wgpu", target_arch = "wasm32", target_os = "unknown"))]
pub use web_pso::load_web_pso_manifest;
