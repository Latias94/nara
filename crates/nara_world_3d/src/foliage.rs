//! Grass fields anchored to terrain or a standalone heightfield.

use std::sync::Arc;

#[cfg(test)]
use nara_core::Vec3;
use nara_ecs::{Component, Entity};
use nara_render_data::RenderQualityTier;
#[cfg(any(feature = "render", test))]
use nara_render_data_3d::FoliageSpeciesKind3d;
use nara_render_data_3d::{FoliageField3dSource, FoliageSettings3d};
use nara_scene::spatial::Transform;

use crate::Heightfield3dAsset;

#[cfg(feature = "render")]
mod feature;

#[cfg(feature = "render")]
pub use feature::FoliageFeature3d;

// WGSL Blade packs three 16-byte vectors (position+height, facing+width+lean,
// packed_normal+packed_ground_species+packed_variation+clump_bend_xy).
// One GroupCount holds two 64-bit masks and two offsets. cs_scan stripes all groups
// across its lanes in a loop.
const BLADE_SIZE: u64 = 48;
const GROUP_SCAN_SIZE: u64 = 24;
const CULL_LANES: u32 = 64;
#[cfg(any(feature = "render", test))]
pub(crate) const CLUMP_MAX_HEIGHT_GAIN: f32 = 1.24 * 1.28 - 1.0;
#[cfg(any(feature = "render", test))]
pub(crate) const CLUMP_MAX_HEIGHT_MUL: f32 = 1.55;
#[cfg(any(feature = "render", test))]
pub(crate) const CLUMP_LEAN_MAX: f32 = 0.65;

/// Effective macro-clump strength after applying the `clump_scale > 0` activation gate.
#[cfg(any(feature = "render", test))]
pub(crate) fn effective_clump_strength(clump_scale: f32, clump_strength: f32) -> f32 {
    if clump_scale > 0.0 {
        clump_strength
    } else {
        0.0
    }
}

/// Exact upper bound on `evaluate_clump().height_mul` matching `foliage_cull.wesl`.
#[cfg(any(feature = "render", test))]
pub(crate) fn clump_max_height_mul(effective_strength: f32) -> f32 {
    if effective_strength > 0.0 {
        (1.0 + CLUMP_MAX_HEIGHT_GAIN * effective_strength).min(CLUMP_MAX_HEIGHT_MUL)
    } else {
        1.0
    }
}

/// Conservative upper bound on `length(evaluate_clump().bend_xz)` matching `foliage_cull.wesl`.
#[cfg(any(feature = "render", test))]
pub(crate) fn clump_max_lean(effective_strength: f32, coherence: f32) -> f32 {
    if effective_strength > 0.0 {
        (0.55 * effective_strength * coherence).min(CLUMP_LEAN_MAX)
    } else {
        0.0
    }
}

/// Octahedral 2x16-snorm normal encoding matching `pack_octahedral_normal` in `foliage.wesl`.
#[cfg(test)]
pub(crate) fn pack_octahedral_normal(n: Vec3) -> u32 {
    let inv_l1 = 1.0 / (n.x.abs() + n.y.abs() + n.z.abs()).max(1.0e-8);
    let mut px = n.x * inv_l1;
    let mut pz = n.z * inv_l1;
    if n.y < 0.0 {
        let sx = if px >= 0.0 { 1.0 } else { -1.0 };
        let sz = if pz >= 0.0 { 1.0 } else { -1.0 };
        let nx = (1.0 - pz.abs()) * sx;
        let nz = (1.0 - px.abs()) * sz;
        px = nx;
        pz = nz;
    }
    let qx = (px.clamp(-1.0, 1.0) * 32767.0).round() as i16 as u16;
    let qz = (pz.clamp(-1.0, 1.0) * 32767.0).round() as i16 as u16;
    u32::from(qx) | (u32::from(qz) << 16)
}

