//! Three-dimensional cameras, mesh instances, lighting, and physically based rendering.
//!
//! `runtime` exposes camera extraction, material factors, and presented meshes.
//! `wgpu` also enables the 3D renderer and stock passes.

#[cfg(all(test, not(target_family = "wasm")))]
#[cfg(feature = "wgpu")]
extern crate self as nara_render_3d;

#[cfg(feature = "wgpu")]
mod atmosphere;
#[cfg(feature = "wgpu")]
mod authored;
#[cfg(feature = "wgpu")]
pub use atmosphere::{PbrViewInheritance, fog_for_view, global_godrays};
#[cfg(feature = "runtime")]
pub mod camera;
#[cfg(feature = "wgpu")]
mod components;
#[cfg(all(feature = "debug-draw", feature = "wgpu"))]
pub mod debug_draw;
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
use nara_render_data_3d::model_scene;
#[cfg(feature = "wgpu")]
mod motion;
#[cfg(feature = "wgpu")]
mod plugin;
#[cfg(feature = "wgpu")]
mod presented_meshes;
#[cfg(feature = "wgpu")]
mod render_effects;
#[cfg(feature = "wgpu")]
mod render_feature;
#[cfg(feature = "wgpu")]
mod shadow;
#[cfg(feature = "wgpu")]
mod sky;
#[cfg(feature = "wgpu")]
mod visibility;
#[cfg(feature = "wgpu")]
mod wind;
#[cfg(feature = "wgpu")]
mod world_fields;

#[cfg(feature = "wgpu")]
pub use wind::WindField3d;
#[cfg(feature = "wgpu")]
pub use world_fields::{
    ActiveWaterCausticSource3d, WaterCausticsMetadata3d, WorldAccumulationFieldMetadata,
    WorldFieldBounds3d, WorldFieldScope, WorldFieldShared, WorldHydrologyFieldMetadata,
    WorldTerrainHeightFieldMetadata,
};

#[cfg(feature = "wgpu")]
mod auto_exposure;
#[cfg(feature = "wgpu")]
pub use auto_exposure::AutoExposure3d;
#[cfg(feature = "runtime")]
pub use camera::{
    ActiveCameraLenses, Camera, CameraCut3d, CameraEntityExclusions3d, CameraLightingCut3d,
    CameraPipeline, CameraProjection, CameraShading3d, CameraShadows3d, CameraShotOverrides,
    MsaaSamples, Pbr3dCameraConfig, PbrViewPose, PbrViewPoses, PbrViewSet, ShotOverride,
    install_pbr_view_extraction,
};
#[cfg(feature = "wgpu")]
pub use components::*;
#[cfg(feature = "wgpu")]
pub use fog::{Fog3d, FogMode3d};
#[cfg(feature = "wgpu")]
pub use gpu::gi_status::{Gi3dIssue, Gi3dViewStatus};
#[cfg(feature = "wgpu")]
pub(crate) use gpu::ibl::RadianceMap;
#[cfg(feature = "wgpu")]
pub use gpu::ibl::{EnvironmentMap, EnvironmentMapError, EnvironmentSettings3d};
#[cfg(all(feature = "wgpu", any(unix, windows)))]
pub use gpu::read_pso_manifest;
#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
pub use gpu::rt_scene::trace::RtTracePipeline;
#[cfg(feature = "wgpu")]
pub use gpu::scene_lighting_layout_entries;
#[cfg(feature = "wgpu")]
pub use gpu::screen_lighting::{ScreenLightingFallbacks, contact_shadow_layout};
#[cfg(feature = "wgpu")]
pub use gpu::{
    BindlessAdmissionStats, CameraGeometry3d, CascadeAction, CascadeRedraw, CascadeStats,
    DepthEffectDiagnostics, Gpu3dPass, GpuDrivenConfig, GpuDrivenMode, GpuDrivenStats,
    LightAtlasAdmission, LightAtlasDrop, LightAtlasFallback, LightAtlasSource,
    MaterialSubmissionStats, MultiMesh3dUpdateMetrics, PbrSpecialization, PbrSpecializationPolicy,
    PipelineSkip3d, ProducerHistory3d, PsoPrewarmDemand, PsoPrewarmOutcome, PsoPrewarmReport,
    PsoPrewarmTarget, ScalarAtlasStats, SelectionMask3dPass, SelectionMesh3d, SelectionSnapshot3d,
    ViewVisibility, configure_pso_prewarm,
};
#[cfg(feature = "wgpu")]
pub use gpu::{ObbInverseAxes, clusters, fog as view_fog, rt_scene::RtSceneAnchor};
#[cfg(feature = "wgpu")]
pub use lightmap::*;
#[cfg(feature = "wgpu")]
pub use lod::{LodGroup3d, LodLevel3d, LodSettings3d, LodState, ShadowLodPolicy};
#[cfg(feature = "wgpu")]
pub use material::{
    MATERIAL_3D_HOOK_ABI_VERSION, Material3dOptions, Material3dPropertyAnimationPlugin,
    Material3dResourceLayout, MaterialBindingError, MaterialBindings, MaterialBuildError,
    MaterialExtension, MaterialLayoutTier, Shader3dAsset, ShaderCompileError, ShaderMaterial3d,
    StylizedInkMaterialPreset3d,
};
#[cfg(feature = "wgpu")]
pub use material_shader_loader::Shader3dLoader;
#[cfg(feature = "wgpu")]
pub use model_scene::{
    ModelAnimations, ModelNode3d, ModelScene3d, ModelSceneError, ModelSceneFailure,
    ModelSceneOverrides, Render3dPrepStats,
};
#[cfg(feature = "wgpu")]
pub use motion::{ViewJitter3d, ViewJitters3d, halton_2_3};
#[cfg(feature = "runtime")]
pub use nara_asset::model::{Material3dAsset, Material3dDescriptor};
#[cfg(feature = "runtime")]
pub const RENDER_3D_CORE_PLUGIN_ID: nara_app::PluginId =
    nara_app::PluginId::new("nara.render.3d.core");
