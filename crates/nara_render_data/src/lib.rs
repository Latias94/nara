//! Headless, GPU- and window-free rendering and gameplay authoring components.
//!
//! It stays free of `wgpu`, `winit`, `nara_window`, `nara_render_core`, and native audio/input
//! device crates. GPU renderers and headless tooling (`nara_project`, `nara_editor_core`) share
//! exact Rust component identities from this crate.

macro_rules! render_setters {
    ($($method:ident($field:ident: $ty:ty)),+ $(,)?) => {$(
        #[doc = concat!("Sets [`Self::", stringify!($field), "`].")]
        #[must_use]
        pub const fn $method(mut self, $field: $ty) -> Self {
            self.$field = $field;
            self
        }
    )+};
}

pub mod atmosphere3d;
mod auto_exposure3d;
mod volumes;
pub use volumes::*;
mod camera;
pub use camera::*;
mod camera_presentation;
mod canvas_group_2d;
#[cfg(feature = "runtime")]
pub mod cascade_fit;
pub mod clusters;
mod components2d;
mod components3d;
mod detail_layer;
mod dirty_revision;
pub mod geometry;
mod gi3d;
mod gpu_particle_playback;
mod gpu_particles2d;
pub mod gpu_particles3d;
#[cfg(feature = "runtime")]
pub mod light_extraction;
#[cfg(feature = "runtime")]
pub mod local_shadows;
pub mod lod_selection;
pub mod morph_packing;
pub mod skinning;
#[cfg(feature = "runtime")]
pub mod surface_packing;
pub mod view_geometry;

/// Suppresses decal projection onto the visible opaque or alpha-masked fragments of a mesh.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, nara_ecs::Component, nara_reflect::Schema)]
#[schema(
    id = "nara.NotDecalReceiver",
    version = 1,
    group = "Rendering",
    authoring_initial
)]
pub struct NotDecalReceiver;

mod bitmap_ascii;
mod heightfield_sources;
mod hydrology3d;
mod layers;
mod lighting2d;
mod lighting3d;
mod lightmap3d;
mod material;
pub mod material_animation;
#[cfg(feature = "runtime")]
pub mod render_assets3d;
pub use material_animation::{
    MaterialAnimationTarget, MaterialParameterOverrides, MaterialParameterValue,
};
pub mod mesh2d;
mod mesh3d;
pub mod meshlet;
pub mod model_bounds;
#[cfg(feature = "model-scene")]
pub mod model_scene;
mod multi_mesh_2d;
mod multi_mesh_3d;
mod multi_mesh_batch;
mod occlusion_fade;
pub mod particles;
mod post_process3d;
mod projection3d;
mod reflection_capture3d;
mod skeleton2d;
pub mod software_occluder;
mod sprite;
mod sprite3d_pick;
mod text2d;
mod tile_animation;
pub use text2d::*;
pub use tile_animation::*;
mod surface_accumulation;
pub mod visibility;
pub mod visibility_scene;
mod volumetric_fog3d;
pub mod world3d;
mod world_ui;

