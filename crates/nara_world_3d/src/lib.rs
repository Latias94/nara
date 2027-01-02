//! 3D world simulation and optional terrain, foliage, water, and atmosphere rendering.

mod authored;
#[cfg(feature = "physics")]
mod buoyancy;
#[cfg(feature = "render")]
mod clipmap;
#[cfg(feature = "render")]
mod clouds;
#[cfg(feature = "physics")]
mod collider;
mod coordinates;
mod foliage;
#[cfg(feature = "render")]
mod froxel_fog;
#[cfg(feature = "render")]
mod godrays;
#[cfg(feature = "render")]
mod gpu;
#[cfg(feature = "render")]
mod heightfield;
mod hydrology;
pub mod interactors;
pub mod modular_kit;
mod sanitize;
pub mod streaming;
pub use streaming::{
    StreamedTerrain3d, WorldStreamingCatalog, WorldStreamingDiagnostics, WorldStreamingRuntime,
    WorldStreamingRuntimePlugin,
};
#[cfg(feature = "render")]
mod surface_accumulation;
mod terrain;
pub mod terrain_brush;
pub use terrain_brush::{TerrainSplineCorridor, bake_spline_corridor_into_heightfield};
mod trees;

#[cfg(feature = "render")]
mod water;
// Water-2A
#[cfg(feature = "render")]
pub mod caustics;
#[path = "water/presets.rs"]
mod water_presets;
// Water-2B
pub mod shallow_water;
#[cfg(feature = "render")]
mod waterfall;

#[cfg(feature = "render")]
pub use caustics::{
    CAUSTIC_SLICE_DEPTHS, CAUSTIC_TILE_SIZE_M, CausticsBindingStats, WaterCausticsFeature3d,
    exact_bilinear_weights,
};
#[cfg(feature = "render")]
pub use clouds::VolumetricCloudsFeature3d;
#[cfg(feature = "physics")]
pub use collider::TerrainCollider3d;
#[cfg(feature = "render")]
pub use foliage::FoliageFeature3d;
pub use foliage::FoliageField3d;
#[cfg(feature = "render")]
pub use froxel_fog::{FroxelBindingStats, MAX_FOG_VOLUMES, VolumetricFogFeature3d};
#[cfg(feature = "render")]
pub use godrays::VolumetricGodraysFeature3d;
#[cfg(feature = "render")]
pub use gpu::retention::GpuRetentionPolicy;
#[cfg(feature = "render")]
pub use hydrology::HydrologyFeature3d;
pub use hydrology::MAX_WATER_EXCLUSIONS;
pub use interactors::{
    GpuWorldInteractor3d, InteractorShape3d, MAX_WORLD_INTERACTORS, WorldInteractor3d,
    WorldInteractorState3d,
};
pub use nara_asset::{Heightfield3dAsset, Heightfield3dLoader, HeightfieldError};
pub use nara_render_data_3d::{
    AerialPerspectiveSettings3d, BiomePlacement3d, BiomeScatter3d, BiomeSpeciesRule3d,
    BiomeTerrainSample3d, BuoyancyModel3d, BuoyancyPontoon3d, BuoyancyProbe3d,
    DepthOfFieldSettings, FogGridDimensions, FogNoiseChannel3d, FogNoiseSpace3d, FogVolume3d,
    FogVolumeBlend3d, FogVolumeNoise3d, FogVolumeShape3d, FoliageField3dSource, FoliageSettings3d,
    FoliageSpeciesKind3d, FoliageSpeciesMix3d, FoliageSpeciesWeight3d, HydrostaticHull3d,
    HydrostaticHullError, ImpostorBakeError, MotionBlurSettings, OceanSpectrumConfig,
    OctahedralImpostorAtlas, OctahedralImpostorBakeConfig, OctahedralImpostorFrameMode,
    OctahedralImpostorManifest, ScalarRange3d, SpeciesWind3d, SplatRule3d, SsrSettings,
    TaaSettings, Terrain3dSource, TerrainLayer3d, TerrainSettings3d, VolumetricClouds3d,
    VolumetricFog3d, VolumetricGodrays3d, Water3d, WaterExclusion3d, WaterExclusionShape3d,
    WaterFloater3d, WaterSurfaceEvalOptions, WaterSurfaceSample, WaterWaveModel, WorldRectXz3d,
};
pub use nara_render_data_3d::{
    CameraLightingCut3d, CloudIblLobe3d, CloudIblSummary3d, CloudWeatherMap3d, HeroCloudVolume3d,
};
pub use nara_render_data_3d::{
    HydrologyField3d, HydrologyShallowWater3d, River3d, RiverControlPoint3d, SurfaceAccumulation3d,
    SurfaceAccumulationOverrides3d, SurfaceAccumulationShelter3d, SurfaceAccumulationWarmSource3d,
    TerrainMaterialSet3d, TerrainMaterialSplat3d, TerrainSplatTexel3d, WaterPhase3d, WaterSample3d,
    WaterSurfaceQuery, WorldBudgetCount3d, compose_water_sample,
};
// Water-2B
pub use nara_render_data_3d::{
    HullProfile3d, ShallowWaterBoundary3d, ShallowWaterDomain3d, ShallowWaterInitialFill3d,
    ShallowWaterSource3d, WaterWakeAnchor3d, WaterWakeField3d, Waterfall3d, WaterfallCrestPoint3d,
    WaterfallPlungeImpact3d, WaterfallSheetSample3d,
};
#[cfg(feature = "render")]
pub use shallow_water::ShallowWaterFeature3d;
#[cfg(feature = "render")]
pub use surface_accumulation::SurfaceAccumulationFeature3d;
pub use terrain::Terrain3d;
#[cfg(feature = "render")]
pub use terrain::TerrainFeature3d;
pub use trees::{
    BranchSkeleton, CanopyCluster, GeneratedTreeLods, PART_BARK, PART_BLOSSOM, PART_LEAF,
    PhenologyCurve, PhenologyState3d, ProceduralTree3d, TreeBranch, TreeGenerationError,
    TreeParams, TreeSpecies3d,
};
#[cfg(feature = "render")]
pub use trees::{
    PreparedTreeAssets, ProceduralTreeInstance3d, TreeSpawnError, TreeSpawnOptions,
    spawn_procedural_tree,
};
#[cfg(feature = "render")]
pub use water::{
    AlwaysRenderPlanarReflection, PlanarReflectionEnvironmentOverrides, PlanarReflectionError,
    PlanarReflectionGuard, PlanarReflectionRefreshPolicy, PlanarReflectionView3d, WaterFeature3d,
    WaterPlanarReflection, WaterPlanarReflectionRig3d, WaterPlanarReflections, WaterPreset3d,
    WaterSurfaceError, WaterSurfaceHook, WaterSurfaceHookError, WaterSurfaceParams3d,
    WaterSurfaceSampler3d, plan_planar_reflection_view,
};
#[cfg(not(feature = "render"))]
pub use water_presets::{WaterPreset3d, WaterSurfaceSampler3d};
#[cfg(feature = "render")]
pub use waterfall::WaterfallFeature3d;