#[cfg(feature = "wgpu")]
pub use gpu::ReflectionProbe3d;
#[cfg(feature = "wgpu")]
pub use gpu::assert_webgpu_core_layout;
#[cfg(feature = "wgpu")]
pub use nara_render_core::gpu::{ViewFrameContext3d, ViewTemporalContext};
#[cfg(feature = "runtime")]
pub use nara_render_core::{PresentedMeshDraw, PresentedMeshes3d, TargetMeshes, ViewDraws};
#[cfg(feature = "runtime")]
pub use nara_render_data::{
    AlphaMode, BlendMode, RenderLayers, RenderQualityTier, TextureRef, builtin_render_data_schemas,
};
#[cfg(feature = "runtime")]
pub use nara_render_data_3d::{
    AdmissionPolicy, AmbientCubeGrid3d, AreaLight3d, CameraOcclusionFade3d, DepthOfFieldSettings,
    DetailLayer3d, GtaoSettings, LightCookie3d, MaterialInstanceData3d, Mesh3dExt, Mesh3dSpawn,
    MeshletCullingSeam, MeshletData3d, MotionBlurSettings, MotionVectors3d, MultiMesh3d,
    MultiMesh3dInstance, MultiMesh3dInstances, MultiMesh3dInstancesError, MultiMeshLod3d,
    OccludedSilhouette3d, OcclusionFadeViewPolicy, OutlineSettings3d, PortalLink3d, PortalRoom3d,
    PortalRoomId, PortalVisibilityCamera3d, PortalVisibilityConfig, ReflectionCapture3d,
    ReflectionCaptureError, ReflectionCaptureMode, RenderDebugView3d, RenderScalePolicy,
    ShadowMobility3d, SkinnedMultiMesh3d, SkinnedPaletteBuffer3d, SoftwareOccluder3d,
    SoftwareOccluderConfig, Sprite3dPickHit, Sprite3dPickQuad, Sprite3dPickSnapshot, SsilSettings,
    SsrSettings, StandardMaterial, SurfaceMapping3d, TaaSettings, TacticalCutawayReceiver3d,
    TacticalCutawaySettings3d, TemporalJitter3d, TemporalUpscaler, UpscalerPreference,
    ViewOcclusionFades3d, builtin_render_data_3d_schemas, register_visibility_schemas,
};
#[cfg(feature = "wgpu")]
pub use nara_scene::components::MeshColliderMode;
#[cfg(feature = "runtime")]
pub use nara_scene::spatial::is_origin_exempt;
#[cfg(feature = "wgpu")]
pub use plugin::{
    Render3dCorePlugin, Render3dPlugins, SELECTION_OUTLINE_3D_PASS_ID, selection_outline_3d,
};
#[cfg(feature = "wgpu")]
pub use render_effects::{
    DecalFrustum3d, DecalTargets3d, EffectPsoContext3d, EffectPsoOwnerId, EffectPsoPassKind,
    EffectPsoRecipeKey3d, EffectPsoView3d, EffectView3d, RenderEffects3d, SortedTransparency3d,
    TransparencyMode,
};
#[cfg(feature = "wgpu")]
pub use render_feature::{
    AtmosphereLut, ComputeOnlyFeatureError, DirectionalShadowCaster3d, FeatureDescriptor,
    FeatureFlags, FeatureHook, FeatureLocation, FeatureSurfaceOutputs, FeatureTextureError,
    FeatureTextureErrorKind, FeatureTextureRead, FeatureTextureWrite, ProjectedLightMask,
    Render3dShared, RenderFeature3d, RenderFeature3dAppExt, RenderFeature3dCascades,
    RenderFeature3dLightCookies, RenderFeature3dLighting, RenderFeature3dPrepare,
    RenderFeature3dShadowCasterView, RenderFeature3dStage, RenderFeature3dView, ShadowProjection,
    ShadowStability, ViewBlackboard, ViewMetadata,
};
#[cfg(feature = "wgpu")]
pub use shadow::{
    NotShadowCaster, NotShadowReceiver, ShadowBias3d, ShadowConfig3d, ShadowFilterMode,
};
#[cfg(feature = "wgpu")]
pub use sky::{
    AtmosphericSky3d, DayNightCycle3d, DayNightMoonLight, DayNightSample, DayNightSunLight,
    atmospheric_sky_for_view,
};

