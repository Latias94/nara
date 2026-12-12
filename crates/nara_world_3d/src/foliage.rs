//! Grass fields anchored to terrain or a standalone heightfield.

use std::sync::Arc;

use nara_core::{Color, Vec2};
use nara_ecs::{Component, Entity};
use nara_render_data::FoliageField3dSource;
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
#[derive(Clone, Debug, Component)]
#[require(Transform3d)]
pub struct FoliageField3d {
    pub heightfield: Arc<Heightfield3dAsset>,
    /// A separate terrain entity. A visible, valid terrain also supplies the field's transform.
    pub terrain: Option<Entity>,
    /// Maximum visible blades per view, clamped to `1..=524_288`.
    pub max_blades: u32,
    pub view_distance: f32,
    pub lod_distance: f32,
    pub spacing: f32,
    pub blade_width: f32,
    pub blade_height_min: f32,
    pub blade_height_max: f32,
    /// Minimum world-space Y of a blade's root.
    pub min_elevation: f32,
    /// Minimum cosine between the sampled normal and world up.
    pub max_slope_cos: f32,
    /// Optional normalized heightfield weight channel in `0..=3`.
    pub splat_channel: Option<u8>,
    pub splat_threshold: f32,
    pub root_color: Color,
    pub tip_color: Color,
    pub dry_tip_color: Color,
    pub subsurface_color: Color,
    /// Use the global wind velocity field. Set to `false` to author a local breeze.
    pub use_world_wind: bool,
    /// Local breeze direction when `use_world_wind` is `false`.
    pub wind_direction: Vec2,
    /// Relative blade bend under either wind source. Zero disables wind displacement.
    pub wind_strength: f32,
    /// Local breeze angular speed and spatial frequency.
    pub wind_speed: f32,
    pub wind_gust_scale: f32,
    pub seed: u32,
    pub enabled: bool,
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

    pub(crate) fn from_source(
        heightfield: Arc<Heightfield3dAsset>,
        source: &FoliageField3dSource,
    ) -> Self {
        Self {
            heightfield,
            terrain: None,
            max_blades: source.max_blades,
            view_distance: source.view_distance,
            lod_distance: source.lod_distance,
            spacing: source.spacing,
            blade_width: source.blade_width,
            blade_height_min: source.blade_height_min,
            blade_height_max: source.blade_height_max,
            min_elevation: source.min_elevation,
            max_slope_cos: source.max_slope_cos,
            splat_channel: source.splat_channel,
            splat_threshold: source.splat_threshold,
            root_color: source.root_color,
            tip_color: source.tip_color,
            dry_tip_color: source.dry_tip_color,
            subsurface_color: source.subsurface_color,
            use_world_wind: source.use_world_wind,
            wind_direction: source.wind_direction,
            wind_strength: source.wind_strength,
            wind_speed: source.wind_speed,
            wind_gust_scale: source.wind_gust_scale,
            seed: source.seed,
            enabled: source.enabled,
        }
    }
}
impl PartialEq for FoliageField3d {
    fn eq(&self, other: &Self) -> bool {
        // Each immutable heightfield revision identifies its sample data.
        self.heightfield.generation() == other.heightfield.generation()
            && self.terrain == other.terrain
            && self.max_blades == other.max_blades
            && self.view_distance == other.view_distance
            && self.lod_distance == other.lod_distance
            && self.spacing == other.spacing
            && self.blade_width == other.blade_width
            && self.blade_height_min == other.blade_height_min
            && self.blade_height_max == other.blade_height_max
            && self.min_elevation == other.min_elevation
            && self.max_slope_cos == other.max_slope_cos
            && self.splat_channel == other.splat_channel
            && self.splat_threshold == other.splat_threshold
            && self.root_color == other.root_color
            && self.tip_color == other.tip_color
            && self.dry_tip_color == other.dry_tip_color
            && self.subsurface_color == other.subsurface_color
            && self.use_world_wind == other.use_world_wind
            && self.wind_direction == other.wind_direction
            && self.wind_strength == other.wind_strength
            && self.wind_speed == other.wind_speed
            && self.wind_gust_scale == other.wind_gust_scale
            && self.seed == other.seed
            && self.enabled == other.enabled
    }
}