pub use atmosphere3d::{
    AtmosphericSky3d, CloudIblLobe3d, CloudIblSummary3d, CloudWeatherMap3d, DayNightClock,
    DayNightCycle3d, DayNightSample, HeroCloudVolume3d,
};
pub use auto_exposure3d::AutoExposure3d;
pub use camera_presentation::{CameraPresentationPoses, InternalViewProducer};
pub use canvas_group_2d::{
    BackBufferCopy2d, BackBufferSprite2d, CanvasBlendMode2d, CanvasGroup2d, ClipMask2d,
    SpriteMask2d, SpriteMaskMode, SpriteMaskReceiver2d,
};
pub use detail_layer::{DetailLayer3d, SurfaceMapping3d};
pub use dirty_revision::{DirtyRevisionStats, FullFallbackReason};
pub use gi3d::{AmbientCubeGrid3d, DdgiCascade3d, DdgiVolume3d, SscsSettings, SsilSettings};
pub use gi3d::{GiDirtyRegion3d, GiDirtyRegionShape3d, GiEmissiveProxy3d, GiEmissiveProxyShape3d};
pub use gpu_particle_playback::{
    GpuParticleDimension, GpuParticlePlayback, GpuParticlePlaybackMode,
};
pub use gpu_particles2d::{
    GpuParticleEmitter2d, GpuParticleSpawnShape2d, MAX_GPU_PARTICLES_PER_EMITTER_2D,
};
pub use gpu_particles3d::{
    GpuParticleAtlas3d, GpuParticleEmitter3d, GpuParticleMesh3d, GpuParticleRenderer3d,
    GpuParticleSpawnShape3d, GpuParticleWorldInteraction3d, VfxBlendMode,
};
pub use heightfield_sources::{
    FoliageField3dSource, FoliageSettings3d, Terrain3dSource, TerrainLayer3d, TerrainMaterialSet3d,
    TerrainMaterialSplat3d, TerrainSettings3d, TerrainSplatTexel3d,
};
pub use hydrology3d::{
    HydrologyField3d, HydrologySample3d, HydrologyWaterBody3d, River3d, RiverControlPoint3d,
    WaterPhase3d, WaterSurfaceQuery, freeze_potential,
};
pub use lightmap3d::packing as lightmap_packing;
pub use lightmap3d::{
    IrradianceProbe3d, IrradianceSh3d, Lightmap3d, Lightmap3dSource, LightmapAtlas3d,
    LightmapAtlasError, LightmapPageLayout, LightmapUvRect, LightmapUvSet,
};
#[cfg(feature = "runtime")]
pub use mesh3d::resolve_image_product;
pub use mesh3d::{
    Mesh3dExt, Mesh3dSpawn, MorphTargetNames3d, MorphWeightByNameError, SkinnedMesh,
    SkinnedMeshError, Skybox, set_weight_by_name,
};
pub use meshlet::{
    MeshletBounds, MeshletCullResult, MeshletCullingSeam, MeshletData3d, MeshletError,
    MeshletTable, MeshletView, build_meshlets, cull_meshlets, try_build_meshlets,
};
pub use model_bounds::{
    ModelBounds3d, ModelGroundPolicy, ModelPlacement3d, ModelPlacementError, ModelScalePolicy,
};
pub use multi_mesh_2d::{
    Aabb2d, MultiMesh2d, MultiMesh2dInstance, MultiMesh2dInstances, MultiMesh2dInstancesError,
};
pub use multi_mesh_3d::{
    MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, MultiMesh3dInstancesError,
    MultiMeshLod3d,
};
pub use multi_mesh_batch::{MultiMesh2dBatch, MultiMesh3dBatch, MultiMeshBatch};
pub use nara_asset::{AlphaMode, BlendMode, RenderImage2d, TextureRef};
pub use nara_render_settings::{
    BloomMode, BloomSettings, ColorGradingLut, ColorGradingLutError, ColorGradingSettings,
    FxaaSettings, HdrSettings, LutDomain, OutlineSettings3d, RenderQualityTier, ScreenFadeSettings,
    ShadowBias3d, ShadowConfig3d, SharpenSettings, ToneMapping, VignetteSettings,
};
pub use nara_scene::render_assets::{Mesh3d, StandardMaterial};
pub use occlusion_fade::{CameraOcclusionFade3d, OcclusionFadeViewPolicy, ViewOcclusionFades3d};
pub use post_process3d::{
    DepthOfFieldSettings, InkCreaseSettings3d, MotionBlurSettings, MotionVectors3d,
    PainterlySettings3d, SsrSettings, TaaSettings, TemporalJitter3d,
};
pub use software_occluder::{SoftwareDepthBuffer, SoftwareOccluder3d, SoftwareOccluderConfig};
#[cfg(feature = "runtime")]
pub use visibility::register_visibility_schemas;
pub use visibility::{
    InvalidPortal, PortalLink3d, PortalRoom3d, PortalRoomId, PortalScissorRect,
    PortalVisibilityCamera3d, PortalVisibilityConfig, PortalVisibilityGraph,
    PortalVisibilityResult,
};
pub use visibility_scene::{VisibilityScene3d, VisibilityScratch3d, VisibilityView3d};
pub mod prelude {
    pub use crate::{
        DetailLayer3d, InkCreaseSettings3d, MeshBuilder3d, PainterlySettings3d, Pickable3d,
        SurfaceMapping3d,
    };
    pub use nara_asset::AssetSlot;
    pub use nara_asset::model::{AuxVertexStream3d, MeshAuxVertex};
}
pub use projection3d::CameraProjection;
pub use reflection_capture3d::{
    ReflectionCapture3d, ReflectionCaptureError, ReflectionCaptureMode,
};
pub use skeleton2d::{
    Bone2d, MeshSkin2d, Skeleton2d, Skeleton2dError, Skeleton2dInspectionReport, Skeleton2dSocket,
    SkeletonEntity2d, SkinWeight2d, VertexWeightIssue,
};
pub use surface_accumulation::{
    SurfaceAccumulation3d, SurfaceAccumulationOverrides3d, SurfaceAccumulationShelter3d,
    SurfaceAccumulationWarmSource3d,
};
pub use volumetric_fog3d::{
    FogGridDimensions, FogVolume3d, FogVolumeBlend3d, FogVolumeShape3d, VolumetricFog3d,
};
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, nara_ecs::SystemSet)]
pub struct VfxSimulationSet;