/// Octahedral 2x16-snorm normal decoding matching `unpack_octahedral_normal` in `foliage.wesl`.
#[cfg(test)]
pub(crate) fn unpack_octahedral_normal(packed: u32) -> Vec3 {
    let qx = (packed & 0xffff) as u16 as i16;
    let qz = ((packed >> 16) & 0xffff) as u16 as i16;
    let px = (f32::from(qx) / 32767.0).clamp(-1.0, 1.0);
    let pz = (f32::from(qz) / 32767.0).clamp(-1.0, 1.0);
    let mut nx = px;
    let ny = 1.0 - px.abs() - pz.abs();
    let mut nz = pz;
    if ny < 0.0 {
        let sx = if nx >= 0.0 { 1.0 } else { -1.0 };
        let sz = if nz >= 0.0 { 1.0 } else { -1.0 };
        let fx = (1.0 - nz.abs()) * sx;
        let fz = (1.0 - nx.abs()) * sz;
        nx = fx;
        nz = fz;
    }
    Vec3::new(nx, ny, nz).normalize()
}

/// Conservative species + macro-clump envelope multipliers shared by CPU and GPU culling.
#[cfg(any(feature = "render", test))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FoliageEnvelope {
    pub(crate) max_height_mul: f32,
    pub(crate) max_width_mul: f32,
    pub(crate) max_bend_mul: f32,
    pub(crate) max_clump_lean: f32,
    pub(crate) has_non_grass_species: bool,
}

#[cfg(feature = "render")]
pub(crate) fn species_kind_discriminant(kind: FoliageSpeciesKind3d) -> u32 {
    match kind {
        FoliageSpeciesKind3d::Grass => 0,
        FoliageSpeciesKind3d::Wildflower => 1,
        FoliageSpeciesKind3d::Clover => 2,
        FoliageSpeciesKind3d::Fern => 3,
        FoliageSpeciesKind3d::Reed => 4,
    }
}

#[cfg(any(feature = "render", test))]
pub(crate) fn species_width_reach_factor(kind: FoliageSpeciesKind3d, pixel_card: bool) -> f32 {
    if pixel_card {
        return 1.8;
    }
    match kind {
        FoliageSpeciesKind3d::Grass => 1.0,
        FoliageSpeciesKind3d::Wildflower => 2.3,
        FoliageSpeciesKind3d::Clover => 2.3,
        FoliageSpeciesKind3d::Fern => 2.5,
        FoliageSpeciesKind3d::Reed => 1.7,
    }
}

#[cfg(any(feature = "render", test))]
pub(crate) fn species_bend_factor(kind: FoliageSpeciesKind3d, pixel_card: bool) -> f32 {
    if pixel_card {
        return 1.0;
    }
    match kind {
        FoliageSpeciesKind3d::Clover => 1.25,
        FoliageSpeciesKind3d::Fern => 1.35,
        _ => 1.0,
    }
}

#[cfg(any(feature = "render", test))]
pub(crate) fn foliage_envelope(settings: &FoliageSettings3d) -> FoliageEnvelope {
    let clump_scale = finite(settings.clump_scale, 0.0).max(0.0);
    let clump_strength = effective_clump_strength(
        clump_scale,
        finite(settings.clump_strength, 0.0).clamp(0.0, 1.0),
    );
    let clump_coherence = finite(settings.clump_lean_coherence, 0.55).clamp(0.0, 1.0);
    let clump_height_mul = clump_max_height_mul(clump_strength);
    let max_clump_lean = clump_max_lean(clump_strength, clump_coherence);

    let mut any_active = false;
    let mut max_species_height = 0.0_f32;
    let mut max_species_width = 0.0_f32;
    let mut max_bend_mul = 1.0_f32;
    let mut has_non_grass_species = false;
    for slot in settings.species_mix.as_array() {
        let weight = finite(slot.weight, 0.0).max(0.0);
        if weight <= 0.0 {
            continue;
        }
        any_active = true;
        let h_scale = finite(slot.height_scale, 1.0).clamp(0.1, 4.0);
        let w_scale = finite(slot.width_scale, 1.0).clamp(0.1, 4.0);
        max_species_height = max_species_height.max(h_scale);
        let width_reach = w_scale * species_width_reach_factor(slot.kind, settings.pixel_card_mode);
        max_species_width = max_species_width.max(width_reach);
        max_bend_mul = max_bend_mul.max(species_bend_factor(slot.kind, settings.pixel_card_mode));
        if slot.kind != FoliageSpeciesKind3d::Grass {
            has_non_grass_species = true;
        }
    }
    if !any_active {
        max_species_height = 1.0;
        max_species_width = if settings.pixel_card_mode { 1.8 } else { 1.0 };
    }
    FoliageEnvelope {
        max_height_mul: max_species_height * clump_height_mul,
        max_width_mul: max_species_width,
        max_bend_mul,
        max_clump_lean,
        has_non_grass_species: has_non_grass_species && !settings.pixel_card_mode,
    }
}

