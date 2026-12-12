//! Cooked heightfields, camera-centered terrain, foliage, procedural trees, ocean water, and
//! atmospheric volumetrics for the 3D renderer.

mod authored;
#[cfg(feature = "physics")]
mod buoyancy;
mod clipmap;
mod clouds;
#[cfg(feature = "physics")]
mod collider;
mod foliage;
mod froxel_fog;
mod godrays;
mod gpu;
mod heightfield;
pub mod interactors;
mod terrain;
mod trees;
mod water;

pub use clouds::{VolumetricClouds3d, VolumetricCloudsFeature3d};
#[cfg(feature = "physics")]
pub use collider::TerrainCollider3d;
pub use foliage::{FoliageFeature3d, FoliageField3d};
pub use froxel_fog::{MAX_FOG_VOLUMES, VolumetricFogFeature3d};
pub use godrays::{VolumetricGodrays3d, VolumetricGodraysFeature3d};
pub use heightfield::{Heightfield3dAsset, Heightfield3dLoader, HeightfieldError};
pub use interactors::{
    GpuWorldInteractor3d, InteractorShape3d, MAX_WORLD_INTERACTORS, WorldInteractor3d,
    WorldInteractorState3d,
};
pub use nara_render_data::WaterFloater3d;
pub use nara_render_data::{
    DepthOfFieldSettings, FogGridDimensions, FogVolume3d, FogVolumeBlend3d, FogVolumeShape3d,
    MotionBlurSettings, SsrSettings, TaaSettings, VolumetricFog3d,
};
pub use nara_render_data::{FoliageField3dSource, Terrain3dSource};
pub use terrain::{Terrain3d, TerrainFeature3d, TerrainLayer3d};
pub use trees::{
    GeneratedTreeLods, PreparedTreeAssets, ProceduralTree3d, ProceduralTreeInstance3d,
    TreeGenerationError, TreeParams, TreePreset, TreeSpawnError, TreeSpawnOptions,
    spawn_procedural_tree,
};
pub use water::{
    OceanSpectrumConfig, Water3d, WaterFeature3d, WaterPlanarReflection, WaterPlanarReflections,
    WaterSurfaceSample, WaterWaveModel,
};

/// Terrain, foliage, water, and volumetric components for authoring 3D worlds.
pub mod prelude {
    pub use crate::{
        FogGridDimensions, FogVolume3d, FogVolumeBlend3d, FogVolumeShape3d, FoliageField3d,
        FoliageField3dSource, GeneratedTreeLods, Heightfield3dAsset, HeightfieldError,
        InteractorShape3d, OceanSpectrumConfig, PreparedTreeAssets, ProceduralTree3d,
        ProceduralTreeInstance3d, Terrain3d, Terrain3dSource, TerrainLayer3d, TreeGenerationError,
        TreeParams, TreePreset, TreeSpawnError, TreeSpawnOptions, VolumetricClouds3d,
        VolumetricFog3d, VolumetricGodrays3d, Water3d, WaterPlanarReflection,
        WaterPlanarReflections, WaterSurfaceSample, WaterWaveModel, World3dPlugin,
        WorldInteractor3d, WorldInteractorState3d, spawn_procedural_tree,
    };
    #[cfg(feature = "physics")]
    pub use crate::{TerrainCollider3d, WaterFloater3d};
}

use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::AssetAppExt;
use nara_render_3d::{Gpu3dPass, RENDER_3D_PLUGIN_ID, RenderFeature3dStage};
use nara_render_core::{ViewDimension, gpu::RenderPassRegistry};

pub const WORLD_3D_PLUGIN_ID: PluginId = PluginId::new("nara.world.3d");

/// Installs the 3D world features and registers their authored scene data.
#[derive(Clone, Copy, Debug, Default)]
pub struct World3dPlugin;

impl Plugin for World3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(WORLD_3D_PLUGIN_ID, PluginCategory::Render)
                .requires_plugins(&[RENDER_3D_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        let mut registry = app.world_mut()?.non_send_mut::<RenderPassRegistry>();
        let pass = registry
            .view_pass_mut::<Gpu3dPass>(ViewDimension::ThreeD)
            .ok_or_else(|| PluginError::SetupFailed {
                plugin: WORLD_3D_PLUGIN_ID,
                message: "World3dPlugin requires a registered Gpu3dPass".into(),
            })?;
        install_world_3d_features(pass);

        app.register_asset_loader(Heightfield3dLoader)?
            .init_resource::<WaterPlanarReflections>()?;
        #[cfg(feature = "physics")]
        {
            collider::install(app)?;
            buoyancy::install(app)?;
        }
        authored::install(app)?;
        interactors::install(app)?;
        Ok(())
    }
}

/// Registers the world features once on a stock pass, including for offscreen renderers.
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
pub(crate) mod shader;