/// Terrain, foliage, water, and volumetric components for authoring 3D worlds.
pub mod prelude {
    #[cfg(feature = "physics")]
    pub use crate::TerrainCollider3d;
    pub use crate::streaming::{
        StreamedTerrain3d, WorldStreamingCatalog, WorldStreamingDiagnostics, WorldStreamingRuntime,
        WorldStreamingRuntimePlugin,
    };
    pub use crate::{
        AerialPerspectiveSettings3d, BiomePlacement3d, BiomeScatter3d, BiomeSpeciesRule3d,
        BiomeTerrainSample3d, BranchSkeleton, BuoyancyModel3d, BuoyancyPontoon3d, BuoyancyProbe3d,
        CanopyCluster, FogGridDimensions, FogNoiseChannel3d, FogNoiseSpace3d, FogVolume3d,
        FogVolumeBlend3d, FogVolumeNoise3d, FogVolumeShape3d, FoliageField3d, FoliageField3dSource,
        FoliageSettings3d, FoliageSpeciesKind3d, FoliageSpeciesMix3d, FoliageSpeciesWeight3d,
        GeneratedTreeLods, Heightfield3dAsset, Heightfield3dLoader, HeightfieldError,
        HydrologyField3d, HydrostaticHull3d, HydrostaticHullError, ImpostorBakeError,
        InteractorShape3d, OceanSpectrumConfig, OctahedralImpostorAtlas,
        OctahedralImpostorBakeConfig, OctahedralImpostorFrameMode, OctahedralImpostorManifest,
        PART_BARK, PART_BLOSSOM, PART_LEAF, PhenologyCurve, PhenologyState3d, ProceduralTree3d,
        River3d, RiverControlPoint3d, ScalarRange3d, SpeciesWind3d, SplatRule3d,
        SurfaceAccumulation3d, SurfaceAccumulationOverrides3d, SurfaceAccumulationShelter3d,
        SurfaceAccumulationWarmSource3d, Terrain3d, Terrain3dSource, TerrainLayer3d,
        TerrainMaterialSet3d, TerrainMaterialSplat3d, TerrainSettings3d, TerrainSplatTexel3d,
        TreeBranch, TreeGenerationError, TreeParams, TreeSpecies3d, VolumetricClouds3d,
        VolumetricFog3d, VolumetricGodrays3d, Water3d, WaterExclusion3d, WaterExclusionShape3d,
        WaterFloater3d, WaterPhase3d, WaterPreset3d, WaterSample3d, WaterSurfaceEvalOptions,
        WaterSurfaceQuery, WaterSurfaceSample, WaterSurfaceSampler3d, WaterWaveModel,
        World3dSimulationPlugin, WorldInteractor3d, WorldInteractorState3d, WorldRectXz3d,
        compose_water_sample,
    };
    #[cfg(feature = "render")]
    pub use crate::{
        AlwaysRenderPlanarReflection, PlanarReflectionEnvironmentOverrides, PlanarReflectionError,
        PlanarReflectionGuard, PlanarReflectionRefreshPolicy, PlanarReflectionView3d,
        PreparedTreeAssets, ProceduralTreeInstance3d, TreeSpawnError, TreeSpawnOptions,
        WaterPlanarReflection, WaterPlanarReflectionRig3d, WaterPlanarReflections,
        WaterSurfaceError, WaterSurfaceHook, WaterSurfaceHookError, WaterSurfaceParams3d,
        World3dPlugin, World3dRenderPlugin, plan_planar_reflection_view, spawn_procedural_tree,
    };
    pub use crate::{
        CameraLightingCut3d, CloudIblLobe3d, CloudIblSummary3d, CloudWeatherMap3d,
        HeroCloudVolume3d,
    };
    // Water-2B
    pub use crate::{
        HullProfile3d, ShallowWaterBoundary3d, ShallowWaterDomain3d, ShallowWaterInitialFill3d,
        ShallowWaterSource3d, WaterWakeAnchor3d, WaterWakeField3d, Waterfall3d,
        WaterfallCrestPoint3d, WaterfallPlungeImpact3d, WaterfallSheetSample3d,
    };
    #[cfg(feature = "render")]
    pub use crate::{ShallowWaterFeature3d, WaterfallFeature3d};
}

