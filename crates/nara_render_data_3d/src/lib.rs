//! Headless, GPU- and window-free 3D rendering and gameplay authoring components.
//!
//! It stays free of `wgpu`, `winit`, `nara_window`, `nara_render_core`, `nara_render_2d`,
//! `nara_render_3d`, `nara_ui`, and native audio/input device crates. GPU renderers and
//! headless tooling (`nara_project`, `nara_editor_core`, `nara_cook`) share exact Rust
//! component identities from this crate.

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

pub mod assembly;
mod asset_links;
pub mod atmosphere3d;
mod auto_exposure3d;
#[cfg(feature = "runtime")]
pub mod cascade_fit;
pub mod clusters;
mod components3d;
mod debug_view3d;
mod detail_layer;
mod effects3d;
pub use clusters::PackedClusterView;
pub use effects3d::*;
mod gi3d;
pub mod gpu_particles3d;
mod heightfield_sources;
mod hydrology3d;
pub mod impostor;
pub use impostor::*;
#[cfg(feature = "runtime")]
pub mod light_extraction;
mod lighting3d;
mod lightmap3d;
#[cfg(feature = "runtime")]
pub mod local_shadows;
pub mod lod_selection;
pub mod material_animation;
mod mesh3d;
pub mod meshlet;
pub mod model_bounds;
#[cfg(feature = "model-scene")]
pub mod model_scene;
pub mod morph_packing;
mod multi_mesh_3d;
mod occlusion_fade;
#[cfg(feature = "runtime")]
mod pbr_views;
mod post_process3d;
mod reflection_capture3d;
#[cfg(feature = "runtime")]
pub mod render_assets3d;
mod sanitize;
mod skinned_multi_mesh;
pub mod skinning;
pub mod software_occluder;
mod sprite3d_pick;
mod surface_accumulation;
#[cfg(feature = "runtime")]
pub mod surface_packing;
mod validation;
pub mod view_geometry;
pub use view_geometry::temporal_sampling_point;
pub mod visibility;
pub mod visibility_scene;
mod volumes3d;
mod volumetric_fog3d;
pub mod world3d;
mod world_ui;