pub use components2d::{ParallaxLayer2d, Pickable2d, Pickable3d, Trail2d};
pub use components3d::{
    EnvironmentSettings3d, GtaoSettings, LodGroup3d, LodLevel3d, LodSettings3d,
    MaterialInstanceData3d, NotShadowCaster, NotShadowReceiver, Outline3d, ProceduralSky,
    ShadowLodPolicy,
};
pub use layers::RenderLayers;
pub use lighting2d::{
    DirectionalLight2d, Emissive2d, InvalidOccluderPolygon, LightBlendMode2d, LightInfluence2d,
    LightMaskChannel2d, LightOccluder2d, LightOccluderOptions2d, LightOccluderShape2d,
    LightReceiver2d, LightShadow2d, LightSurface2d, LightTransmittance2d, LightZRange2d,
    Lighting2d, LightingRaster2d, LightingSnap2d, LocalLightOptics2d, Msaa2d, OccluderPolygon2d,
    PointLight2d, SelfShadow2d, SpotLight2d, TilemapOccluderSource2d, Unlit2d,
};
pub use lighting3d::{
    AreaLight3d, AreaLightRect3d, CookieAtlasLayout, CookieAtlasLimits, CookieAtlasRegion,
    CookiePixels, LightCookie3d,
};
pub use material::{Material2dCodecError, Material2dData, Material2dParameter, Material2dProof};
pub use mesh2d::Mesh2dSource;
pub use nara_core::RenderLayerMask;
pub use nara_sprite_anim::TextureRegion;
pub use particles::{
    EmissionBatch, EmissionShape2d, EmissionState, LifetimeRamp, MAX_PARTICLES_PER_EMITTER_2D,
    ParticleClock2d, ParticleColorRamp2d, ParticleColorStop2d, ParticleEmitter2d,
    ParticleEmitterConfig, ParticleEmitterError, ParticleRange2d, ParticleSizeRamp2d,
    ParticleSizeStop2d, RampLerp,
};
pub use sprite::SpriteAnchor;
pub use sprite3d_pick::{Sprite3dPickHit, Sprite3dPickQuad, Sprite3dPickSnapshot};
mod global_shader_params;
pub use geometry::MeshBuilder3d;
pub use global_shader_params::GlobalShaderParams;
pub use world_ui::{WorldUi3d, WorldUiBillboard, WorldUiResolution, WorldUiSource};
pub use world3d::{
    InteractorShape3d, OceanSpectrumConfig, VolumetricClouds3d, VolumetricGodrays3d, Water3d,
    WaterExclusion3d, WaterExclusionShape3d, WaterFloater3d, WaterSurfaceSample, WaterWaveModel,
    WorldInteractor3d, resolve_water_subdivisions,
};