#[derive(Clone, Copy)]
struct FoliageLimits {
    blades: u32,
    groups: u32,
}

impl FoliageLimits {
    fn core() -> Self {
        Self::new(128 << 20, 65_535)
    }

    fn new(storage_bytes: u64, dispatch_x: u32) -> Self {
        // Priorities form a power-of-two Morton rectangle. Round down before
        // dispatch, keeping the f32 uniform count exact and u32 scan sums safe.
        let groups = (storage_bytes / GROUP_SCAN_SIZE)
            .min(dispatch_x as u64)
            .min((1 << 24) / CULL_LANES as u64) as u32;
        let groups = if groups == 0 { 0 } else { 1 << groups.ilog2() };
        let blades = (storage_bytes / BLADE_SIZE).min((groups * CULL_LANES) as u64) as u32;
        Self { blades, groups }
    }

    // Round down for a square lattice. Core can scan 2^21 priorities but only
    // 2^20 fit a square with independently power-of-two padded axes.
    fn square_side(self) -> u32 {
        let cells = self.groups * CULL_LANES;
        if cells == 0 {
            0
        } else {
            1 << (cells.ilog2() / 2)
        }
    }

    // Bound both axes even for an unclipped square, allowing two partial cells.
    fn radius(self) -> f32 {
        (self.square_side() / 2).saturating_sub(1) as f32
    }

    #[cfg(feature = "render")]
    fn field_capacity(self, settings: &FoliageSettings3d, distance: f32, spacing: f32) -> u32 {
        // The uncut diameter is stable during camera motion. A cell emits at most one blade.
        let side = (2.0 * distance / spacing).ceil() as u32 + 2;
        settings
            .max_blades
            .min(self.blades)
            .min(side.min(self.square_side()).pow(2))
    }
}

use crate::sanitize::finite;

fn view_distance(settings: &FoliageSettings3d) -> f32 {
    finite(settings.view_distance, 85.0).clamp(0.1, 100_000.0)
}

fn effective_spacing(settings: &FoliageSettings3d, distance: f32, limits: FoliageLimits) -> f32 {
    finite(settings.spacing, 0.30)
        .max(0.01)
        .max(view_distance(settings).max(distance) / limits.radius())
}