pub use assembly::{
    MeshAssemblyPartSpec, MeshAssemblySpawnError, MeshAssemblyTrySpawnError, SpawnedAssemblyPart3d,
    SpawnedMeshAssembly3d, spawn_mesh_assembly, try_spawn_mesh_assembly,
};
pub use atmosphere3d::{
    AtmosphericSky3d, CloudIblLobe3d, CloudIblSummary3d, CloudWeatherMap3d, DayNightClock,
    DayNightCycle3d, DayNightSample, HeroCloudVolume3d,
};
pub use auto_exposure3d::AutoExposure3d;
pub use components3d::{
    EnvironmentSettings3d, GtaoSettings, LodGroup3d, LodLevel3d, LodSettings3d,
    MaterialInstanceData3d, NotDecalReceiver, NotShadowCaster, NotShadowReceiver,
    OccludedSilhouette3d, Outline3d, Pickable3d, ProceduralSky, ShadowLodPolicy, ShadowMobility3d,
};
pub use debug_view3d::RenderDebugView3d;
pub use detail_layer::{DetailLayer3d, SurfaceMapping3d};
pub use gi3d::{
    AmbientCubeGrid3d, DdgiCascade3d, DdgiVolume3d, GiDirtyRegion3d, GiDirtyRegionShape3d,
    GiEmissiveProxy3d, GiEmissiveProxyShape3d, SscsSettings, SsilSettings,
};
pub use gpu_particles3d::{
    GpuParticleAtlas3d, GpuParticleEmitter3d, GpuParticleMesh3d, GpuParticleRenderer3d,
    GpuParticleSpawnShape3d, GpuParticleWorldInteraction3d, VfxBlendMode,
};
pub use heightfield_sources::{
    FoliageField3dSource, FoliageSettings3d, FoliageSpeciesKind3d, FoliageSpeciesMix3d,
    FoliageSpeciesWeight3d, Terrain3dSource, TerrainLayer3d, TerrainMaterialSet3d,
    TerrainMaterialSplat3d, TerrainSettings3d, TerrainSplatTexel3d, WorldRectXz3d,
};
pub use hydrology3d::{
    HydrologyField3d, HydrologyShallowWater3d, HydrologyWaterBody3d, PreparedHydrologyWaterBody3d,
    River3d, RiverControlPoint3d, WaterPhase3d, WaterProximitySample, WaterSample3d,
    WaterSurfaceQuery, WorldBudgetCount3d, compose_water_sample, finite_water_bank_distance,
    freeze_potential, kp_velocity_from_momentum, river_channel_profile,
};
pub use lighting3d::{
    AreaLight3d, AreaLightRect3d, CameraLightingCut3d, CookieAtlasLayout, CookieAtlasLimits,
    CookieAtlasRegion, CookiePixels, LightCookie3d,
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
#[cfg(feature = "model-scene")]
pub use model_scene::{ModelCharacterRig3d, ModelSkeletalClips3d, ModelTypedClipHandle};
pub use multi_mesh_3d::{
    MultiMesh3d, MultiMesh3dBatch, MultiMesh3dInstance, MultiMesh3dInstances,
    MultiMesh3dInstancesError, MultiMeshLod3d,
};
pub use nara_render_settings::{
    AdmissionPolicy, OutlineSettings3d, RenderScalePolicy, ShadowBias3d, ShadowConfig3d,
    UpscalerPreference,
};
pub use nara_scene::render_assets::{Mesh3d, StandardMaterial};
pub use occlusion_fade::{
    CameraOcclusionFade3d, OcclusionFadeViewPolicy, TacticalCutawayReceiver3d,
    TacticalCutawaySettings3d, ViewOcclusionFades3d,
};
#[cfg(feature = "runtime")]
pub use pbr_views::*;
pub use post_process3d::{
    DepthOfFieldSettings, InkCreaseSettings3d, MotionBlurSettings, MotionVectors3d,
    PainterlySettings3d, SsrSettings, TaaSettings, TemporalJitter3d, TemporalUpscaler,
};
pub use reflection_capture3d::{
    ReflectionCapture3d, ReflectionCaptureError, ReflectionCaptureMode,
};
pub use skinned_multi_mesh::{
    MAX_SKINNED_MULTI_MESH_JOINTS, SkinnedMultiMesh3d, SkinnedMultiMeshError,
    SkinnedPaletteBuffer3d,
};
pub use software_occluder::{SoftwareDepthBuffer, SoftwareOccluder3d, SoftwareOccluderConfig};
pub use sprite3d_pick::{
    PresentedSpriteQuads, Sprite3dFilterMode, Sprite3dPickBatch, Sprite3dPickDepthMap,
    Sprite3dPickHit, Sprite3dPickQuad, Sprite3dPickSnapshot,
};
pub use surface_accumulation::{
    SurfaceAccumulation3d, SurfaceAccumulationOverrides3d, SurfaceAccumulationShelter3d,
    SurfaceAccumulationWarmSource3d,
};
#[cfg(feature = "runtime")]
pub use visibility::register_visibility_schemas;
pub use visibility::{
    InvalidPortal, PortalLink3d, PortalRoom3d, PortalRoomId, PortalScissorRect,
    PortalVisibilityCamera3d, PortalVisibilityConfig, PortalVisibilityGraph,
    PortalVisibilityResult, portal_visibility_3d_schemas,
};
pub use visibility_scene::{VisibilityScene3d, VisibilityScratch3d, VisibilityView3d};
pub use volumes3d::*;
pub use volumetric_fog3d::{
    AerialPerspectiveSettings3d, FogGridDimensions, FogNoiseChannel3d, FogNoiseSpace3d,
    FogVolume3d, FogVolumeBlend3d, FogVolumeNoise3d, FogVolumeShape3d, VolumetricFog3d,
};
pub use world_ui::{WorldUi3d, WorldUiBillboard, WorldUiResolution, WorldUiSource};
pub use world3d::biome_scatter::*;
pub use world3d::{
    BuoyancyModel3d, BuoyancyPontoon3d, BuoyancyProbe3d, HydrostaticHull3d, HydrostaticHullError,
    InteractorShape3d, OceanSpectrumConfig, VolumetricClouds3d, VolumetricGodrays3d, Water3d,
    WaterExclusion3d, WaterExclusionShape3d, WaterFloater3d, WaterSurfaceEvalOptions,
    WaterSurfaceEvaluator, WaterSurfaceSample, WaterWaveModel, WorldInteractor3d,
    WorldInteractorState3d, resolve_water_subdivisions,
};
pub use world3d::{
    CameraWaterlineEvaluator, HullProfile3d, PlanarReflectionGuard, ShallowWaterBoundary3d,
    ShallowWaterDomain3d, ShallowWaterInitialFill3d, ShallowWaterSource3d, SubmersionState3d,
    WaterLensSettings3d, WaterOptics3d, WaterWakeAnchor3d, WaterWakeField3d, Waterfall3d,
    WaterfallCrestPoint3d, WaterfallPlungeImpact3d, WaterfallSheetSample3d, WaterlineProbeView,
    WaterlineProfile3d,
};

pub mod prelude {
    #[cfg(feature = "model-scene")]
    pub use crate::model_scene::{ModelCharacterRig3d, ModelSkeletalClips3d, ModelTypedClipHandle};
    pub use crate::{
        AdmissionPolicy, CameraLightingCut3d, DetailLayer3d, InkCreaseSettings3d,
        OccludedSilhouette3d, PainterlySettings3d, Pickable3d, RenderDebugView3d,
        RenderScalePolicy, SurfaceMapping3d, TacticalCutawayReceiver3d, TacticalCutawaySettings3d,
        TemporalUpscaler, UpscalerPreference,
    };
    pub use nara_asset::AssetSlot;
    pub use nara_asset::model::{AuxVertexStream3d, MeshAuxVertex};
}

macro_rules! render_components_3d {
    ($visit:ident) => {
        $visit!(
            MultiMesh3d,
            AreaLight3d,
            LightCookie3d,
            ReflectionCapture3d,
            MaterialInstanceData3d,
            DetailLayer3d,
            NotShadowCaster,
            NotShadowReceiver,
            ShadowMobility3d,
            SkinnedMultiMesh3d,
            Pickable3d,
            RenderDebugView3d,
            LodGroup3d,
            LodSettings3d,
            CameraOcclusionFade3d,
            TacticalCutawaySettings3d,
            TacticalCutawayReceiver3d,
            Outline3d,
            OccludedSilhouette3d,
            ProceduralSky,
            GtaoSettings,
            SsilSettings,
            SscsSettings,
            DdgiVolume3d,
            GiDirtyRegion3d,
            GiEmissiveProxy3d,
            AmbientCubeGrid3d,
            OutlineSettings3d,
            MotionVectors3d,
            TemporalJitter3d,
            DepthOfFieldSettings,
            MotionBlurSettings,
            SsrSettings,
            TaaSettings,
            TemporalUpscaler,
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
            ParticleInteractions3d,
            GpuParticleTrail3d,
            Water3d,
            WaterExclusion3d,
            // Water-2A
            WaterLensSettings3d,
            River3d,
            VolumetricClouds3d,
            CloudWeatherMap3d,
            HeroCloudVolume3d,
            VolumetricGodrays3d,
            WorldInteractor3d,
            WaterFloater3d,
            BiomeScatter3d,
            Terrain3dSource,
            SurfaceAccumulation3d,
            SurfaceAccumulationOverrides3d,
            SurfaceAccumulationShelter3d,
            SurfaceAccumulationWarmSource3d,
            FoliageField3dSource,
            Lightmap3dSource,
            LightmapAtlas3d,
            IrradianceProbe3d,
            // Water-2B
            HullProfile3d,
            ShallowWaterDomain3d,
            ShallowWaterSource3d,
            WaterWakeField3d,
            Waterfall3d,
        )
    };
}

/// Optional 3D decal visibility schemas for tools. Pair with `register_render_visibility_3d_schemas`
/// on the runtime side. These extend the fixed built-in catalog only on request.
pub fn render_visibility_3d_schemas()
-> Result<Vec<nara_reflect::ComponentSchema>, nara_reflect::ComponentCodecError> {
    use nara_reflect::Schema as _;
    Ok(vec![NotDecalReceiver::type_schema()?])
}

/// Registers the components in [`render_visibility_3d_schemas`] for reflection and native scenes.
/// Returns a `MissingRegistry` registration error when neither registry is installed.
#[cfg(feature = "runtime")]
pub fn register_render_visibility_3d_schemas(
    app: &mut nara_app::App,
) -> Result<(), Box<nara_scene::SceneError>> {
    use nara_scene::register_builtin_scene_component;
    if !has_visibility_registry(app) {
        return Err(Box::new(nara_scene::SceneError::from(
            nara_reflect::SchemaRegistrationError::MissingRegistry,
        )));
    }
    register_builtin_scene_component::<NotDecalReceiver>(app)?;
    Ok(())
}

#[cfg(feature = "runtime")]
pub(crate) fn has_visibility_registry(app: &nara_app::App) -> bool {
    nara_reflect::component_registry(app.world()).is_some()
        || app.world().contains_resource::<nara_scene::SceneRegistry>()
}

#[cfg(feature = "runtime")]
pub const RENDER_VISIBILITY_3D_PLUGIN_ID: nara_app::PluginId =
    nara_app::PluginId::new("nara.render.visibility.3d");

/// Opts into 3D decal visibility schemas. Install reflection or scene loading before startup.
#[cfg(feature = "runtime")]
#[derive(Clone, Copy, Debug, Default)]
pub struct RenderVisibility3dPlugin;

#[cfg(feature = "runtime")]
impl nara_app::Plugin for RenderVisibility3dPlugin {
    fn declaration() -> &'static nara_app::PluginDeclaration {
        const DECLARATION: nara_app::PluginDeclaration = nara_app::PluginDeclaration::new(
            RENDER_VISIBILITY_3D_PLUGIN_ID,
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
impl RenderVisibility3dPlugin {
    fn register(app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        register_render_visibility_3d_schemas(app).map_err(|error| {
            nara_app::PluginError::SetupFailed {
                plugin: RENDER_VISIBILITY_3D_PLUGIN_ID,
                message: error.to_string(),
            }
        })
    }
}

/// Returns the 3D built-in schema catalog for rendering and authored gameplay data.
pub fn builtin_render_data_3d_schemas()
-> Result<Vec<nara_reflect::ComponentSchema>, nara_reflect::ComponentCodecError> {
    use nara_reflect::Schema as _;

    macro_rules! schemas {
        ($($component:ty,)*) => { Ok(vec![$(<$component>::type_schema()?),*]) };
    }
    render_components_3d!(schemas)
}

#[cfg(feature = "runtime")]
fn capture_resource<R: nara_ecs::Resource + Clone>(saved: R) -> nara_app::FixedCapturedResource {
    nara_app::FixedCapturedResource {
        preflight: None,
        restore: Box::new(move |world, phase| {
            if phase == nara_app::FixedRestorePhase::Write {
                world.insert_resource(saved.clone());
            }
            Ok(())
        }),
    }
}

/// Registers the 3D built-in schemas with reflection and native scene loading when installed.
#[cfg(feature = "runtime")]
pub fn register_render_data_3d_schemas(
    app: &mut nara_app::App,
) -> Result<(), Box<nara_scene::SceneError>> {
    use nara_scene::{components::SceneAssetLinks, register_builtin_scene_component};

    macro_rules! register {
        ($($component:ty,)*) => {{ $(register_builtin_scene_component::<$component>(app)?;)* }};
    }
    render_components_3d!(register);
    macro_rules! dependencies {
        ($($component:ty),+ $(,)?) => {$(
            nara_scene::register_scene_dependency_kinds(app, <$component>::visit_asset_links)
                .map_err(nara_scene::SceneError::from)?;
        )+};
    }
    dependencies!(
        DetailLayer3d,
        CloudWeatherMap3d,
        LightCookie3d,
        LodGroup3d,
        MultiMesh3d,
        BiomeScatter3d,
        Terrain3dSource,
        FoliageField3dSource,
        WorldUi3d,
        GpuParticleEmitter3d
    );
    asset_links::register_optional(app).map_err(nara_scene::SceneError::from)?;
    Ok(())
}

#[cfg(feature = "runtime")]
pub const RENDER_DATA_3D_PLUGIN_ID: nara_app::PluginId =
    nara_app::PluginId::new("nara.render.data.3d");

/// Registers the 3D built-in schemas with any installed reflection or scene registry.
#[cfg(feature = "runtime")]
#[derive(Clone, Copy, Debug, Default)]
pub struct RenderData3dPlugin;

#[cfg(feature = "runtime")]
impl nara_app::Plugin for RenderData3dPlugin {
    fn declaration() -> &'static nara_app::PluginDeclaration {
        const DECLARATION: nara_app::PluginDeclaration = nara_app::PluginDeclaration::new(
            RENDER_DATA_3D_PLUGIN_ID,
            nara_app::PluginCategory::Core,
        )
        .with_rollback_compatibility(nara_app::RollbackCompatibility::Deterministic);
        &DECLARATION
    }

    fn build(&self, app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        app.register_presentation_resource_checkpoint::<WaterPhase3d>()?
            .register_presentation_resource_checkpoint::<WorldInteractorState3d>()?;
        register_render_data_3d_schemas(app).map_err(|error| nara_app::PluginError::SetupFailed {
            plugin: RENDER_DATA_3D_PLUGIN_ID,
            message: error.to_string(),
        })
    }

    fn finish(&self, app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        register_render_data_3d_schemas(app).map_err(|error| nara_app::PluginError::SetupFailed {
            plugin: RENDER_DATA_3D_PLUGIN_ID,
            message: error.to_string(),
        })
    }
}

#[cfg(test)]
mod catalog_tests {
    #[test]
    fn builtin_schema_ids_are_complete_unique_and_disjoint_from_shared_2d() {
        let schemas_3d = super::builtin_render_data_3d_schemas().unwrap();
        let schemas_2d = nara_render_data::builtin_render_data_schemas().unwrap();
        let expected = [
            "nara.AmbientCubeGrid3d",
            "nara.AreaLight3d",
            "nara.AtmosphericSky3d",
            "nara.AutoExposure3d",
            "nara.BiomeScatter3d",
            "nara.CameraOcclusionFade3d",
            "nara.CloudWeatherMap3d",
            "nara.DayNightCycle3d",
            "nara.DdgiVolume3d",
            "nara.DepthOfFieldSettings",
            "nara.DetailLayer3d",
            "nara.EnvironmentSettings3d",
            "nara.FogVolume3d",
            "nara.FoliageField3dSource",
            "nara.GiDirtyRegion3d",
            "nara.GiEmissiveProxy3d",
            "nara.GpuParticleEmitter3d",
            "nara.GpuParticleTrail3d",
            "nara.GtaoSettings",
            "nara.HeroCloudVolume3d",
            "nara.HullProfile3d",
            "nara.InkCreaseSettings3d",
            "nara.IrradianceProbe3d",
            "nara.LightCookie3d",
            "nara.Lightmap3dSource",
            "nara.LightmapAtlas3d",
            "nara.LodGroup3d",
            "nara.LodSettings3d",
            "nara.MaterialInstanceData3d",
            "nara.MotionBlurSettings",
            "nara.MotionVectors3d",
            "nara.MultiMesh3d",
            "nara.NotShadowCaster",
            "nara.NotShadowReceiver",
            "nara.OccludedSilhouette3d",
            "nara.Outline3d",
            "nara.OutlineSettings3d",
            "nara.PainterlySettings3d",
            "nara.ParticleInteractions3d",
            "nara.Pickable3d",
            "nara.ProceduralSky",
            "nara.ReflectionCapture3d",
            "nara.RenderDebugView3d",
            "nara.River3d",
            "nara.ShadowMobility3d",
            "nara.ShallowWaterDomain3d",
            "nara.ShallowWaterSource3d",
            "nara.SkinnedMultiMesh3d",
            "nara.SscsSettings",
            "nara.SsilSettings",
            "nara.SsrSettings",
            "nara.SurfaceAccumulation3d",
            "nara.SurfaceAccumulationOverrides3d",
            "nara.SurfaceAccumulationShelter3d",
            "nara.SurfaceAccumulationWarmSource3d",
            "nara.TaaSettings",
            "nara.TacticalCutawayReceiver3d",
            "nara.TacticalCutawaySettings3d",
            "nara.TemporalJitter3d",
            "nara.TemporalUpscaler",
            "nara.Terrain3dSource",
            "nara.VolumetricClouds3d",
            "nara.VolumetricFog3d",
            "nara.VolumetricGodrays3d",
            "nara.Water3d",
            "nara.WaterExclusion3d",
            "nara.WaterFloater3d",
            "nara.WaterLensSettings3d",
            "nara.WaterWakeField3d",
            "nara.Waterfall3d",
            "nara.WorldInteractor3d",
            "nara.WorldUi3d",
        ];
        let mut actual: Vec<_> = schemas_3d.iter().map(|s| s.id().as_str()).collect();
        actual.sort_unstable();
        assert_eq!(actual, expected);
        let portals = super::portal_visibility_3d_schemas().unwrap();
        assert_eq!(
            portals.iter().map(|s| s.id().as_str()).collect::<Vec<_>>(),
            [
                "nara.PortalRoomId",
                "nara.PortalRoom3d",
                "nara.PortalLink3d"
            ]
        );
        assert_eq!(schemas_2d.len(), 47);
        for schema in &schemas_3d {
            assert!(
                !schemas_2d.iter().any(|other| other.id() == schema.id()),
                "duplicate schema across 2D and 3D catalogs: {}",
                schema.id()
            );
        }
        assert_eq!(super::render_visibility_3d_schemas().unwrap().len(), 1);
    }
}

#[cfg(all(test, feature = "runtime"))]
mod tests {
    use nara_app::App;
    use nara_ecs::Component;
    use nara_reflect::{ComponentRegistryPlugin, RegisterSchema, Schema, SchemaRegistrationError};
    use nara_scene::SceneError;

    use super::{GtaoSettings, register_render_data_3d_schemas};

    #[derive(Component, Schema)]
    #[schema(id = "nara.GtaoSettings", version = 1)]
    struct ConflictingGtao {
        enabled: String,
    }

    #[test]
    fn render_3d_settings_use_v1_schemas_in_the_builtin_catalog() {
        use nara_reflect::ComponentSchemaVersion;

        let schemas = super::builtin_render_data_3d_schemas().unwrap();
        for schema in [
            super::RenderDebugView3d::type_schema().unwrap(),
            super::AutoExposure3d::type_schema().unwrap(),
            super::TaaSettings::type_schema().unwrap(),
            super::TemporalUpscaler::type_schema().unwrap(),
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
    fn gtao_is_builtin_and_registered_by_render_data_3d_plugin() {
        let schema = GtaoSettings::type_schema().unwrap();
        assert!(
            super::builtin_render_data_3d_schemas()
                .unwrap()
                .contains(&schema)
        );
        let mut app = App::new();
        app.add_plugins((ComponentRegistryPlugin, super::RenderData3dPlugin))
            .unwrap();
        let registry = nara_reflect::component_registry(app.world()).unwrap();
        assert_eq!(registry.get(GtaoSettings::COMPONENT_ID), Some(&schema));
        assert_eq!(
            registry.get(super::TemporalUpscaler::COMPONENT_ID),
            Some(&super::TemporalUpscaler::type_schema().unwrap())
        );
    }

    #[test]
    fn reflection_only_3d_registration_reuses_equal_schemas_and_rejects_conflicts() {
        let mut app = App::new();
        app.add_plugin(ComponentRegistryPlugin).unwrap();
        app.register_schema::<GtaoSettings>().unwrap();
        register_render_data_3d_schemas(&mut app).unwrap();

        let mut conflicting = App::new();
        conflicting.add_plugin(ComponentRegistryPlugin).unwrap();
        conflicting.register_schema::<ConflictingGtao>().unwrap();
        assert!(matches!(
            *register_render_data_3d_schemas(&mut conflicting).unwrap_err(),
            SceneError::Registration(SchemaRegistrationError::Catalog(_))
        ));
    }
}