macro_rules! render_components {
    ($visit:ident) => {
        $visit!(
            RenderLayers,
            CanvasGroup2d,
            ClipMask2d,
            BackBufferCopy2d,
            BackBufferSprite2d,
            SpriteMask2d,
            SpriteMaskReceiver2d,
            MultiMesh2d,
            MultiMesh3d,
            AreaLight3d,
            LightCookie3d,
            ReflectionCapture3d,
            MaterialInstanceData3d,
            MaterialParameterOverrides,
            DetailLayer3d,
            NotShadowCaster,
            NotShadowReceiver,
            Unlit2d,
            Pickable2d,
            Pickable3d,
            PointLight2d,
            DirectionalLight2d,
            SpotLight2d,
            Lighting2d,
            LightOccluder2d,
            LightInfluence2d,
            LightReceiver2d,
            LightOccluderOptions2d,
            LocalLightOptics2d,
            LightSurface2d,
            Emissive2d,
            LightingRaster2d,
            LightTransmittance2d,
            TilemapOccluderSource2d,
            ParallaxLayer2d,
            Trail2d,
            ParticleEmitter2d,
            GpuParticleEmitter2d,
            Mesh2dSource,
            Skeleton2d,
            Bone2d,
            MeshSkin2d,
            LodGroup3d,
            LodSettings3d,
            CameraOcclusionFade3d,
            Outline3d,
            ProceduralSky,
            GtaoSettings,
            SsilSettings,
            SscsSettings,
            DdgiVolume3d,
            GiDirtyRegion3d,
            GiEmissiveProxy3d,
            AmbientCubeGrid3d,
            HdrSettings,
            SharpenSettings,
            BloomSettings,
            VignetteSettings,
            ScreenFadeSettings,
            FxaaSettings,
            ColorGradingSettings,
            AtmosphereSettings,
            OutlineSettings3d,
            MotionVectors3d,
            TemporalJitter3d,
            DepthOfFieldSettings,
            MotionBlurSettings,
            SsrSettings,
            TaaSettings,
            PainterlySettings3d,
            InkCreaseSettings3d,
            VolumetricFog3d,
            FogVolume3d,
            EnvironmentSettings3d,
            WorldUi3d,
            AtmosphericSky3d,
            DayNightCycle3d,
            AutoExposure3d,
            GpuParticleEmitter3d,
            Water3d,
            River3d,
            VolumetricClouds3d,
            CloudWeatherMap3d,
            HeroCloudVolume3d,
            VolumetricGodrays3d,
            WorldInteractor3d,
            WaterFloater3d,
            Terrain3dSource,
            SurfaceAccumulation3d,
            SurfaceAccumulationOverrides3d,
            SurfaceAccumulationShelter3d,
            SurfaceAccumulationWarmSource3d,
            FoliageField3dSource,
            Lightmap3dSource,
            LightmapAtlas3d,
            IrradianceProbe3d,
        )
    };
}

/// Optional shadow and decal schemas for tools. Pair with `register_render_visibility_schemas`
/// on the runtime side. These extend the fixed built-in catalog only on request.
pub fn render_visibility_schemas()
-> Result<Vec<nara_reflect::ComponentSchema>, nara_reflect::ComponentCodecError> {
    use nara_reflect::Schema as _;
    Ok(vec![
        NotDecalReceiver::type_schema()?,
        LightShadow2d::type_schema()?,
        LightOccluderShape2d::type_schema()?,
    ])
}

/// Registers the components in [`render_visibility_schemas`] for reflection and native scenes.
/// Returns a `MissingRegistry` registration error when neither registry is installed.
#[cfg(feature = "runtime")]
pub fn register_render_visibility_schemas(
    app: &mut nara_app::App,
) -> Result<(), Box<nara_scene::SceneError>> {
    use nara_scene::register_builtin_scene_component;
    if !has_visibility_registry(app) {
        return Err(Box::new(nara_scene::SceneError::from(
            nara_reflect::SchemaRegistrationError::MissingRegistry,
        )));
    }
    register_builtin_scene_component::<NotDecalReceiver>(app)?;
    register_builtin_scene_component::<LightShadow2d>(app)?;
    register_builtin_scene_component::<LightOccluderShape2d>(app)?;
    Ok(())
}

