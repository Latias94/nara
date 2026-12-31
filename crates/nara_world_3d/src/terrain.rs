use std::sync::Arc;

use nara_asset::{AssetProductRef, AssetSlot, image::ImageAsset};
use nara_core::Vec3;
use nara_ecs::Component;
use nara_render_data_3d::{
    Terrain3dSource, TerrainLayer3d, TerrainMaterialSet3d, TerrainSettings3d,
};
use nara_scene::spatial::Transform;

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
    layer_texture_slots(layer).map(|slot| slot.and_then(AssetSlot::product_ref))
}

fn layer_texture_slots(layer: &TerrainLayer3d) -> [Option<&AssetSlot<ImageAsset>>; 3] {
    [
        layer.albedo_texture.as_ref(),
        layer.normal_texture.as_ref(),
        layer.ao_roughness_height_texture.as_ref(),
    ]
}

/// A finite heightfield rendered with camera-centered, nested levels of detail.
#[derive(Clone, Debug, PartialEq, Component)]
#[require(Transform)]
#[component(on_discard=crate::authored::release_target::<crate::Terrain3dSource,Terrain3d>)]
pub struct Terrain3d {
    pub heightfield: Arc<Heightfield3dAsset>,
    pub settings: TerrainSettings3d,
}

impl Terrain3d {
    pub fn new(heightfield: impl Into<Arc<Heightfield3dAsset>>) -> Self {
        Self::from_source(heightfield.into(), &Terrain3dSource::default())
    }

    #[cfg(feature = "render")]
    pub(crate) fn material_layers(&self) -> &[TerrainLayer3d] {
        &self.settings.layers[..self
            .settings
            .layers
            .len()
            .min(TerrainMaterialSet3d::MAX_LAYERS)]
    }

    #[must_use]
    pub fn with_material_set(mut self, set: TerrainMaterialSet3d) -> Self {
        self.settings = self.settings.with_material_set(set);
        self
    }

    /// Samples the exact source triangle in terrain-local coordinates.
    pub fn sample_height(&self, local_x: f32, local_z: f32) -> Option<f32> {
        self.heightfield.sample_height(local_x, local_z)
    }

    /// Upward unit normal from a one-cell finite difference on each local axis.
    /// At the footprint edges the difference becomes one-sided.
    #[must_use]
    pub fn sample_normal(&self, x: f32, z: f32) -> Option<Vec3> {
        self.sample_height_and_normal(x, z)
            .map(|(_, normal)| normal)
    }

    /// Returns the exact triangle height and a smoothed local normal at the same point.
    /// Non-finite coordinates and points outside the heightfield return `None`.
    #[must_use]
    pub fn sample_height_and_normal(&self, x: f32, z: f32) -> Option<(f32, Vec3)> {
        // Work in sample coordinates. A whole cell is representable even when a world-space
        // step underflows f32. Match the asset's diagonal and inclusive f32 footprint edges.
        fn grid(pos: f32, extent: f32, last: f64) -> f64 {
            ((f64::from(pos) / f64::from(extent) + 0.5) * last).clamp(0., last)
        }
        let field = &self.heightfield;
        let height = field.sample_height(x, z)?;
        let size = field.size();
        let cols = field.columns();
        let max_x = (cols - 1) as f64;
        let max_z = (field.rows() - 1) as f64;
        let x = grid(x, size.x, max_x);
        let z = grid(z, size.y, max_z);
        let sample = |x: f64, z: f64| {
            let col = (x as usize).min(cols - 2);
            let row = (z as usize).min(field.rows() - 2);
            let (u, v) = (x - col as f64, z - row as f64);
            let i = row * cols + col;
            let (indices, u, v) = if u + v <= 1. {
                ([i, i + 1, i + cols], u, v)
            } else {
                ([i + cols + 1, i + cols, i + 1], 1. - u, 1. - v)
            };
            let [base, east, south] = indices.map(|index| f64::from(field.heights()[index]));
            // Interpolate differences so even large, constant elevations stay exactly flat.
            (base + (east - base) * u + (south - base) * v) * f64::from(field.height_scale())
        };
        fn slope(pos: f64, last: f64, extent: f32, sample: impl Fn(f64) -> f64) -> Option<f64> {
            let lo = (pos - 1.).max(0.);
            let hi = (pos + 1.).min(last);
            let run = (hi - lo) * f64::from(extent) / last;
            (run > 0.).then(|| (sample(hi) - sample(lo)) / run)
        }
        let dx = slope(x, max_x, size.x, |sx| sample(sx, z))?;
        let dz = slope(z, max_z, size.y, |sz| sample(x, sz))?;
        let length = dx.hypot(dz).hypot(1.0);
        let normal = Vec3::new(
            (-dx / length) as f32,
            ((1.0 / length) as f32).max(f32::MIN_POSITIVE),
            (-dz / length) as f32,
        );
        Some((height, normal))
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