use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
#[cfg(feature = "render")]
use nara_app::{PluginGroup, PluginGroupBuilder};
use nara_asset::{ASSET_PLUGIN_ID, AssetAppExt};
#[cfg(feature = "render")]
use nara_render_3d::{Gpu3dPass, RENDER_3D_CORE_PLUGIN_ID};
/// View texture produced by the cloud feature for directional-light transmittance.
#[cfg(feature = "render")]
pub const CLOUD_LIGHT_MASK: nara_render_core::gpu::GraphResourceKey =
    nara_render_core::gpu::GraphResourceKey::new("nara.world_3d", "cloud_sun_mask");

#[cfg(feature = "render")]
use nara_render_core::gpu::RenderPassRegistry;
use nara_scene::spatial::SPATIAL_PLUGIN_ID;

pub const WORLD_3D_SIMULATION_PLUGIN_ID: PluginId = PluginId::new("nara.world.3d.simulation");
#[cfg(feature = "render")]
pub const WORLD_3D_RENDER_PLUGIN_ID: PluginId = PluginId::new("nara.world.3d.render");

/// Installs authored world data, interactor sampling, and optional 3D physics systems.
#[derive(Clone, Copy, Debug, Default)]
pub struct World3dSimulationPlugin;

impl Plugin for World3dSimulationPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(WORLD_3D_SIMULATION_PLUGIN_ID, PluginCategory::Runtime)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable)
                .requires_plugins(&[ASSET_PLUGIN_ID, SPATIAL_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        nara_render_data_3d::register_render_data_3d_schemas(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: WORLD_3D_SIMULATION_PLUGIN_ID,
                message: error.to_string(),
            }
        })?;
        app.register_asset_loader(Heightfield3dLoader)?;
        authored::install(app)?;
        interactors::install(app)?;
        hydrology::install(app)?;
        app.register_plugin_resource_checkpoint::<shallow_water::ShallowWaterCpuRegistry>(
            WORLD_3D_SIMULATION_PLUGIN_ID,
        )?;
        #[cfg(feature = "physics")]
        {
            collider::install(app)?;
            buoyancy::install(app)?;
        }
        Ok(())
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        nara_render_data_3d::register_render_data_3d_schemas(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: WORLD_3D_SIMULATION_PLUGIN_ID,
                message: error.to_string(),
            }
        })
    }
}

