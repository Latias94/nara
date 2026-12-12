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
mod foliage;
#[cfg(feature = "render")]
mod froxel_fog;
#[cfg(feature = "render")]
mod godrays;
#[cfg(feature = "render")]
mod gpu;
#[cfg(feature = "render")]
mod heightfield;
pub mod interactors;
mod terrain;
mod trees;
#[cfg(feature = "render")]
mod water;

#[cfg(feature = "render")]
pub use clouds::VolumetricCloudsFeature3d;
#[cfg(feature = "physics")]
pub use collider::TerrainCollider3d;
#[cfg(feature = "render")]
pub use foliage::FoliageFeature3d;
pub use foliage::FoliageField3d;
#[cfg(feature = "render")]
pub use froxel_fog::{MAX_FOG_VOLUMES, VolumetricFogFeature3d};
#[cfg(feature = "render")]
pub use godrays::VolumetricGodraysFeature3d;
pub use interactors::{
    GpuWorldInteractor3d, InteractorShape3d, MAX_WORLD_INTERACTORS, WorldInteractor3d,
    WorldInteractorState3d,
};
pub use nara_asset::{Heightfield3dAsset, Heightfield3dLoader, HeightfieldError};
pub use nara_render_data::{
    DepthOfFieldSettings, FogGridDimensions, FogVolume3d, FogVolumeBlend3d, FogVolumeShape3d,
    FoliageField3dSource, MotionBlurSettings, OceanSpectrumConfig, SsrSettings, TaaSettings,
    Terrain3dSource, TerrainLayer3d, VolumetricClouds3d, VolumetricFog3d, VolumetricGodrays3d,
    Water3d, WaterFloater3d, WaterSurfaceSample, WaterWaveModel,
};
pub use terrain::Terrain3d;
#[cfg(feature = "render")]
pub use terrain::TerrainFeature3d;
pub use trees::{GeneratedTreeLods, ProceduralTree3d, TreeGenerationError, TreeParams, TreePreset};
#[cfg(feature = "render")]
pub use trees::{
    PreparedTreeAssets, ProceduralTreeInstance3d, TreeSpawnError, TreeSpawnOptions,
    spawn_procedural_tree,
};
#[cfg(feature = "render")]
pub use water::{WaterFeature3d, WaterPlanarReflection, WaterPlanarReflections};

/// Terrain, foliage, water, and volumetric components for authoring 3D worlds.
pub mod prelude {
    #[cfg(feature = "physics")]
    pub use crate::TerrainCollider3d;
    pub use crate::{
        FogGridDimensions, FogVolume3d, FogVolumeBlend3d, FogVolumeShape3d, FoliageField3d,
        FoliageField3dSource, GeneratedTreeLods, Heightfield3dAsset, Heightfield3dLoader,
        HeightfieldError, InteractorShape3d, OceanSpectrumConfig, ProceduralTree3d, Terrain3d,
        Terrain3dSource, TerrainLayer3d, TreeGenerationError, TreeParams, TreePreset,
        VolumetricClouds3d, VolumetricFog3d, VolumetricGodrays3d, Water3d, WaterFloater3d,
        WaterSurfaceSample, WaterWaveModel, World3dSimulationPlugin, WorldInteractor3d,
        WorldInteractorState3d,
    };
    #[cfg(feature = "render")]
    pub use crate::{
        PreparedTreeAssets, ProceduralTreeInstance3d, TreeSpawnError, TreeSpawnOptions,
        WaterPlanarReflection, WaterPlanarReflections, World3dPlugin, World3dRenderPlugin,
        spawn_procedural_tree,
    };
}

use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::{ASSET_PLUGIN_ID, AssetAppExt};
#[cfg(feature = "render")]
use nara_render_3d::{Gpu3dPass, RENDER_3D_PLUGIN_ID, RenderFeature3dStage};
#[cfg(feature = "render")]
use nara_render_core::{ViewDimension, gpu::RenderPassRegistry};

pub const WORLD_3D_SIMULATION_PLUGIN_ID: PluginId = PluginId::new("nara.world.3d.simulation");
#[cfg(feature = "render")]
pub const WORLD_3D_RENDER_PLUGIN_ID: PluginId = PluginId::new("nara.world.3d.render");
#[cfg(feature = "render")]
pub const WORLD_3D_PLUGIN_ID: PluginId = PluginId::new("nara.world.3d");

/// Installs authored world data, interactor sampling, and optional 3D physics systems.
#[derive(Clone, Copy, Debug, Default)]
pub struct World3dSimulationPlugin;

impl Plugin for World3dSimulationPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(WORLD_3D_SIMULATION_PLUGIN_ID, PluginCategory::Runtime)
                .requires_plugins(&[ASSET_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        #[cfg(feature = "render")]
        if app.has_plugin(WORLD_3D_PLUGIN_ID) {
            return Ok(());
        }
        install_simulation(app)
    }
}

fn install_simulation(app: &mut App) -> Result<(), PluginError> {
    app.register_asset_loader(Heightfield3dLoader)?;
    authored::install(app)?;
    interactors::install(app)?;
    #[cfg(feature = "physics")]
    {
        collider::install(app)?;
        buoyancy::install(app)?;
    }
    Ok(())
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
                .requires_plugins(&[RENDER_3D_PLUGIN_ID, WORLD_3D_SIMULATION_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        if app.has_plugin(WORLD_3D_PLUGIN_ID) {
            return Ok(());
        }
        install_render(app)
    }
}

/// Installs world simulation and drawing in a single plugin.
#[cfg(feature = "render")]
#[derive(Clone, Copy, Debug, Default)]
pub struct World3dPlugin;

#[cfg(feature = "render")]
impl Plugin for World3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(WORLD_3D_PLUGIN_ID, PluginCategory::Render)
                .requires_plugins(&[RENDER_3D_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        if !app.has_plugin(WORLD_3D_SIMULATION_PLUGIN_ID) {
            install_simulation(app)?;
        }
        if !app.has_plugin(WORLD_3D_RENDER_PLUGIN_ID) {
            install_render(app)?;
        }
        Ok(())
    }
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
        .view_pass_mut::<Gpu3dPass>(ViewDimension::ThreeD)
        .ok_or_else(missing_pass)?;
    install_world_3d_features(pass);
    app.init_resource::<WaterPlanarReflections>()?;
    Ok(())
}

/// Registers the world features once on a stock pass, including for offscreen renderers.
#[cfg(feature = "render")]
pub fn install_world_3d_features(pass: &mut Gpu3dPass) {
    let heightfield_buffers = heightfield::SharedHeightfieldBuffers::default();
    pass.register_feature(
        RenderFeature3dStage::AfterOpaque,
        TerrainFeature3d::with_heightfield_buffers(heightfield_buffers.clone()),
    );
    pass.register_feature(
        RenderFeature3dStage::AfterOpaque,
        FoliageFeature3d::with_heightfield_buffers(heightfield_buffers),
    );
    pass.register_feature(
        RenderFeature3dStage::BeforeTransparent,
        WaterFeature3d::default(),
    );
    pass.register_feature(
        RenderFeature3dStage::AfterTransparent,
        VolumetricCloudsFeature3d::default(),
    );
    pass.register_feature(
        RenderFeature3dStage::AfterTransparent,
        VolumetricGodraysFeature3d::default(),
    );
    pass.register_feature(
        RenderFeature3dStage::OpaqueComposite,
        VolumetricFogFeature3d::default(),
    );
}

#[doc(hidden)]
#[cfg(feature = "render")]
pub(crate) mod shader;
