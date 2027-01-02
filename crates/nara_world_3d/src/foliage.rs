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
    let width_comp = finite(settings.width_compensation, 0.85).clamp(0.0, 1.0);
    let dist_width_mul = if settings.pixel_card_mode {
        1.0
    } else {
        1.0 + 1.25 * width_comp
    };
    FoliageEnvelope {
        max_height_mul: max_species_height * clump_height_mul,
        max_width_mul: max_species_width * dist_width_mul,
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
        let width = finite(settings.blade_width, 0.085).clamp(0.002, 16.0) * self.max_width_mul;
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
    fn default_envelope_preserves_early_z_grass_and_bounds_lush_defaults() {
        let default = FoliageSettings3d::default();
        let env = foliage_envelope(&default);
        assert!((env.max_height_mul - clump_max_height_mul(0.45)).abs() < 1.0e-6);
        assert!((env.max_width_mul - (1.0 + 1.25 * 0.85)).abs() < 1.0e-6);
        assert_eq!(env.max_bend_mul, 1.0);
        assert!((env.max_clump_lean - clump_max_lean(0.45, 0.55)).abs() < 1.0e-6);
        assert!(!env.has_non_grass_species);

        let zero_overhead = foliage_envelope(&FoliageSettings3d {
            clump_scale: 0.0,
            clump_strength: 0.0,
            width_compensation: 0.0,
            ..Default::default()
        });
        assert_eq!(zero_overhead.max_height_mul, 1.0);
        assert_eq!(zero_overhead.max_width_mul, 1.0);
        assert_eq!(zero_overhead.max_bend_mul, 1.0);
        assert_eq!(zero_overhead.max_clump_lean, 0.0);
        assert!(!zero_overhead.has_non_grass_species);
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

    fn cubic_bezier_points(
        blade_up: Vec3,
        horiz_vec: Vec3,
        h: f32,
        upright: f32,
        arch: f32,
        contact_w: f32,
    ) -> [Vec3; 4] {
        let p0 = Vec3::ZERO;
        let p1_up = (0.33 + 0.15 * arch) * (0.35 + 0.65 * upright) * (1.0 - 0.85 * contact_w);
        let p1_h = 0.06 * arch;
        let p2_up = (0.67 + 0.21 * arch) * (0.25 + 0.75 * upright) * (1.0 - 0.85 * contact_w);
        let p2_h = 0.33 + 0.23 * arch;
        let p1 = blade_up * (h * p1_up) + horiz_vec * (h * p1_h);
        let p2 = blade_up * (h * p2_up) + horiz_vec * (h * p2_h);
        let p3 = blade_up * (h * upright) + horiz_vec * h;
        [p0, p1, p2, p3]
    }

    fn bezier_pos(p: [Vec3; 4], t: f32) -> Vec3 {
        let u = 1.0 - t;
        p[0] * (u * u * u)
            + p[1] * (3.0 * u * u * t)
            + p[2] * (3.0 * u * t * t)
            + p[3] * (t * t * t)
    }

    fn bezier_tan(p: [Vec3; 4], t: f32) -> Vec3 {
        let u = 1.0 - t;
        (p[1] - p[0]) * (3.0 * u * u)
            + (p[2] - p[1]) * (6.0 * u * t)
            + (p[3] - p[2]) * (3.0 * t * t)
    }

    #[test]
    fn cubic_bezier_preserves_arc_length_analytic_tangent_and_convex_hull() {
        let h = 0.75_f32;
        let terrain_normals = [
            Vec3::Y,
            Vec3::new(0.6, 0.8, 0.0),
            Vec3::new(-0.5, 0.8, 0.331_662_5).normalize(),
        ];
        // Include all 5 species bend multipliers and Reed stiff-root shaping.
        let species_cases = [(0u32, 1.0_f32), (1, 1.0), (2, 1.18), (3, 1.32), (4, 0.85)];
        for terrain_normal in terrain_normals {
            let blade_up = Vec3::Y.lerp(terrain_normal, 0.22).normalize();
            for &(kind, bend_mul) in &species_cases {
                for &arch in &[0.0_f32, 0.45, 0.68, 1.0] {
                    // Test bidirectional wind (+/-X, +/-Z) so uphill and downhill slopes are both covered.
                    for &bend_xz in &[
                        nara_core::Vec2::ZERO,
                        nara_core::Vec2::new(1.0, 0.0),
                        nara_core::Vec2::new(-1.0, 0.0),
                        nara_core::Vec2::new(0.0, 1.5),
                        nara_core::Vec2::new(0.0, -1.5),
                        nara_core::Vec2::new(2.0, -1.2),
                    ] {
                        let bend = bend_xz * bend_mul;
                        let raw_breeze = Vec3::new(bend.x, 0.0, bend.y)
                            - terrain_normal * Vec3::new(bend.x, 0.0, bend.y).dot(terrain_normal);
                        let raw_len = raw_breeze.length();
                        let ortho_breeze = raw_breeze - blade_up * raw_breeze.dot(blade_up);
                        let bend_ortho = ortho_breeze.normalize_or(raw_breeze) * raw_len;
                        let inv_norm = (1.0 + raw_len * raw_len).sqrt().recip();
                        for &contact_w in &[0.0_f32, 0.5, 1.0] {
                            let contact_dir = Vec3::X - terrain_normal * terrain_normal.x;
                            let contact_dir = contact_dir.normalize_or(Vec3::X);
                            let ortho_contact = (contact_dir
                                - blade_up * contact_dir.dot(blade_up))
                            .normalize_or(contact_dir);
                            let upright = inv_norm * (1.0 - contact_w) + 0.09 * contact_w;
                            let horiz_vec = (bend_ortho * inv_norm) * (1.0 - contact_w)
                                + (ortho_contact * 0.97) * contact_w;
                            let mut p1_up = (0.33 + 0.15 * arch)
                                * (0.35 + 0.65 * upright)
                                * (1.0 - 0.85 * contact_w);
                            let mut p1_h = 0.06 * arch;
                            let p2_up = (0.67 + 0.21 * arch)
                                * (0.25 + 0.75 * upright)
                                * (1.0 - 0.85 * contact_w);
                            let mut p2_h = 0.33 + 0.23 * arch;
                            if kind == 4 {
                                p1_up = (p1_up * 1.15).min(0.52);
                                p1_h *= 0.5;
                                p2_h *= 0.82;
                            }
                            let p = [
                                Vec3::ZERO,
                                blade_up * (h * p1_up) + horiz_vec * (h * p1_h),
                                blade_up * (h * p2_up) + horiz_vec * (h * p2_h),
                                blade_up * (h * upright) + horiz_vec * h,
                            ];

                            // Convex hull bound strictly within 1.15 * h across slopes & species.
                            for ctrl in p {
                                assert!(
                                    ctrl.length() <= 1.15 * h,
                                    "n={terrain_normal:?} kind={kind} arch={arch} bend={bend_xz:?} contact={contact_w}: |ctrl|={} > {}",
                                    ctrl.length(),
                                    1.15 * h
                                );
                            }
                            assert_eq!(bezier_pos(p, 0.0), Vec3::ZERO);
                            assert!((bezier_pos(p, 1.0) - p[3]).length() < 1.0e-5);

                            // Analytic tangent matches finite difference and stays nonzero.
                            let eps = 1.0e-3_f32;
                            for step in 1..10 {
                                let t = step as f32 * 0.1;
                                let fd =
                                    (bezier_pos(p, t + eps) - bezier_pos(p, t - eps)) / (2.0 * eps);
                                let analytic = bezier_tan(p, t);
                                assert!(
                                    (fd - analytic).length() < 1.0e-3 && analytic.length() > 1.0e-3,
                                    "tangent mismatch at t={t}: fd={fd:?}, analytic={analytic:?}"
                                );
                            }

                            // Uncrushed blades preserve arc length symmetrically across uphill/downhill slopes.
                            if contact_w == 0.0 {
                                let mut arc = 0.0_f32;
                                let segs = 64;
                                let mut prev = bezier_pos(p, 0.0);
                                for s in 1..=segs {
                                    let cur = bezier_pos(p, s as f32 / segs as f32);
                                    arc += (cur - prev).length();
                                    prev = cur;
                                }
                                assert!(
                                    (0.95 * h..=1.18 * h).contains(&arc),
                                    "n={terrain_normal:?} kind={kind} arch={arch} bend={bend_xz:?}: arc={arc} outside [0.95h, 1.18h]"
                                );
                            }
                        }
                    }
                }
            }
        }
        // Keep helper referenced cleanly.
        let _ = cubic_bezier_points(Vec3::Y, Vec3::ZERO, h, 1.0, 0.45, 0.0);
    }

    #[test]
    fn view_space_tilt_is_shadow_invariant_and_continuous_across_ortho_offaxis_and_90_deg_flips() {
        use nara_core::{Mat4, Vec2, Vec4, camera::rh::proj::directx};

        let blade_up = Vec3::Y;
        let blade_width = 0.085_f32;
        let half_w = 0.5 * blade_width;

        let eval_tilted = |across: Vec3, view_forward: Vec3, view_tilt: f32, is_shadow: bool| {
            let raw = view_forward.cross(blade_up);
            let len = raw.length();
            let valid = ((len - 0.05) / 0.20).clamp(0.0, 1.0);
            let valid = valid * valid * (3.0 - 2.0 * valid);
            let cam_right = if len > 1.0e-4 { raw / len } else { across };
            let d = across.dot(cam_right);
            let sign = if d >= 0.0 { 1.0 } else { -1.0 };
            let edge_on = (1.0 - d.abs().min(1.0)).powf(1.75) * valid;
            let weight = if is_shadow { 0.0 } else { view_tilt * edge_on };
            let tilted = across.lerp(cam_right * sign, weight).normalize_or(across);
            (tilted, weight)
        };

        let screen_dir = |proj: Mat4, center_clip: Vec4, dir: Vec3| -> Vec2 {
            let d = proj * dir.extend(0.0);
            Vec2::new(
                d.x * center_clip.w - center_clip.x * d.w,
                d.y * center_clip.w - center_clip.y * d.w,
            )
        };

        let side_flip_for = |proj_now: Mat4,
                             proj_prev: Mat4,
                             center_now: Vec3,
                             center_prev: Vec3,
                             tilted_now: Vec3,
                             w_now: f32,
                             tilted_prev: Vec3,
                             w_prev: f32|
         -> f32 {
            if w_now <= 1.0e-4 && w_prev <= 1.0e-4 {
                return 1.0;
            }
            let c_now = proj_now * center_now.extend(1.0);
            let c_prev = proj_prev * center_prev.extend(1.0);
            if c_now.w <= 0.0 || c_prev.w <= 0.0 {
                return 1.0;
            }
            let e_now = screen_dir(proj_now, c_now, tilted_now);
            let e_prev = screen_dir(proj_prev, c_prev, tilted_prev);
            if e_now.length_squared() > 1.0e-12
                && e_prev.length_squared() > 1.0e-12
                && e_now.dot(e_prev) < 0.0
            {
                -1.0
            } else {
                1.0
            }
        };

        // 1. Shadow invariance across full 360° camera yaw.
        for deg in (0..360).step_by(15) {
            let rad = (deg as f32).to_radians();
            let fwd = Vec3::new(rad.sin(), -0.2, rad.cos()).normalize();
            let (tilted, w) = eval_tilted(Vec3::Z, fwd, 0.75, true);
            assert_eq!(w, 0.0);
            assert!((tilted - Vec3::Z).length() < 1.0e-6);
        }

        // 2. Orthographic top-down crossing (forward.z: -0.01 -> +0.01): tilt_weight == 0 in
        //    both frames so side_flip MUST remain +1.0 (zero false 16px edge-swap motion).
        let look_view = |eye: Vec3, fwd: Vec3, up: Vec3| -> Mat4 {
            Mat4::from(
                Transform::from_translation(eye)
                    .with_looking_to(fwd, up)
                    .affine()
                    .inverse(),
            )
        };
        let fwd_td_prev = Vec3::new(0.0, -1.0, -0.01).normalize();
        let fwd_td_now = Vec3::new(0.0, -1.0, 0.01).normalize();
        let ortho_proj = directx::orthographic(-5.0, 5.0, -5.0, 5.0, 0.1, 50.0);
        let view_td_prev = look_view(Vec3::new(0.0, 10.0, 0.0), fwd_td_prev, Vec3::NEG_Z);
        let view_td_now = look_view(Vec3::new(0.0, 10.0, 0.0), fwd_td_now, Vec3::NEG_Z);
        let (t_prev, w_prev) = eval_tilted(Vec3::X, fwd_td_prev, 0.65, false);
        let (t_now, w_now) = eval_tilted(Vec3::X, fwd_td_now, 0.65, false);
        assert_eq!(w_prev, 0.0);
        assert_eq!(w_now, 0.0);
        assert_eq!(
            side_flip_for(
                ortho_proj * view_td_now,
                ortho_proj * view_td_prev,
                Vec3::ZERO,
                Vec3::ZERO,
                t_now,
                w_now,
                t_prev,
                w_prev,
            ),
            1.0
        );

        // 3. Perspective 90° crossing on both centered and off-axis blades.
        let persp = directx::perspective_infinite_reverse(1.0, 1.6, 0.1);
        let fwd_prev = Vec3::new(
            (-0.25_f32).to_radians().sin(),
            0.0,
            (-0.25_f32).to_radians().cos(),
        )
        .normalize();
        let fwd_now = Vec3::new(
            0.25_f32.to_radians().sin(),
            0.0,
            0.25_f32.to_radians().cos(),
        )
        .normalize();
        let vp_prev = persp * look_view(Vec3::ZERO, fwd_prev, Vec3::Y);
        let vp_now = persp * look_view(Vec3::ZERO, fwd_now, Vec3::Y);
        let (tilted_prev, w_prev) = eval_tilted(Vec3::Z, fwd_prev, 0.55, false);
        let (tilted_now, w_now) = eval_tilted(Vec3::Z, fwd_now, 0.55, false);
        for center in [Vec3::new(0.0, 0.0, 6.0), Vec3::new(2.8, -0.5, 6.0)] {
            let flip = side_flip_for(
                vp_now,
                vp_prev,
                center,
                center,
                tilted_now,
                w_now,
                tilted_prev,
                w_prev,
            );
            assert_eq!(flip, -1.0, "expected projected edge flip at {center:?}");
            for &side in &[-1.0_f32, 1.0] {
                let p_now = vp_now * (center + tilted_now * (side * half_w)).extend(1.0);
                let p_prev = vp_prev * (center + tilted_prev * (side * flip * half_w)).extend(1.0);
                let ndc_now = Vec2::new(p_now.x / p_now.w, p_now.y / p_now.w);
                let ndc_prev = Vec2::new(p_prev.x / p_prev.w, p_prev.y / p_prev.w);
                let c_now = vp_now * center.extend(1.0);
                let c_prev = vp_prev * center.extend(1.0);
                let c_delta = Vec2::new(
                    c_now.x / c_now.w - c_prev.x / c_prev.w,
                    c_now.y / c_now.w - c_prev.y / c_prev.w,
                );
                let edge_residual = ((ndc_now - ndc_prev) - c_delta).length();
                assert!(
                    edge_residual < 0.01,
                    "off-axis/centered edge residual {edge_residual} too large at {center:?}"
                );
            }
        }
    }

    #[test]
    fn radial_width_compensation_ratio_and_fresnel_clamp_stay_exact_and_finite() {
        let smoothstep = |e0: f32, e1: f32, x: f32| -> f32 {
            let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        };
        let dist_width_scale = |d: f32, comp: f32| -> f32 {
            let thin = smoothstep(35.0, 85.0, d);
            let thin_density = 1.0 - 0.84 * thin * (1.35 - 0.35 * thin);
            let raw = thin_density.max(0.12).sqrt().recip().min(2.25);
            1.0 + (raw - 1.0) * comp
        };
        // Radial translation 45m -> 70m: prior width ratio restores previous frame width exactly.
        let base_w = 0.085_f32;
        let curr_scale = dist_width_scale(70.0, 0.85);
        let prev_scale = dist_width_scale(45.0, 0.85);
        let curr_blade_width = base_w * curr_scale;
        let recovered_prev_width = curr_blade_width * (prev_scale / curr_scale.max(1.0e-4));
        assert!((recovered_prev_width - base_w * prev_scale).abs() < 1.0e-6);

        // Near-parallel grazing rounding dot(n, v) = 1.000000119 must never produce NaN in Fresnel pow.
        for &ndotv in &[-0.5_f32, 0.0, 0.5, 1.0, 1.000_000_1_f32, 1.000_000_2_f32] {
            let fresnel = (1.0 - ndotv.clamp(0.0, 1.0)).powf(3.4);
            assert!(
                fresnel.is_finite() && (0.0..=1.0).contains(&fresnel),
                "fresnel={fresnel} for ndotv={ndotv}"
            );
        }
    }

    #[test]
    fn width_compensation_bounds_match_cpu_envelope() {
        let smoothstep = |e0: f32, e1: f32, x: f32| -> f32 {
            let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        };
        let blade_thin_density = |lod: f32, view: f32, d: f32| -> f32 {
            let thin = smoothstep(lod, view, d);
            1.0 - 0.84 * thin * (1.35 - 0.35 * thin)
        };
        for &comp in &[0.0_f32, 0.45, 0.85, 1.0] {
            let settings = FoliageSettings3d {
                width_compensation: comp,
                ..Default::default()
            };
            let env = foliage_envelope(&settings);
            let mut max_seen = 1.0_f32;
            for step in 0..=200 {
                let d = step as f32 * 0.5;
                let thin = blade_thin_density(35.0, 85.0, d);
                let raw = thin.max(0.12).sqrt().recip().min(2.25);
                let scale = 1.0 + (raw - 1.0) * comp;
                assert!((1.0..=2.25 + 1.0e-6).contains(&scale));
                assert!(scale <= env.max_width_mul + 1.0e-6);
                max_seen = max_seen.max(scale);
            }
            if comp > 0.0 {
                assert!(max_seen > 1.0 + 1.1 * comp);
            } else {
                assert_eq!(max_seen, 1.0);
            }
        }
    }

    #[test]
    fn packed_ground_species_round_trips_albedo_species_and_5bit_snow_frost() {
        let pack = |linear: Vec3, slot: u32, snow_frost: f32| -> u32 {
            let s = linear.clamp(Vec3::ZERO, Vec3::ONE);
            let r = (s.x.sqrt() * 255.0).round() as u32;
            let g = (s.y.sqrt() * 255.0).round() as u32;
            let b = (s.z.sqrt() * 255.0).round() as u32;
            let enc = (r & 0xff) | ((g & 0xff) << 8) | ((b & 0xff) << 16);
            let snow_q = (snow_frost.clamp(0.0, 1.0) * 31.0 + 0.5).floor().min(31.0) as u32;
            enc | ((slot & 0x7) << 24) | (snow_q << 27)
        };
        let unpack_albedo = |packed: u32| -> Vec3 {
            let ch = |shift: u32| ((packed >> shift) & 0xff) as f32 / 255.0;
            let s = Vec3::new(ch(0), ch(8), ch(16));
            s * s
        };
        let unpack_slot = |packed: u32| -> u32 { ((packed >> 24) & 0x7).min(4) };
        let unpack_snow = |packed: u32| -> f32 { ((packed >> 27) & 0x1f) as f32 / 31.0 };

        for slot in 0u32..=4 {
            for snow_step in 0u32..=31 {
                let snow = snow_step as f32 / 31.0;
                let albedo = Vec3::new(0.18, 0.42, 0.09);
                let packed = pack(albedo, slot, snow);
                assert_eq!(unpack_slot(packed), slot);
                assert!((unpack_snow(packed) - snow).abs() < 1.0e-6);
                assert!((unpack_albedo(packed) - albedo).length() < 0.01);
            }
        }
    }
}