#[cfg(feature = "runtime")]
fn has_visibility_registry(app: &nara_app::App) -> bool {
    nara_reflect::component_registry(app.world()).is_some()
        || app.world().contains_resource::<nara_scene::SceneRegistry>()
}

#[cfg(feature = "runtime")]
pub const RENDER_VISIBILITY_PLUGIN_ID: nara_app::PluginId =
    nara_app::PluginId::new("nara.render.visibility");

/// Opts into shadow and decal schemas. Install reflection or scene loading before startup.
#[cfg(feature = "runtime")]
#[derive(Clone, Copy, Debug, Default)]
pub struct RenderVisibilityPlugin;

#[cfg(feature = "runtime")]
impl nara_app::Plugin for RenderVisibilityPlugin {
    fn declaration() -> &'static nara_app::PluginDeclaration {
        const DECLARATION: nara_app::PluginDeclaration = nara_app::PluginDeclaration::new(
            RENDER_VISIBILITY_PLUGIN_ID,
            nara_app::PluginCategory::Core,
        )
        .with_rollback_compatibility(nara_app::RollbackCompatibility::Deterministic);
        &DECLARATION
    }

    fn build(&self, app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        if has_visibility_registry(app) {
            Self::register(app)?;
        }
        Ok(())
    }

    fn finish(&self, app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        Self::register(app)
    }
}

#[cfg(feature = "runtime")]
impl RenderVisibilityPlugin {
    fn register(app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        register_render_visibility_schemas(app).map_err(|error| {
            nara_app::PluginError::SetupFailed {
                plugin: RENDER_VISIBILITY_PLUGIN_ID,
                message: error.to_string(),
            }
        })
    }
}

/// Returns the shared built-in schema catalog for rendering and authored gameplay data.
pub fn builtin_render_data_schemas()
-> Result<Vec<nara_reflect::ComponentSchema>, nara_reflect::ComponentCodecError> {
    use nara_reflect::Schema as _;

    macro_rules! schemas {
        ($($component:ty,)*) => { Ok(vec![$(<$component>::type_schema()?),*]) };
    }
    render_components!(schemas)
}

/// Registers the built-in schemas with reflection and native scene loading when installed.
#[cfg(feature = "runtime")]
pub fn register_render_data_schemas(
    app: &mut nara_app::App,
) -> Result<(), Box<nara_scene::SceneError>> {
    use nara_scene::{components::SceneAssetLinks, register_builtin_scene_component};

    macro_rules! register {
        ($($component:ty,)*) => {{ $(register_builtin_scene_component::<$component>(app)?;)* }};
    }
    render_components!(register);
    nara_scene::register_scene_dependency_kinds(app, DetailLayer3d::visit_asset_links)
        .map_err(nara_scene::SceneError::from)?;
    nara_scene::register_scene_dependency_kinds(app, |settings: &ColorGradingSettings, visit| {
        for (field, product) in ["lut", "secondary_lut"]
            .into_iter()
            .zip(settings.lut_products())
        {
            if let Some(product) = product {
                visit(field, product, nara_asset::NpakEntryKind::Image);
            }
        }
    })
    .map_err(nara_scene::SceneError::from)?;
    nara_scene::register_scene_dependency_kinds(app, |settings: &AtmosphereSettings, visit| {
        if let Some(product) = settings.lut.as_ref().and_then(|v| v.image().product_ref()) {
            visit("lut", product, nara_asset::NpakEntryKind::Image);
        }
    })
    .map_err(nara_scene::SceneError::from)?;
    nara_scene::register_scene_dependency_kinds(app, |map: &CloudWeatherMap3d, visit| {
        if let Some(image) = map
            .image
            .as_ref()
            .and_then(nara_asset::AssetSlot::product_ref)
        {
            visit("image", image, nara_asset::NpakEntryKind::Image);
        }
    })
    .map_err(nara_scene::SceneError::from)?;
    Ok(())
}

#[cfg(feature = "runtime")]
pub const RENDER_DATA_PLUGIN_ID: nara_app::PluginId = nara_app::PluginId::new("nara.render.data");