/// Grass covering a heightfield. Place this on the terrain entity or use its world transform.
/// Spacing and blade sizes are in world units. This component honors inherited visibility and
/// the entity's optional [`nara_render_data::RenderLayers`]. A linked or colocated [`crate::Terrain3d`]
/// supplies the rendered surface in views that draw it. This field still supplies the splat mask.
#[derive(Clone, Debug, PartialEq, Component)]
#[require(Transform)]
#[component(on_discard=crate::authored::release_target::<crate::FoliageField3dSource,FoliageField3d>)]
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
        let limits = FoliageLimits::core();
        let grid_radius = limits.radius();
        let high = effective_spacing(settings, 0., limits);
        let desired = (f64::from(high) / density.sqrt()).min(f64::from(f32::MAX)) as f32;
        settings.view_distance = scale(settings.view_distance, 85.).max(0.1);
        // Only limit the radius when the GPU would coarsen the High lattice. Rounding
        // the maximum radius to f32 can move it one representable step above the limit.
        if settings.view_distance / grid_radius > high {
            let limit = high * grid_radius;
            settings.view_distance = if limit / grid_radius > high {
                limit.next_down()
            } else {
                limit
            };
        }
        settings.spacing = desired.max(0.01).max(settings.view_distance / grid_radius);
        let lod = settings.lod_distance;
        let lod = if lod.is_finite() && lod >= 0. {
            lod
        } else {
            35.
        };
        settings.lod_distance = scale(lod, 35.).min(settings.view_distance);
        settings.shadow_distance = settings
            .shadow_distance
            .map(|d| scale(d, 24.).clamp(0.1, settings.view_distance));
        if settings.max_blades != 0 {
            settings.max_blades =
                ((f64::from(settings.max_blades) * density).round() as u32).clamp(1, limits.blades);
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

    /// World distance where curved blades finish morphing into triangles or species cards.
    /// Zero forces distant geometry. Pixel-art cards retain their stepped silhouette.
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

#[cfg(feature = "render")]
impl FoliageEnvelope {
    fn reach(self, settings: &FoliageSettings3d, floor: f32) -> f32 {
        let minimum = finite(settings.blade_height_min, 0.38).clamp(0.01, 64.0);
        let height =
            finite(settings.blade_height_max, 0.85).clamp(minimum, 64.0) * self.max_height_mul;
        let width = finite(settings.blade_width, 0.07).clamp(0.002, 16.0) * self.max_width_mul;
        let bend =
            (finite(settings.wind_strength, 0.30).clamp(0.0, 1.5) + 0.31 + self.max_clump_lean)
                * self.max_bend_mul;
        height * (1.0 + bend.max(floor)) + 1.27 * width
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn octahedral_normal_round_trip_bounds_error_across_sphere() {
        // Exact zenith encoding with zero drift.
        assert_eq!(
            unpack_octahedral_normal(pack_octahedral_normal(Vec3::Y)),
            Vec3::Y
        );
        let mut max_angle_rad = 0.0_f64;
        let angle_between = |a: Vec3, b: Vec3| -> f64 {
            let chord = (a.as_dvec3().normalize() - b.as_dvec3().normalize()).length();
            2.0 * (0.5 * chord).clamp(0.0, 1.0).asin()
        };
        let samples = 2048;
        let golden = std::f32::consts::PI * (3.0 - 5.0_f32.sqrt());
        for i in 0..samples {
            let y = 1.0 - 2.0 * (i as f32 + 0.5) / samples as f32;
            let r = (1.0 - y * y).max(0.0).sqrt();
            let theta = golden * i as f32;
            let n = Vec3::new(r * theta.cos(), y, r * theta.sin()).normalize();
            let decoded = unpack_octahedral_normal(pack_octahedral_normal(n));
            max_angle_rad = max_angle_rad.max(angle_between(n, decoded));
        }
        for axis in [
            Vec3::X,
            Vec3::NEG_X,
            Vec3::Y,
            Vec3::NEG_Y,
            Vec3::Z,
            Vec3::NEG_Z,
        ] {
            let decoded = unpack_octahedral_normal(pack_octahedral_normal(axis));
            max_angle_rad = max_angle_rad.max(angle_between(axis, decoded));
        }
        assert!(
            max_angle_rad < 1.0e-4,
            "octahedral normal max angular error {max_angle_rad} rad exceeded 1e-4"
        );
    }

    #[test]
    fn default_envelope_preserves_zero_overhead_grass_defaults() {
        let env = foliage_envelope(&FoliageSettings3d::default());
        assert_eq!(env.max_height_mul, 1.0);
        assert_eq!(env.max_width_mul, 1.0);
        assert_eq!(env.max_bend_mul, 1.0);
        assert_eq!(env.max_clump_lean, 0.0);
        assert!(!env.has_non_grass_species);
    }

    #[test]
    fn clump_envelope_matches_shader_supremum_and_disables_when_scale_is_zero() {
        // At intermediate strength = 0.5, shader envelope reaches 1.24 * 1.28 = 1.5872,
        // giving mix(1.0, 1.5872, 0.5) = 1.2936 (strictly above old 1.275 underestimation).
        let mid = foliage_envelope(&FoliageSettings3d {
            clump_scale: 2.0,
            clump_strength: 0.5,
            clump_lean_coherence: 0.8,
            ..Default::default()
        });
        assert!((mid.max_height_mul - 1.2936).abs() < 1.0e-6);
        assert!(mid.max_clump_lean > 0.0);

        let full = foliage_envelope(&FoliageSettings3d {
            clump_scale: 2.0,
            clump_strength: 1.0,
            ..Default::default()
        });
        assert_eq!(full.max_height_mul, CLUMP_MAX_HEIGHT_MUL);

        // Zero clump_scale must completely disable clumping even when clump_strength > 0.
        let disabled = foliage_envelope(&FoliageSettings3d {
            clump_scale: 0.0,
            clump_strength: 0.9,
            clump_lean_coherence: 1.0,
            ..Default::default()
        });
        assert_eq!(disabled.max_height_mul, 1.0);
        assert_eq!(disabled.max_clump_lean, 0.0);
    }
}
