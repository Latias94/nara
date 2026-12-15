//! Grass fields anchored to terrain or a standalone heightfield.

use std::sync::Arc;

use nara_ecs::{Component, Entity};
use nara_render_data::{FoliageField3dSource, FoliageSettings3d, RenderQualityTier};
use nara_scene::spatial::Transform3d;

use crate::Heightfield3dAsset;

#[cfg(feature = "render")]
mod feature;

#[cfg(feature = "render")]
pub use feature::FoliageFeature3d;

/// Grass covering a heightfield. Place this on the terrain entity or use its world transform.
/// Spacing and blade sizes are in world units. This component honors inherited visibility and
/// the entity's optional [`nara_render_data::RenderLayers`]. A linked or colocated [`crate::Terrain3d`]
/// supplies the rendered surface in views that draw it. This field still supplies the splat mask.
#[derive(Clone, Debug, PartialEq, Component)]
#[require(Transform3d)]
pub struct FoliageField3d {
    pub heightfield: Arc<Heightfield3dAsset>,
    /// A separate terrain entity. A visible, valid terrain also supplies the field's transform.
    pub terrain: Option<Entity>,
    pub settings: FoliageSettings3d,
}

impl FoliageField3d {
    pub fn new(heightfield: Arc<Heightfield3dAsset>) -> Self {
        Self::from_source(heightfield, &FoliageField3dSource::default())
    }

    #[must_use]
    pub const fn with_terrain(mut self, terrain: Entity) -> Self {
        self.terrain = Some(terrain);
        self
    }

    /// Scales the current High-quality baseline once. Blade density varies inversely with
    /// the square of spacing. An explicit zero blade budget stays zero.
    #[must_use]
    pub fn with_quality_tier(mut self, tier: RenderQualityTier) -> Self {
        let distance = tier.foliage_distance_scale();
        let density = tier.foliage_density_scale();
        self.settings.view_distance *= distance;
        self.settings.lod_distance *= distance;
        self.settings.shadow_distance = self.settings.shadow_distance.map(|d| d * distance);
        self.settings.spacing /= density.sqrt();
        self.settings.max_blades =
            (f64::from(self.settings.max_blades) * f64::from(density)).round() as u32;
        self
    }

    #[must_use]
    pub const fn with_settings(mut self, settings: FoliageSettings3d) -> Self {
        self.settings = settings;
        self
    }

    #[must_use]
    pub const fn with_max_blades(mut self, max_blades: u32) -> Self {
        self.settings.max_blades = max_blades;
        self
    }

    #[must_use]
    pub const fn with_spacing(mut self, spacing: f32) -> Self {
        self.settings.spacing = spacing;
        self
    }

    #[must_use]
    pub const fn with_view_distance(mut self, distance: f32) -> Self {
        self.settings.view_distance = distance;
        self
    }

    #[must_use]
    pub const fn with_lod_distance(mut self, distance: f32) -> Self {
        self.settings.lod_distance = distance;
        self
    }

    #[must_use]
    pub const fn with_cast_shadows(mut self, enabled: bool) -> Self {
        self.settings.cast_shadows = enabled;
        self
    }

    pub(crate) fn from_source(
        heightfield: Arc<Heightfield3dAsset>,
        source: &FoliageField3dSource,
    ) -> Self {
        Self {
            heightfield,
            terrain: None,
            settings: source.settings,
        }
    }
}