/// Registers the shared built-in schemas with any installed reflection or scene registry.
#[cfg(feature = "runtime")]
#[derive(Clone, Copy, Debug, Default)]
pub struct RenderDataPlugin;

#[cfg(feature = "runtime")]
impl nara_app::Plugin for RenderDataPlugin {
    fn declaration() -> &'static nara_app::PluginDeclaration {
        const DECLARATION: nara_app::PluginDeclaration =
            nara_app::PluginDeclaration::new(RENDER_DATA_PLUGIN_ID, nara_app::PluginCategory::Core)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::Deterministic);
        &DECLARATION
    }

    fn build(&self, app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        register_render_data_schemas(app).map_err(|error| nara_app::PluginError::SetupFailed {
            plugin: RENDER_DATA_PLUGIN_ID,
            message: error.to_string(),
        })
    }

    fn finish(&self, app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        register_render_data_schemas(app).map_err(|error| nara_app::PluginError::SetupFailed {
            plugin: RENDER_DATA_PLUGIN_ID,
            message: error.to_string(),
        })
    }
}

#[cfg(all(test, feature = "runtime"))]
mod tests {
    use nara_app::App;
    use nara_ecs::Component;
    use nara_reflect::{ComponentRegistryPlugin, RegisterSchema, Schema, SchemaRegistrationError};
    use nara_scene::SceneError;

    use super::{RenderLayers, register_render_data_schemas};

    #[derive(Component, Schema)]
    #[schema(id = "nara.RenderLayers", version = 1)]
    struct ConflictingLayers {
        mask: String,
    }

    #[test]
    fn render_settings_use_v1_schemas_in_the_builtin_catalog() {
        use nara_reflect::ComponentSchemaVersion;

        let schemas = super::builtin_render_data_schemas().unwrap();
        for schema in [
            super::HdrSettings::type_schema().unwrap(),
            super::SharpenSettings::type_schema().unwrap(),
            super::BloomSettings::type_schema().unwrap(),
            super::VignetteSettings::type_schema().unwrap(),
            super::ScreenFadeSettings::type_schema().unwrap(),
            super::FxaaSettings::type_schema().unwrap(),
            super::ColorGradingSettings::type_schema().unwrap(),
            super::AutoExposure3d::type_schema().unwrap(),
            super::TaaSettings::type_schema().unwrap(),
            super::SsrSettings::type_schema().unwrap(),
            super::DepthOfFieldSettings::type_schema().unwrap(),
            super::MotionBlurSettings::type_schema().unwrap(),
            super::OutlineSettings3d::type_schema().unwrap(),
        ] {
            assert_eq!(schema.version, ComponentSchemaVersion(1));
            assert!(schemas.contains(&schema));
        }
    }

    #[test]
    fn directional_light_is_builtin_and_registered_by_render_data_plugin() {
        let schema = super::DirectionalLight2d::type_schema().unwrap();
        assert!(
            super::builtin_render_data_schemas()
                .unwrap()
                .contains(&schema)
        );
        let mut app = App::new();
        app.add_plugins((ComponentRegistryPlugin, super::RenderDataPlugin))
            .unwrap();
        let registry = nara_reflect::component_registry(app.world()).unwrap();
        assert_eq!(
            registry.get(super::DirectionalLight2d::COMPONENT_ID),
            Some(&schema)
        );
    }

    #[test]
    fn reflection_only_registration_reuses_equal_schemas_and_rejects_conflicts() {
        let mut app = App::new();
        app.add_plugin(ComponentRegistryPlugin).unwrap();
        app.register_schema::<RenderLayers>().unwrap();
        register_render_data_schemas(&mut app).unwrap();

        let mut conflicting = App::new();
        conflicting.add_plugin(ComponentRegistryPlugin).unwrap();
        conflicting.register_schema::<ConflictingLayers>().unwrap();
        assert!(matches!(
            *register_render_data_schemas(&mut conflicting).unwrap_err(),
            SceneError::Registration(SchemaRegistrationError::Catalog(_))
        ));
    }
}
