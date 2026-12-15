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

const MAX_BLADES: u32 = 524_288;
// A diameter of 1022 whole cells leaves room for two partial cells on the GPU grid.
const GRID_RADIUS: f32 = 511.0;

fn finite(value: f32, fallback: f32) -> f32 {
    if value.is_finite() { value } else { fallback }
}

fn view_distance(settings: &FoliageSettings3d) -> f32 {
    finite(settings.view_distance, 85.0).clamp(0.1, 100_000.0)
}

fn effective_spacing(settings: &FoliageSettings3d, distance: f32) -> f32 {
    finite(settings.spacing, 0.30)
        .max(0.01)
        .max(view_distance(settings).max(distance) / GRID_RADIUS)
}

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

    /// Scales the High baseline once. At the grid limit, preserve at least High's density
    /// before extending Ultra's range. An explicit zero blade budget disables extraction.
    #[must_use]
    pub fn with_quality_tier(mut self, tier: RenderQualityTier) -> Self {
        let settings = &mut self.settings;
        let density = f64::from(tier.foliage_density_scale());
        let scale = |value, fallback| {
            (f64::from(finite(value, fallback)) * f64::from(tier.foliage_distance_scale()))
                .clamp(0., 100_000.) as f32
        };
        let high = effective_spacing(settings, 0.);
        let desired = (f64::from(high) / density.sqrt()).min(f64::from(f32::MAX)) as f32;
        settings.view_distance = scale(settings.view_distance, 85.).max(0.1);
        // Only limit the radius when the GPU would coarsen the High lattice. Rounding
        // the maximum radius to f32 can move it one representable step above the limit.
        if settings.view_distance / GRID_RADIUS > high {
            let limit = high * GRID_RADIUS;
            settings.view_distance = if limit / GRID_RADIUS > high {
                limit.next_down()
            } else {
                limit
            };
        }
        settings.spacing = desired.max(0.01).max(settings.view_distance / GRID_RADIUS);
        settings.lod_distance =
            scale(settings.lod_distance, 35.).min(settings.view_distance * 0.99);
        settings.shadow_distance = settings
            .shadow_distance
            .map(|d| scale(d, 24.).clamp(0.1, settings.view_distance));
        if settings.max_blades != 0 {
            settings.max_blades =
                ((f64::from(settings.max_blades) * density).round() as u32).clamp(1, MAX_BLADES);
        }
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
