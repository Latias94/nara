use std::sync::Arc;

use nara_asset::AssetProductRef;
use nara_ecs::Component;
use nara_render_data::{RenderLayers, Terrain3dSource, TerrainLayer3d};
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
#[derive(Clone, Debug, Component)]
#[require(Transform3d)]
pub struct Terrain3d {
    pub heightfield: Arc<Heightfield3dAsset>,
    pub layers: [TerrainLayer3d; 4],
    pub slope_layer: Option<u8>,
    /// Start of the cliff blend, measured as `1 - dot(normal, terrain_up)`.
    pub slope_start: f32,
    pub slope_end: f32,
    /// Clamped to 1 through 6. The center grid is the first level.
    pub lod_rings: u32,
    /// Quads per ring edge, rounded up to a multiple of four in 16 through 128.
    pub ring_grid_resolution: u32,
    /// Depth of each rim's vertical skirt in local units.
    pub skirt_depth: f32,
    pub render_layers: RenderLayers,
}

impl Terrain3d {
    pub fn new(heightfield: impl Into<Arc<Heightfield3dAsset>>) -> Self {
        Self::from_source(heightfield.into(), &Terrain3dSource::default())
    }

    pub(crate) fn from_source(
        heightfield: Arc<Heightfield3dAsset>,
        source: &Terrain3dSource,
    ) -> Self {
        Self {
            heightfield,
            layers: std::array::from_fn(|i| source.layers.get(i).copied().unwrap_or_default()),
            slope_layer: source.slope_layer,
            slope_start: source.slope_start,
            slope_end: source.slope_end,
            lod_rings: source.lod_rings,
            ring_grid_resolution: source.ring_grid_resolution,
            skirt_depth: source.skirt_depth,
            render_layers: source.render_layers,
        }
    }
}
