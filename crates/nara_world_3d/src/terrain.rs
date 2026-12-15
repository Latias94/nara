use std::sync::Arc;

use nara_asset::{AssetProductRef, AssetSlot, image::ImageAsset};
use nara_core::Vec3;
use nara_ecs::Component;
use nara_render_data::{Terrain3dSource, TerrainLayer3d, TerrainMaterialSet3d, TerrainSettings3d};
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
        fn slope(
            position: f32,
            size: f32,
            count: usize,
            sample: impl Fn(f32) -> Option<f32>,
        ) -> Option<f64> {
            let step = size / (count - 1) as f32;
            let lo = (position - step).max(-size * 0.5);
            let hi = (position + step).min(size * 0.5);
            if hi == lo {
                return Some(0.0);
            }
            Some(
                (f64::from(sample(hi)?) - f64::from(sample(lo)?)) / (f64::from(hi) - f64::from(lo)),
            )
        }
        let height = self.sample_height(x, z)?;
        let size = self.heightfield.size();
        let dx = slope(x, size.x, self.heightfield.columns(), |sample_x| {
            self.sample_height(sample_x, z)
        })?;
        let dz = slope(z, size.y, self.heightfield.rows(), |sample_z| {
            self.sample_height(x, sample_z)
        })?;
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
