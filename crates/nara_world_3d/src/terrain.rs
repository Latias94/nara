use std::sync::Arc;

use nara_asset::AssetProductRef;
use nara_ecs::Component;
use nara_render_data::{Terrain3dSource, TerrainLayer3d, TerrainSettings3d};
use nara_scene::spatial::Transform3d;

use crate::Heightfield3dAsset;

#[cfg(feature = "render")]
mod feature;
#[cfg(feature = "render")]
mod textures;
#[cfg(feature = "render")]
pub(crate) use textures::install_images;

#[cfg(feature = "render")]
pub use feature::TerrainFeature3d;

pub(crate) fn layer_texture_refs(layer: &TerrainLayer3d) -> [Option<AssetProductRef>; 3] {
    [
        layer.base_color_texture,
        layer.normal_texture,
        layer.roughness_ao_texture,
    ]
}

/// A finite heightfield rendered with camera-centered, nested levels of detail.
#[derive(Clone, Debug, PartialEq, Component)]
#[require(Transform3d)]
pub struct Terrain3d {
    pub heightfield: Arc<Heightfield3dAsset>,
    pub settings: TerrainSettings3d,
}

impl Terrain3d {
    pub fn new(heightfield: impl Into<Arc<Heightfield3dAsset>>) -> Self {
        Self::from_source(heightfield.into(), &Terrain3dSource::default())
    }

    #[cfg(feature = "render")]
    pub(crate) fn splat_layers(&self) -> [TerrainLayer3d; 4] {
        std::array::from_fn(|index| self.settings.layers.get(index).copied().unwrap_or_default())
    }

    pub(crate) fn from_source(
        heightfield: Arc<Heightfield3dAsset>,
        source: &Terrain3dSource,
    ) -> Self {
        Self {
            heightfield,
            settings: source.settings.clone(),
        }
    }
}