/// Common cameras, meshes, materials, lighting, and world-space effects for 3D scenes.
pub mod prelude {
    #[cfg(feature = "runtime")]
    pub use crate::{
        AdmissionPolicy, Camera, CameraCut3d, CameraEntityExclusions3d, CameraLightingCut3d,
        CameraOcclusionFade3d, CameraPipeline, CameraProjection, CameraShading3d, CameraShadows3d,
        CameraShotOverrides, DepthOfFieldSettings, Material3dAsset, Material3dDescriptor,
        MotionBlurSettings, MsaaSamples, OccludedSilhouette3d, OcclusionFadeViewPolicy,
        OutlineSettings3d, Pbr3dCameraConfig, PbrViewSet, RenderDebugView3d, RenderScalePolicy,
        ShotOverride, Sprite3dPickHit, Sprite3dPickQuad, Sprite3dPickSnapshot, SsrSettings,
        StandardMaterial, TaaSettings, TacticalCutawayReceiver3d, TacticalCutawaySettings3d,
        TemporalUpscaler, UpscalerPreference, ViewOcclusionFades3d, install_pbr_view_extraction,
    };
    #[cfg(feature = "runtime")]
    pub use crate::{AmbientCubeGrid3d, DetailLayer3d, SsilSettings, SurfaceMapping3d};
    #[cfg(feature = "wgpu")]
    pub use crate::{
        AmbientLight, AreaLight3d, AtmosphereLut, AtmosphericSky3d, AutoExposure3d,
        BindlessAdmissionStats, DayNightCycle3d, DayNightMoonLight, DayNightSample,
        DayNightSunLight, DirectionalLight, EnvironmentMap, EnvironmentSettings3d,
        FeatureDescriptor, FeatureFlags, FeatureSurfaceOutputs, Fog3d, FogMode3d, GpuDrivenConfig,
        GpuDrivenMode, GpuDrivenStats, GtaoSettings, IrradianceProbe3d, IrradianceSh3d,
        LightCookie3d, Lightmap3d, Lightmap3dSource, LightmapAtlas3d, LightmapPageLayout,
        LightmapUvRect, LightmapUvSet, LodGroup3d, LodLevel3d, LodSettings3d, LodState,
        Material3dOptions, MaterialInstanceData3d, MaterialLayoutTier, MaterialSubmissionStats,
        Mesh3d, Mesh3dExt, Mesh3dSpawn, MeshColliderMode, ModelAnimations, ModelNode3d,
        ModelScene3d, ModelSceneOverrides, MorphTargetNames3d, MotionVectors3d, MultiMesh3d,
        MultiMesh3dInstance, MultiMesh3dInstances, MultiMeshLod3d, NotShadowCaster,
        NotShadowReceiver, Outline3d, PointLight, ProceduralSky, ProjectedLightMask,
        ReflectionCapture3d, ReflectionCaptureMode, ReflectionProbe3d, Render3dCorePlugin,
        Render3dPlugins, Render3dShared, RenderFeature3d, RenderFeature3dAppExt,
        RenderFeature3dCascades, RenderFeature3dLighting, RenderFeature3dPrepare,
        RenderFeature3dStage, RenderFeature3dView, RenderLayers, RenderQualityTier,
        SELECTION_OUTLINE_3D_PASS_ID, Shader3dAsset, ShaderMaterial3d, ShadowBias3d,
        ShadowConfig3d, ShadowFilterMode, ShadowLodPolicy, ShadowMobility3d, ShadowStability,
        SkinnedMesh, SkinnedMultiMesh3d, SkinnedPaletteBuffer3d, Skybox, SpotLight,
        TemporalJitter3d, TextureRef, TransparencyMode, ViewBlackboard, ViewFrameContext3d,
        ViewMetadata, ViewTemporalContext, WindField3d, geometry, set_weight_by_name,
    };
    #[cfg(feature = "wgpu")]
    pub use nara_render_core::prelude::{
        ColorGradingLut, ColorGradingSettings, FxaaSettings, HdrSettings, SharpenSettings,
    };
    #[cfg(feature = "runtime")]
    pub use nara_scene::spatial::{
        GlobalTransform, InheritedVisibility, StaticTransform, Transform, Visibility,
    };
}

#[doc(hidden)]
#[cfg(feature = "wgpu")]
pub(crate) mod shader;

#[cfg(all(feature = "wgpu", target_arch = "wasm32", target_os = "unknown"))]
mod web_pso;
#[cfg(all(feature = "wgpu", target_arch = "wasm32", target_os = "unknown"))]
pub use web_pso::load_web_pso_manifest;