/// Adds world drawing features to the stock 3D render pass.
#[cfg(feature = "render")]
#[derive(Clone, Copy, Debug, Default)]
pub struct World3dRenderPlugin;

#[cfg(feature = "render")]
impl Plugin for World3dRenderPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(WORLD_3D_RENDER_PLUGIN_ID, PluginCategory::Render)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
                .requires_plugins(&[RENDER_3D_CORE_PLUGIN_ID, WORLD_3D_SIMULATION_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        install_render(app)?;
        terrain::install_images(app)
    }
}

/// Installs world simulation and drawing as independently configurable plugins.
#[cfg(feature = "render")]
#[derive(Clone, Copy, Debug, Default)]
pub struct World3dPlugin;

#[cfg(feature = "render")]
impl PluginGroup for World3dPlugin {
    fn build(self) -> PluginGroupBuilder {
        PluginGroupBuilder::new()
            .add_default::<World3dSimulationPlugin>()
            .add_default::<World3dRenderPlugin>()
    }
}

// Resident height samples and topology shared by terrain and foliage extraction.
#[cfg(feature = "render")]
#[derive(Default)]
struct TerrainTileGeometry {
    anchor: [f64; 3],
    revision: u64,
    steps: [f32; 4],
    half_grids: [f32; 4],
    padded: Option<std::sync::Arc<[f32]>>,
    // Rectangle word offset and count, hole bitset word offset, reserved.
    coverage: [u32; 4],
    has_apron: bool,
    pose: Option<([f64; 3], [f32; 3])>,
}

#[cfg(feature = "render")]
fn install_render(app: &mut App) -> Result<(), PluginError> {
    let missing_pass = || PluginError::SetupFailed {
        plugin: WORLD_3D_RENDER_PLUGIN_ID,
        message: "world rendering requires a registered Gpu3dPass".into(),
    };
    let mut registry = app
        .world_mut()?
        .get_non_send_mut::<RenderPassRegistry>()
        .ok_or_else(missing_pass)?;
    let pass = registry
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .ok_or_else(missing_pass)?;
    install_world_3d_features(pass);
    app.init_resource::<WaterPlanarReflections>()?;
    water::install_planar_reflection_extraction(app)?;
    Ok(())
}

/// Registers the world features once on a stock pass, including for offscreen renderers.
#[cfg(feature = "render")]
pub fn install_world_3d_features(pass: &mut Gpu3dPass) {
    let heightfield_buffers = heightfield::SharedHeightfieldBuffers::default();
    // Water-2B (P0-3): Register HydrologyFeature3d BEFORE SurfaceAccumulationFeature3d with shared
    // PublishedHydrologyScopes so shoreline wetness consumes the exact scoped HYDROLOGY field.
    let published_hydrology = hydrology::PublishedHydrologyScopes::default();
    pass.register_feature(HydrologyFeature3d::with_published_scopes(
        published_hydrology.clone(),
    ));
    SurfaceAccumulationFeature3d::with_shared_fields(
        heightfield_buffers.clone(),
        published_hydrology,
    )
    .register(pass);
    pass.register_feature(TerrainFeature3d::with_heightfield_buffers(
        heightfield_buffers.clone(),
    ));
    FoliageFeature3d::with_heightfield_buffers(heightfield_buffers).register(pass);
    pass.register_feature(WaterFeature3d::default());
    // Water-2B & Water-2A
    pass.register_feature(ShallowWaterFeature3d::default());
    pass.register_feature(WaterfallFeature3d::default());
    pass.register_feature(WaterCausticsFeature3d::default());
    let noise = gpu::volume_noise::WorldVolumeNoise::default();
    pass.register_feature(VolumetricCloudsFeature3d::with_noise(noise.clone()));
    pass.register_feature(VolumetricGodraysFeature3d::default());
    pass.register_feature(VolumetricFogFeature3d::with_noise(noise));
}

#[doc(hidden)]
#[cfg(feature = "render")]
pub(crate) mod shader;
