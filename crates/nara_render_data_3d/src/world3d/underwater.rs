//! Headless camera submersion, split-screen waterline meniscus, and wet-lens settings.
//!
//! Kept GPU- and window-free inside `nara_render_data_3d` so `nara_world_3d` (volumetric fog,
//! water, caustics) and `nara_post_process_3d` (wet-lens & meniscus pass) share exact types
//! and phase-locked waterline evaluation without introducing any crate cycle.

use std::collections::HashMap;

use nara_core::{Affine3A, Mat4, Vec2, Vec3, Vec4};
use nara_ecs::{Component, Entity, World, bevy_ecs::query::QueryState};
use nara_reflect::{ComponentCodecError, Schema};
use nara_render_data::{CameraPresentationPoses, HdrSettings, RenderLayers};
use nara_scene::{
    WorldOriginOffset3d, WorldWind3d,
    spatial::{
        GlobalTransform, InheritedVisibility, Visibility, is_origin_exempt,
        wind3d::EnvironmentSnapshot3d,
    },
};

use super::{
    Gerstner, HullProfile3d, Water3d, WaterExclusion3d, WaterSurfaceEvalOptions,
    WaterSurfaceEvaluator,
};
use crate::{HydrologyField3d, River3d, freeze_potential, sanitize::finite_or as finite};

/// Marks an auxiliary camera at reflection depth one so underwater fog, waterline meniscus,
/// and wet-lens effects bypass planar reflection producers cleanly.
#[derive(Clone, Copy, Debug, Default, Component)]
pub struct PlanarReflectionGuard;

/// Per-camera configuration for the split-screen waterline meniscus and wet-lens emergence pass.
///
/// Even without an explicit `WaterLensSettings3d` component, primary 3D cameras on
/// `Desktop` and `BalancedUma` budgets receive the default meniscus and wet-lens emergence
/// automatically whenever they straddle or exit a water body. On `CompactTbdr`, wet-lens
/// emergence defaults off unless an explicit `WaterLensSettings3d` is attached.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.WaterLensSettings3d",
    version = 1,
    group = "World",
    default,
    authoring_initial,
    validate = Self::validate
)]
#[require(HdrSettings)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct WaterLensSettings3d {
    pub enabled: bool,
    pub meniscus_enabled: bool,
    /// Visual thickness of the glass-adhesion waterline meniscus band in display pixels.
    pub meniscus_thickness_px: f32,
    /// Concave refraction distortion strength across the meniscus band.
    pub meniscus_refraction: f32,
    /// Chromatic rim dispersion across the meniscus band (disabled on `CompactTbdr`).
    pub meniscus_chromatic_aberration: f32,
    /// Specular Fresnel lip highlight intensity along the upper meniscus edge.
    pub meniscus_lip_highlight: f32,
    pub wet_lens_enabled: bool,
    /// Peak wet-lens refraction and sheen strength immediately after emerging from water.
    pub wet_lens_intensity: f32,
    /// Time in seconds for wet-lens droplets and rivulets to evaporate after emerging.
    pub wet_lens_duration_s: f32,
    /// Spherical-cap refraction strength of water droplets and rivulets on the lens.
    pub wet_lens_refraction: f32,
    /// Gravity-aligned downward flow speed multiplier for lens rivulets.
    pub wet_lens_rivulet_speed: f32,
    /// Normalized screen radius around the center reticle where droplet refraction attenuates.
    pub center_clear_radius: f32,
}

impl Default for WaterLensSettings3d {
    fn default() -> Self {
        Self {
            enabled: true,
            meniscus_enabled: true,
            meniscus_thickness_px: 14.0,
            meniscus_refraction: 0.45,
            meniscus_chromatic_aberration: 0.35,
            meniscus_lip_highlight: 1.1,
            wet_lens_enabled: true,
            wet_lens_intensity: 0.85,
            wet_lens_duration_s: 4.5,
            wet_lens_refraction: 0.35,
            wet_lens_rivulet_speed: 1.0,
            center_clear_radius: 0.28,
        }
    }
}

impl WaterLensSettings3d {
    pub const MENISCUS_THICKNESS_RANGE: (f32, f32) = (0.0, 64.0);
    pub const MENISCUS_REFRACTION_RANGE: (f32, f32) = (0.0, 2.0);
    pub const MENISCUS_CHROMATIC_RANGE: (f32, f32) = (0.0, 2.0);
    pub const MENISCUS_LIP_HIGHLIGHT_RANGE: (f32, f32) = (0.0, 4.0);
    pub const WET_LENS_INTENSITY_RANGE: (f32, f32) = (0.0, 2.0);
    pub const WET_LENS_DURATION_RANGE: (f32, f32) = (0.25, 30.0);
    pub const WET_LENS_REFRACTION_RANGE: (f32, f32) = (0.0, 2.0);
    pub const WET_LENS_RIVULET_SPEED_RANGE: (f32, f32) = (0.0, 4.0);
    pub const CENTER_CLEAR_RADIUS_RANGE: (f32, f32) = (0.0, 1.0);

    render_setters!(
        with_enabled(enabled: bool),
        with_meniscus_enabled(meniscus_enabled: bool),
        with_meniscus_thickness_px(meniscus_thickness_px: f32),
        with_meniscus_refraction(meniscus_refraction: f32),
        with_meniscus_chromatic_aberration(meniscus_chromatic_aberration: f32),
        with_meniscus_lip_highlight(meniscus_lip_highlight: f32),
        with_wet_lens_enabled(wet_lens_enabled: bool),
        with_wet_lens_intensity(wet_lens_intensity: f32),
        with_wet_lens_duration_s(wet_lens_duration_s: f32),
        with_wet_lens_refraction(wet_lens_refraction: f32),
        with_wet_lens_rivulet_speed(wet_lens_rivulet_speed: f32),
        with_center_clear_radius(center_clear_radius: f32),
    );

    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        let check_range = |name: &'static str, value: f32, (min, max): (f32, f32)| {
            if !value.is_finite() || value < min || value > max {
                return Err(ComponentCodecError::invalid_field(
                    name,
                    format!("finite value in [{min}, {max}]"),
                ));
            }
            Ok(())
        };
        check_range(
            "meniscus_thickness_px",
            self.meniscus_thickness_px,
            Self::MENISCUS_THICKNESS_RANGE,
        )?;
        check_range(
            "meniscus_refraction",
            self.meniscus_refraction,
            Self::MENISCUS_REFRACTION_RANGE,
        )?;
        check_range(
            "meniscus_chromatic_aberration",
            self.meniscus_chromatic_aberration,
            Self::MENISCUS_CHROMATIC_RANGE,
        )?;
        check_range(
            "meniscus_lip_highlight",
            self.meniscus_lip_highlight,
            Self::MENISCUS_LIP_HIGHLIGHT_RANGE,
        )?;
        check_range(
            "wet_lens_intensity",
            self.wet_lens_intensity,
            Self::WET_LENS_INTENSITY_RANGE,
        )?;
        check_range(
            "wet_lens_duration_s",
            self.wet_lens_duration_s,
            Self::WET_LENS_DURATION_RANGE,
        )?;
        check_range(
            "wet_lens_refraction",
            self.wet_lens_refraction,
            Self::WET_LENS_REFRACTION_RANGE,
        )?;
        check_range(
            "wet_lens_rivulet_speed",
            self.wet_lens_rivulet_speed,
            Self::WET_LENS_RIVULET_SPEED_RANGE,
        )?;
        check_range(
            "center_clear_radius",
            self.center_clear_radius,
            Self::CENTER_CLEAR_RADIUS_RANGE,
        )?;
        Ok(())
    }

    #[must_use]
    pub fn sanitized(self) -> Self {
        let clamp = |value: f32, fallback: f32, (min, max): (f32, f32)| {
            finite(value, fallback).clamp(min, max)
        };
        Self {
            enabled: self.enabled,
            meniscus_enabled: self.meniscus_enabled,
            meniscus_thickness_px: clamp(
                self.meniscus_thickness_px,
                14.0,
                Self::MENISCUS_THICKNESS_RANGE,
            ),
            meniscus_refraction: clamp(
                self.meniscus_refraction,
                0.45,
                Self::MENISCUS_REFRACTION_RANGE,
            ),
            meniscus_chromatic_aberration: clamp(
                self.meniscus_chromatic_aberration,
                0.35,
                Self::MENISCUS_CHROMATIC_RANGE,
            ),
            meniscus_lip_highlight: clamp(
                self.meniscus_lip_highlight,
                1.1,
                Self::MENISCUS_LIP_HIGHLIGHT_RANGE,
            ),
            wet_lens_enabled: self.wet_lens_enabled,
            wet_lens_intensity: clamp(
                self.wet_lens_intensity,
                0.85,
                Self::WET_LENS_INTENSITY_RANGE,
            ),
            wet_lens_duration_s: clamp(
                self.wet_lens_duration_s,
                4.5,
                Self::WET_LENS_DURATION_RANGE,
            ),
            wet_lens_refraction: clamp(
                self.wet_lens_refraction,
                0.35,
                Self::WET_LENS_REFRACTION_RANGE,
            ),
            wet_lens_rivulet_speed: clamp(
                self.wet_lens_rivulet_speed,
                1.0,
                Self::WET_LENS_RIVULET_SPEED_RANGE,
            ),
            center_clear_radius: clamp(
                self.center_clear_radius,
                0.28,
                Self::CENTER_CLEAR_RADIUS_RANGE,
            ),
        }
    }
}

/// Camera near-plane submersion classification against active water bodies and rivers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum SubmersionState3d {
    /// Entire camera near plane is above water (or excluded by a `WaterExclusion3d`).
    #[default]
    Dry = 0,
    /// Camera near plane straddles the water surface (both air and submerged texels present).
    Straddling = 1,
    /// Entire camera near plane is below the water surface.
    FullySubmerged = 2,
}

impl SubmersionState3d {
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self as u32
    }

    #[must_use]
    pub const fn is_wet(self) -> bool {
        !matches!(self, Self::Dry)
    }
}

/// Sanitized linear optical parameters of the dominant water medium interacting with a camera.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaterOptics3d {
    pub shallow_color: Vec3,
    pub deep_color: Vec3,
    pub subsurface_color: Vec3,
    pub absorption: Vec3,
    pub fresnel_f0: f32,
}

impl WaterOptics3d {
    /// Optical defaults matching `WaterPreset3d::MountainRiver` so rivers work cleanly
    /// inside `nara_render_data_3d` without depending on `nara_world_3d`.
    pub const RIVER_DEFAULT: Self = Self {
        shallow_color: Vec3::new(0.10, 0.52, 0.44),
        deep_color: Vec3::new(0.015, 0.095, 0.135),
        subsurface_color: Vec3::new(0.08, 0.72, 0.56),
        absorption: Vec3::new(0.55, 0.22, 0.12),
        fresnel_f0: 0.02,
    };

    #[must_use]
    pub fn from_water(water: &Water3d) -> Self {
        let color_rgb = |c: nara_core::Color| {
            Vec3::new(
                finite(c.r, 0.0).clamp(0.0, 1.0),
                finite(c.g, 0.0).clamp(0.0, 1.0),
                finite(c.b, 0.0).clamp(0.0, 1.0),
            )
        };
        Self {
            shallow_color: color_rgb(water.shallow_color),
            deep_color: color_rgb(water.deep_color),
            subsurface_color: color_rgb(water.subsurface_color),
            absorption: water.absorption.map(|x| finite(x, 0.0).clamp(0.0, 65504.0)),
            fresnel_f0: finite(water.fresnel_f0, 0.02).clamp(0.0, 1.0),
        }
    }
}

impl Default for WaterOptics3d {
    fn default() -> Self {
        Self::from_water(&Water3d::default())
    }
}

/// Signed near-plane waterline heightfield and camera submersion metadata shared between
/// `VolumetricFogFeature3d` and `WaterLensPass3d`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaterlineProfile3d {
    pub state: SubmersionState3d,
    /// `16×4` signed heightfield `near_plane_y - water_surface_y` in meters across the
    /// camera near plane (`u ∈ [0, 1]` across 16 columns, `v ∈ [0, 1]` top-to-bottom across
    /// 4 rows). Positive values are dry air; negative values are submerged water.
    pub phi_grid: [[f32; 4]; 16],
    /// Unit direction of world `+Y` projected into screen UV space (`+u` right, `+v` down).
    /// Upright level camera yields `(0.0, -1.0)`.
    pub screen_up_dir: Vec2,
    /// `clamp(1.0 - |forward.y|, 0.0, 1.0)` — `1.0` when level, `0.0` when looking vertically.
    pub camera_pitch_factor: f32,
    /// Signed height at camera eye / near center (`eye_y - water_y`). Negative when submerged.
    pub center_phi: f32,
    /// Positive submersion depth of the camera eye below water (`0.0` when eye is dry).
    pub camera_depth: f32,
    /// Deepest submerged sample on the camera near plane (`> 0.0` when Straddling or FullySubmerged).
    pub max_submersion_depth: f32,
    /// Dominant water surface Y at camera XZ in absolute `f64` world space.
    pub water_y_center: f64,
    /// Dominant water medium optical properties.
    pub optics: WaterOptics3d,
    /// Winning `Water3d` or `River3d` entity, if any.
    pub water_entity: Option<Entity>,
}

impl Default for WaterlineProfile3d {
    fn default() -> Self {
        Self {
            state: SubmersionState3d::Dry,
            phi_grid: [[1.0; 4]; 16],
            screen_up_dir: Vec2::new(0.0, -1.0),
            camera_pitch_factor: 1.0,
            center_phi: 1.0,
            camera_depth: 0.0,
            max_submersion_depth: 0.0,
            water_y_center: 0.0,
            optics: WaterOptics3d::default(),
            water_entity: None,
        }
    }
}

// Fritsch-Carlson harmonic-mean monotone cubic Hermite interpolation: C1 smooth across waves
// and mathematically guaranteed never to overshoot between same-sign endpoints (even across
// dry/excluded boundaries).
fn monotone_hermite(p0: f32, p1: f32, p2: f32, p3: f32, t: f32) -> f32 {
    let d0 = p1 - p0;
    let d1 = p2 - p1;
    let d2 = p3 - p2;
    let m1 = if d0 * d1 > 0.0 {
        2.0 * d0 * d1 / (d0 + d1)
    } else {
        0.0
    };
    let m2 = if d1 * d2 > 0.0 {
        2.0 * d1 * d2 / (d1 + d2)
    } else {
        0.0
    };
    let t2 = t * t;
    let t3 = t2 * t;
    (2.0 * t3 - 3.0 * t2 + 1.0) * p1
        + (t3 - 2.0 * t2 + t) * m1
        + (-2.0 * t3 + 3.0 * t2) * p2
        + (t3 - t2) * m2
}

impl WaterlineProfile3d {
    /// Evaluates the smooth `16×4` signed heightfield `phi(uv)` using monotone cubic Hermite
    /// interpolation in `u` and `v`, matching the WGSL shader evaluation identically with zero
    /// dry-to-wet overshoot across finite water or exclusion boundaries.
    #[must_use]
    pub fn evaluate_phi(&self, uv: Vec2) -> f32 {
        let u = uv.x.clamp(0.0, 1.0) * 15.0;
        let v = uv.y.clamp(0.0, 1.0) * 3.0;
        let iu = (u.floor() as i32).clamp(0, 14);
        let fu = u - iu as f32;
        let iv = (v.floor() as i32).clamp(0, 2);
        let fv = v - iv as f32;

        let u0 = (iu - 1).clamp(0, 15) as usize;
        let u1 = iu as usize;
        let u2 = (iu + 1).clamp(0, 15) as usize;
        let u3 = (iu + 2).clamp(0, 15) as usize;

        let col = |r: usize| {
            monotone_hermite(
                self.phi_grid[u0][r],
                self.phi_grid[u1][r],
                self.phi_grid[u2][r],
                self.phi_grid[u3][r],
                fu,
            )
        };
        let r0 = (iv - 1).clamp(0, 3) as usize;
        let r1 = iv as usize;
        let r2 = (iv + 1).clamp(0, 3) as usize;
        let r3 = (iv + 2).clamp(0, 3) as usize;
        monotone_hermite(col(r0), col(r1), col(r2), col(r3), fv)
    }
}

/// Camera inputs for [`CameraWaterlineEvaluator::probe_near_plane`].
#[derive(Clone, Copy, Debug)]
pub struct WaterlineProbeView {
    pub camera_entity: Entity,
    /// Translation-free camera-relative `world_to_clip` matrix (`projection * linear_inv`).
    pub relative_world_to_clip: Mat4,
    /// Inverse of `relative_world_to_clip` mapping clip NDC to camera-relative world offsets.
    pub relative_clip_to_world: Mat4,
    /// Camera eye position in the camera's local/scene coordinate frame (before `WorldOriginOffset3d`).
    pub camera_world_pos: Vec3,
    pub camera_forward: Vec3,
    pub render_layers: RenderLayers,
}

impl WaterlineProbeView {
    /// Builds a precision-preserving probe view directly from a [`nara_core::ViewMapping3d`].
    #[must_use]
    pub fn from_mapping(
        camera_entity: Entity,
        mapping: nara_core::ViewMapping3d,
        camera_world_pos: Vec3,
        camera_forward: Vec3,
        render_layers: RenderLayers,
    ) -> Option<Self> {
        let (relative_world_to_clip, relative_clip_to_world) = if let Some(rel) =
            mapping.relative_world_to_clip_matrix()
        {
            let inv = rel.inverse();
            if !inv.is_finite() {
                return None;
            }
            (rel, inv)
        } else {
            let rel = mapping.world_to_clip_matrix() * Mat4::from_translation(camera_world_pos);
            let inv = Mat4::from_translation(-camera_world_pos) * mapping.clip_to_world_matrix();
            if !rel.is_finite() || !inv.is_finite() {
                return None;
            }
            (rel, inv)
        };
        Some(Self {
            camera_entity,
            relative_world_to_clip,
            relative_clip_to_world,
            camera_world_pos,
            camera_forward,
            render_layers,
        })
    }
}

struct CachedWaterEvaluator {
    water: Water3d,
    placement: Affine3A,
    wind: Option<WorldWind3d>,
    evaluator: WaterSurfaceEvaluator,
}

struct CachedRiverChannel {
    river: River3d,
    freeze: f32,
    field: HydrologyField3d,
}

#[derive(Clone, Copy)]
struct CapturedWaterBody {
    entity: Entity,
    water: Water3d,
    placement: Affine3A,
    origin_exempt: bool,
    wave_envelope: f32,
}

#[derive(Clone, Copy)]
struct CapturedExclusion {
    volume: WaterExclusion3d,
    inverse: Affine3A,
    origin_exempt: bool,
}

type WaterQuery<'w> = (
    Entity,
    &'w Water3d,
    &'w GlobalTransform,
    Option<&'w InheritedVisibility>,
);
type ExclusionQuery<'w> = (
    Entity,
    &'w WaterExclusion3d,
    &'w GlobalTransform,
    Option<&'w InheritedVisibility>,
    Option<&'w Visibility>,
);
type HullExclusionQuery<'w> = (
    Entity,
    &'w HullProfile3d,
    &'w GlobalTransform,
    Option<&'w InheritedVisibility>,
    Option<&'w Visibility>,
);

/// Pure CPU camera-near-plane waterline evaluator shared by `VolumetricFogFeature3d` and
/// `WaterLensPass3d`. Caches `WaterSurfaceEvaluator` and river fields across frames for
/// zero steady-state allocations.
#[derive(Default)]
pub struct CameraWaterlineEvaluator {
    world_id: Option<nara_ecs::bevy_ecs::world::WorldId>,
    water_query: Option<QueryState<WaterQuery<'static>>>,
    river_query: Option<QueryState<(Entity, &'static River3d)>>,
    exclusion_query: Option<QueryState<ExclusionQuery<'static>>>,
    hull_query: Option<QueryState<HullExclusionQuery<'static>>>,
    evaluators: HashMap<Entity, CachedWaterEvaluator>,
    channels: HashMap<Entity, CachedRiverChannel>,
    bodies: Vec<CapturedWaterBody>,
    exclusions: Vec<CapturedExclusion>,
    global_offset: [f64; 3],
    environment: EnvironmentSnapshot3d,
    elapsed: f64,
    evaluator_preparations: u64,
}

fn water_wave_envelope(
    water: &Water3d,
    placement: Affine3A,
    environment: EnvironmentSnapshot3d,
) -> f32 {
    let gerstner = Gerstner::new(water, 0.0).amplitude;
    let fft = water
        .effective_spectrum(placement, environment.authored_wind())
        .map_or(0.0, |config| {
            let config = config.sanitized();
            let limit = ((0.08 * config.wind_speed * config.wind_speed
                + 2.0 * config.swell_strength)
                * config.amplitude_scale
                * config.choppiness.max(1.0))
            .min(nara_core::MAX_HALF_FLOAT);
            limit.mul_add(1.001, 0.000_001) * super::CASCADE_COUNT as f32
        });
    gerstner.max(fft)
}

fn compute_screen_up_dir(world_to_clip: Mat4, near_center_local: Vec3) -> Vec2 {
    // Analytic homogeneous differential of ndc(t) = (c0 + t * d_clip).xy / (c0 + t * d_clip).w
    // at t = 0: d(ndc)/dt = (d_clip.xy - (c0.xy / c0.w) * d_clip.w) / c0.w.
    // Requiring c0.w > 1e-7 avoids finite-difference behind-camera sign flips at tiny near planes
    // and steep downward pitches, and dividing by c0.w once preserves magnitude without underflow.
    let c0 = world_to_clip * near_center_local.extend(1.0);
    let d_clip = world_to_clip * Vec4::Y;
    if !c0.is_finite() || !d_clip.is_finite() || c0.w <= 1e-7 {
        return Vec2::new(0.0, -1.0);
    }
    let ndc0 = Vec2::new(c0.x / c0.w, c0.y / c0.w);
    let d_ndc = Vec2::new(d_clip.x - ndc0.x * d_clip.w, d_clip.y - ndc0.y * d_clip.w);
    let delta = Vec2::new(d_ndc.x, -d_ndc.y);
    if delta.is_finite() && delta.length_squared() > 1e-12 {
        delta.normalize()
    } else {
        Vec2::new(0.0, -1.0)
    }
}

impl CameraWaterlineEvaluator {
    /// Total number of `WaterSurfaceEvaluator` builds performed (diagnostic for cache reuse tests).
    #[must_use]
    pub const fn evaluator_preparations(&self) -> u64 {
        self.evaluator_preparations
    }

    /// Number of currently cached per-entity surface evaluators.
    #[must_use]
    pub fn cached_evaluator_count(&self) -> usize {
        self.evaluators.len()
    }

    fn sync_world(&mut self, world: &World) {
        if self.world_id != Some(world.id()) {
            self.world_id = Some(world.id());
            self.water_query = None;
            self.river_query = None;
            self.exclusion_query = None;
            self.hull_query = None;
            self.evaluators.clear();
            self.channels.clear();
        }
    }

    /// Quick demand check without allocating or updating surface evaluators.
    pub fn has_demand(&mut self, world: &World) -> bool {
        self.sync_world(world);
        if world
            .get_resource::<HydrologyField3d>()
            .is_some_and(HydrologyField3d::has_water)
        {
            return true;
        }
        if self.water_query.is_none() {
            self.water_query = QueryState::try_new(world);
        }
        if let Some(water_query) = &mut self.water_query {
            water_query.update_archetypes(world);
            if water_query.iter_manual(world).any(|(_, water, _, vis)| {
                vis.is_none_or(|v| v.get())
                    && water.has_surface()
                    && !water.render_layers.is_empty()
            }) {
                return true;
            }
        }
        if self.river_query.is_none() {
            self.river_query = QueryState::try_new(world);
        }
        if let Some(river_query) = &mut self.river_query {
            river_query.update_archetypes(world);
            if river_query.iter_manual(world).any(|(id, river)| {
                !river.render_layers.is_empty()
                    && world.get::<InheritedVisibility>(id).is_none_or(|v| v.get())
            }) {
                return true;
            }
        }
        false
    }

    /// Captures active water bodies, rivers, exclusions, and wind once per frame.
    pub fn capture(&mut self, world: &World, environment: EnvironmentSnapshot3d, elapsed: f64) {
        self.sync_world(world);
        self.environment = environment;
        self.elapsed = elapsed;
        let origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        self.global_offset = origin.accumulated_offset;
        let poses = world.get_resource::<CameraPresentationPoses>();

        self.bodies.clear();
        if self.water_query.is_none() {
            self.water_query = QueryState::try_new(world);
        }
        if let Some(water_query) = &mut self.water_query {
            water_query.update_archetypes(world);
            for (entity, water, global, vis) in water_query.iter_manual(world) {
                if vis.is_some_and(|v| !v.get())
                    || !water.has_surface()
                    || water.render_layers.is_empty()
                {
                    continue;
                }
                let placement =
                    poses.map_or_else(|| global.affine(), |p| p.resolve(entity, global));
                if !placement.is_finite() || placement.matrix3.determinant().abs() <= 1e-7 {
                    continue;
                }
                let wave_envelope = water_wave_envelope(water, placement, environment);
                self.bodies.push(CapturedWaterBody {
                    entity,
                    water: *water,
                    placement,
                    origin_exempt: is_origin_exempt(world, entity),
                    wave_envelope,
                });
            }
        }
        self.evaluators
            .retain(|id, _| world.get::<Water3d>(*id).is_some());

        self.exclusions.clear();
        if self.exclusion_query.is_none() {
            self.exclusion_query = QueryState::try_new(world);
        }
        if let Some(exclusion_query) = &mut self.exclusion_query {
            exclusion_query.update_archetypes(world);
            for (entity, volume, global, vis, vis_local) in exclusion_query.iter_manual(world) {
                if vis.is_some_and(|v| !v.get())
                    || vis_local.is_some_and(|v| *v == Visibility::Hidden)
                    || volume.render_layers == RenderLayers::NONE
                    || volume.half_extents().is_none()
                {
                    continue;
                }
                let world_from_local =
                    poses.map_or_else(|| global.affine(), |p| p.resolve(entity, global));
                let det = world_from_local.matrix3.determinant();
                if !world_from_local.is_finite() || !det.is_finite() || det == 0.0 {
                    continue;
                }
                let inverse = world_from_local.inverse();
                let inv_det = inverse.matrix3.determinant();
                if !inverse.is_finite() || !inv_det.is_finite() || inv_det == 0.0 {
                    continue;
                }
                self.exclusions.push(CapturedExclusion {
                    volume: *volume,
                    inverse,
                    origin_exempt: is_origin_exempt(world, entity),
                });
            }
        }
        if self.hull_query.is_none() {
            self.hull_query = QueryState::try_new(world);
        }
        if let Some(hull_query) = &mut self.hull_query {
            hull_query.update_archetypes(world);
            for (entity, hull, global, vis, vis_local) in hull_query.iter_manual(world) {
                if vis.is_some_and(|v| !v.get())
                    || vis_local.is_some_and(|v| *v == Visibility::Hidden)
                    || hull.render_layers == RenderLayers::NONE
                {
                    continue;
                }
                let volume = hull.as_exclusion();
                if volume.half_extents().is_none() {
                    continue;
                }
                let entity_xform =
                    poses.map_or_else(|| global.affine(), |p| p.resolve(entity, global));
                let world_from_local = hull.world_transform(entity_xform);
                let det = world_from_local.matrix3.determinant();
                if !world_from_local.is_finite() || !det.is_finite() || det == 0.0 {
                    continue;
                }
                let inverse = world_from_local.inverse();
                let inv_det = inverse.matrix3.determinant();
                if !inverse.is_finite() || !inv_det.is_finite() || inv_det == 0.0 {
                    continue;
                }
                self.exclusions.push(CapturedExclusion {
                    volume,
                    inverse,
                    origin_exempt: is_origin_exempt(world, entity),
                });
            }
        }

        let frame = environment.current(elapsed);
        let freeze = freeze_potential(frame);
        if self.river_query.is_none() {
            self.river_query = QueryState::try_new(world);
        }
        if let Some(river_query) = &mut self.river_query {
            river_query.update_archetypes(world);
            self.channels
                .retain(|id, _| river_query.get_manual(world, *id).is_ok());
            for (id, river) in river_query.iter_manual(world) {
                if self
                    .channels
                    .get(&id)
                    .is_some_and(|c| c.river == *river && c.freeze == freeze)
                {
                    continue;
                }
                let mut field = HydrologyField3d::default();
                field.rebuild([river], [], frame);
                self.channels.insert(
                    id,
                    CachedRiverChannel {
                        river: river.clone(),
                        freeze,
                        field,
                    },
                );
            }
        } else {
            self.channels.clear();
        }
    }

    fn excluded_layers_at(&self, world_point: [f64; 3]) -> RenderLayers {
        let mut layers = RenderLayers::NONE;
        for ex in &self.exclusions {
            let local = if ex.origin_exempt {
                Vec3::new(
                    world_point[0] as f32,
                    world_point[1] as f32,
                    world_point[2] as f32,
                )
            } else {
                Vec3::new(
                    (world_point[0] - self.global_offset[0]) as f32,
                    (world_point[1] - self.global_offset[1]) as f32,
                    (world_point[2] - self.global_offset[2]) as f32,
                )
            };
            if ex.volume.contains_world_point(local, ex.inverse) {
                layers = layers.union(ex.volume.render_layers);
            }
        }
        layers
    }

    /// Evaluates the highest non-excluded water surface at `world_point` (`f64` absolute world).
    /// Returns `(surface_y_f64, optics, entity)` if water covers this horizontal location.
    fn sample_water_at(
        &mut self,
        world: &World,
        world_point: [f64; 3],
        view_layers: RenderLayers,
        sees: &impl Fn(Entity, RenderLayers) -> bool,
    ) -> Option<(f64, WaterOptics3d, Option<Entity>)> {
        let excluded = self.excluded_layers_at(world_point);
        let mut best: Option<(f64, WaterOptics3d, Option<Entity>)> = None;

        for idx in 0..self.bodies.len() {
            let body = self.bodies[idx];
            let water = body.water;
            if !sees(body.entity, water.render_layers) || water.render_layers.intersects(excluded) {
                continue;
            }
            let offset = if body.origin_exempt {
                [0.0; 3]
            } else {
                self.global_offset
            };
            let local = Vec3::new(
                (world_point[0] - offset[0]) as f32,
                (world_point[1] - offset[1]) as f32,
                (world_point[2] - offset[2]) as f32,
            );
            let placement = body.placement;
            if !water.infinite_ocean {
                let half = Vec3::new(
                    water.size.x * 0.5 + body.wave_envelope,
                    body.wave_envelope,
                    water.size.y * 0.5 + body.wave_envelope,
                );
                let extent = placement.matrix3.abs() * half + Vec3::splat(1e-4);
                let delta_x =
                    (world_point[0] - (f64::from(placement.translation.x) + offset[0])).abs();
                let delta_z =
                    (world_point[2] - (f64::from(placement.translation.z) + offset[2])).abs();
                if delta_x > f64::from(extent.x) || delta_z > f64::from(extent.z) {
                    continue;
                }
            }
            let (seconds, wind) = water.environment_inputs(self.environment, self.elapsed);
            let needs_prepare = self.evaluators.get(&body.entity).is_none_or(|cached| {
                cached.water != water || cached.placement != placement || cached.wind != wind
            });
            if needs_prepare {
                let Some(evaluator) = water.prepare_surface_with_options(
                    placement,
                    wind,
                    WaterSurfaceEvalOptions {
                        include_cascade_1: true,
                    },
                ) else {
                    continue;
                };
                self.evaluator_preparations = self.evaluator_preparations.saturating_add(1);
                self.evaluators.insert(
                    body.entity,
                    CachedWaterEvaluator {
                        water,
                        placement,
                        wind,
                        evaluator,
                    },
                );
            }
            let Some((xz, wave)) = self.evaluators[&body.entity]
                .evaluator
                .evaluate(Vec2::new(local.x, local.z), seconds)
            else {
                continue;
            };
            if !water.infinite_ocean && xz.abs().cmpgt(water.size * 0.5).any() {
                continue;
            }
            let surface_y = f64::from(wave.height) + offset[1];
            if best.is_none_or(|(y, _, _)| surface_y > y) {
                best = Some((
                    surface_y,
                    WaterOptics3d::from_water(&water),
                    Some(body.entity),
                ));
            }
        }

        let point_arr = world_point;
        let sample_river = |field: &HydrologyField3d| -> Option<f64> {
            let hit = field.sample_river(point_arr)?;
            let depth = hit.surface_y - point_arr[1];
            (hit.depth > 0.0 && depth <= f64::from(hit.depth)).then_some(hit.surface_y)
        };
        if self.channels.is_empty() {
            if let Some(field) = world.get_resource::<HydrologyField3d>() {
                let height = if field.river_bounds().is_none() {
                    (excluded.is_empty() && self.bodies.is_empty())
                        .then(|| field.sample(point_arr).map(|hit| hit.surface_y))
                        .flatten()
                } else {
                    field
                        .sample_river_filtered(point_arr, view_layers, excluded)
                        .and_then(|hit| {
                            let depth = hit.surface_y - point_arr[1];
                            (hit.depth > 0.0 && depth <= f64::from(hit.depth))
                                .then_some(hit.surface_y)
                        })
                };
                if let Some(surface_y) = height
                    && best.is_none_or(|(y, _, _)| surface_y > y)
                {
                    best = Some((surface_y, WaterOptics3d::RIVER_DEFAULT, None));
                }
            }
        } else {
            for (&id, channel) in &self.channels {
                let layers = channel.river.render_layers;
                if !sees(id, layers)
                    || layers.intersects(excluded)
                    || world
                        .get::<InheritedVisibility>(id)
                        .is_some_and(|v| !v.get())
                {
                    continue;
                }
                if let Some(surface_y) = sample_river(&channel.field)
                    && best.is_none_or(|(y, _, _)| surface_y > y)
                {
                    best = Some((surface_y, WaterOptics3d::RIVER_DEFAULT, Some(id)));
                }
            }
        }

        best
    }

    /// Probes the camera near plane against all visible water surfaces, rivers, and exclusions.
    /// Uses an O(1) conservative bound rejection when the camera is clearly dry, and evaluates
    /// a `16×4` signed heightfield across the near plane whenever straddling or submerged.
    pub fn probe_near_plane(
        &mut self,
        world: &World,
        view: WaterlineProbeView,
        sees: impl Fn(Entity, RenderLayers) -> bool,
    ) -> WaterlineProfile3d {
        let mut profile = WaterlineProfile3d {
            camera_pitch_factor: (1.0 - view.camera_forward.normalize_or(Vec3::NEG_Z).y.abs())
                .clamp(0.0, 1.0),
            ..Default::default()
        };
        if world
            .get::<PlanarReflectionGuard>(view.camera_entity)
            .is_some()
        {
            return profile;
        }
        let has_hydrology_water = world
            .get_resource::<HydrologyField3d>()
            .is_some_and(HydrologyField3d::has_water);
        if self.bodies.is_empty() && self.channels.is_empty() && !has_hydrology_water {
            return profile;
        }
        if !view.relative_clip_to_world.is_finite() || !view.relative_world_to_clip.is_finite() {
            return profile;
        }

        // Unproject the 4 near-plane corners and center in camera-relative coordinates
        // (reverse-Z near = 1.0) so large world coordinates (e.g. Y = 1e6, near = 0.02)
        // never suffer f32 ULP cancellation before adding the f64 camera origin.
        let unproject_relative_near = |ndc_x: f32, ndc_y: f32| -> Option<Vec3> {
            let p = view.relative_clip_to_world * Vec3::new(ndc_x, ndc_y, 1.0).extend(1.0);
            (p.w.is_finite() && p.w.abs() > 1e-7).then(|| p.truncate() / p.w)
        };
        let (Some(near_center_rel), Some(c00), Some(c10), Some(c01), Some(c11)) = (
            unproject_relative_near(0.0, 0.0),
            unproject_relative_near(-1.0, 1.0),
            unproject_relative_near(1.0, 1.0),
            unproject_relative_near(-1.0, -1.0),
            unproject_relative_near(1.0, -1.0),
        ) else {
            return profile;
        };

        let near_half_diag = [c00, c10, c01, c11]
            .into_iter()
            .map(|c| (c - near_center_rel).length())
            .fold(0.0f32, f32::max);
        if !near_half_diag.is_finite() {
            return profile;
        }
        profile.screen_up_dir = compute_screen_up_dir(view.relative_world_to_clip, near_center_rel);

        let cam_offset = if is_origin_exempt(world, view.camera_entity) {
            [0.0; 3]
        } else {
            self.global_offset
        };
        let eye_world = [
            f64::from(view.camera_world_pos.x) + cam_offset[0],
            f64::from(view.camera_world_pos.y) + cam_offset[1],
            f64::from(view.camera_world_pos.z) + cam_offset[2],
        ];
        let to_world = |rel_offset: Vec3| {
            [
                eye_world[0] + f64::from(rel_offset.x),
                eye_world[1] + f64::from(rel_offset.y),
                eye_world[2] + f64::from(rel_offset.z),
            ]
        };
        let near_center_world = to_world(near_center_rel);

        // O(1) conservative rejection before evaluating the 16x4 near-plane grid.
        let mut any_candidate = !self.channels.is_empty() || has_hydrology_water;
        if !any_candidate {
            let margin = f64::from(near_half_diag) + 0.25;
            for body in &self.bodies {
                if !sees(body.entity, body.water.render_layers) {
                    continue;
                }
                let body_offset = if body.origin_exempt {
                    [0.0; 3]
                } else {
                    self.global_offset
                };
                let body_origin = [
                    f64::from(body.placement.translation.x) + body_offset[0],
                    f64::from(body.placement.translation.y) + body_offset[1],
                    f64::from(body.placement.translation.z) + body_offset[2],
                ];
                let delta = [
                    near_center_world[0] - body_origin[0],
                    near_center_world[1] - body_origin[1],
                    near_center_world[2] - body_origin[2],
                ];
                if body.water.infinite_ocean {
                    let up = Vec3::from(body.placement.matrix3.y_axis).normalize_or(Vec3::Y);
                    let signed_dist = delta[0] * f64::from(up.x)
                        + delta[1] * f64::from(up.y)
                        + delta[2] * f64::from(up.z);
                    let wave_scale = f64::from(body.placement.matrix3.y_axis.length().max(1.0));
                    if signed_dist > f64::from(body.wave_envelope) * wave_scale + margin {
                        continue;
                    }
                } else {
                    let half = Vec3::new(
                        body.water.size.x * 0.5 + body.wave_envelope,
                        body.wave_envelope,
                        body.water.size.y * 0.5 + body.wave_envelope,
                    );
                    let extent = body.placement.matrix3.abs() * half + Vec3::splat(1e-4);
                    if delta[0].abs() > f64::from(extent.x) + margin
                        || delta[2].abs() > f64::from(extent.z) + margin
                        || delta[1] > f64::from(extent.y) + margin
                    {
                        continue;
                    }
                }
                any_candidate = true;
                break;
            }
        }
        if !any_candidate {
            return profile;
        }

        // Evaluate the 16x4 near-plane grid. Dry / uncovered samples use a bounded positive
        // sentinel (`DRY_SENTINEL`) paired with monotone Hermite interpolation so adjacent
        // positive dry samples can never overshoot into negative underwater values.
        const DRY_SENTINEL: f32 = 16.0;
        let mut any_wet = false;
        let mut any_dry = false;
        let mut min_phi = f32::INFINITY;
        let mut deepest_optics: Option<(WaterOptics3d, Option<Entity>, f64)> = None;

        for (iu, col) in profile.phi_grid.iter_mut().enumerate() {
            let u = iu as f32 / 15.0;
            let ndc_x = u * 2.0 - 1.0;
            for (iv, slot) in col.iter_mut().enumerate() {
                let v = iv as f32 / 3.0;
                let ndc_y = 1.0 - v * 2.0;
                let Some(rel_p) = unproject_relative_near(ndc_x, ndc_y) else {
                    *slot = DRY_SENTINEL;
                    any_dry = true;
                    continue;
                };
                let world_p = to_world(rel_p);
                let phi = if let Some((surface_y, optics, entity)) =
                    self.sample_water_at(world, world_p, view.render_layers, &sees)
                {
                    let signed = (world_p[1] - surface_y) as f32;
                    if signed.is_finite() {
                        if signed < min_phi {
                            min_phi = signed;
                            deepest_optics = Some((optics, entity, surface_y));
                        }
                        signed
                    } else {
                        DRY_SENTINEL
                    }
                } else {
                    DRY_SENTINEL
                };
                *slot = phi;
                if phi < 0.0 {
                    any_wet = true;
                } else {
                    any_dry = true;
                }
            }
        }

        // Probe exact eye position for independent `camera_depth` (eye-to-near segment)
        // and dominant water reference Y without ever overriding near-plane classification.
        let center_sample = self.sample_water_at(world, eye_world, view.render_layers, &sees);
        if let Some((surface_y, optics, entity)) = center_sample {
            let eye_phi = (eye_world[1] - surface_y) as f32;
            profile.center_phi = finite(eye_phi, 1.0);
            profile.camera_depth = (-profile.center_phi).max(0.0);
            profile.water_y_center = surface_y;
            profile.optics = optics;
            profile.water_entity = entity;
        } else if let Some((optics, entity, surface_y)) = deepest_optics {
            profile.center_phi = (eye_world[1] - surface_y) as f32;
            profile.camera_depth = 0.0;
            profile.water_y_center = surface_y;
            profile.optics = optics;
            profile.water_entity = entity;
        }

        // Determine Dry / Straddling / FullySubmerged strictly from the near-plane samples.
        if !any_wet {
            profile.state = SubmersionState3d::Dry;
            profile.max_submersion_depth = 0.0;
        } else if !any_dry {
            profile.state = SubmersionState3d::FullySubmerged;
            profile.max_submersion_depth = (-min_phi).max(profile.camera_depth);
        } else {
            profile.state = SubmersionState3d::Straddling;
            profile.max_submersion_depth = (-min_phi).max(profile.camera_depth);
        }

        profile
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::Quat;
    use nara_render_data::CameraProjection;
    use nara_scene::spatial::{OriginExempt, Transform};
    use std::f32::consts::{FRAC_PI_2, FRAC_PI_4, PI};

    fn make_probe(
        camera_entity: Entity,
        projection: CameraProjection,
        position: Vec3,
        rotation: Quat,
    ) -> WaterlineProbeView {
        let view_mat = Mat4::from_rotation_translation(rotation, position);
        let viewport = nara_render_frame::ViewportRect::new(0, 0, 1280, 720).unwrap();
        let mapping = projection.view_mapping(view_mat, viewport).unwrap();
        let forward = (rotation * Vec3::NEG_Z).normalize_or(Vec3::NEG_Z);
        WaterlineProbeView::from_mapping(
            camera_entity,
            mapping,
            position,
            forward,
            RenderLayers::DEFAULT,
        )
        .unwrap()
    }

    fn flat_water() -> Water3d {
        Water3d {
            infinite_ocean: true,
            wave_amplitude: 0.0,
            ..Default::default()
        }
    }

    #[test]
    fn water_lens_settings_schema_round_trip_and_validation() {
        let settings = WaterLensSettings3d::default()
            .with_meniscus_thickness_px(18.0)
            .with_wet_lens_duration_s(6.0)
            .with_center_clear_radius(0.35);
        settings.validate().unwrap();
        let encoded = settings.encode_component().unwrap();
        let decoded = WaterLensSettings3d::decode_component((&encoded).into()).unwrap();
        assert_eq!(decoded, settings);
        let schema = WaterLensSettings3d::type_schema().unwrap();
        schema.validate().unwrap();
        assert!(schema.supports_postcard());

        assert!(
            WaterLensSettings3d::default()
                .with_wet_lens_duration_s(0.0)
                .validate()
                .is_err()
        );
        assert!(
            WaterLensSettings3d::default()
                .with_meniscus_thickness_px(f32::NAN)
                .validate()
                .is_err()
        );
        assert!(
            WaterLensSettings3d::default()
                .with_center_clear_radius(1.5)
                .validate()
                .is_err()
        );
    }

    #[test]
    fn evaluator_classifies_dry_straddling_and_submerged_and_caches_evaluators() {
        let mut world = World::new();
        let cam = world.spawn_empty().id();
        world.spawn((
            flat_water(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
        let mut eval = CameraWaterlineEvaluator::default();
        let env = EnvironmentSnapshot3d::capture(&world);
        eval.capture(&world, env, 1.0);

        let proj = CameraProjection::Perspective {
            fov_y: 1.0,
            near: 0.2,
            far: Some(100.0),
        };
        let sees = |_: Entity, l: RenderLayers| l.intersects(RenderLayers::DEFAULT);

        // High dry camera triggers O(1) fast rejection -> 0 evaluator preparations.
        let dry = eval.probe_near_plane(
            &world,
            make_probe(cam, proj, Vec3::Y * 5.0, Quat::IDENTITY),
            sees,
        );
        assert_eq!(dry.state, SubmersionState3d::Dry);
        assert_eq!(eval.evaluator_preparations, 0);

        // Eye exactly on y = 0.0 straddles the near plane (top > 0, bottom < 0).
        let straddle = eval.probe_near_plane(
            &world,
            make_probe(cam, proj, Vec3::ZERO, Quat::IDENTITY),
            sees,
        );
        assert_eq!(straddle.state, SubmersionState3d::Straddling);
        assert!(straddle.evaluate_phi(Vec2::new(0.5, 0.0)) > 0.0);
        assert!(straddle.evaluate_phi(Vec2::new(0.5, 1.0)) < 0.0);
        assert!(straddle.evaluate_phi(Vec2::new(0.5, 0.5)).abs() < 1e-4);
        assert_eq!(eval.evaluator_preparations, 1);

        // Deeply submerged camera.
        let sub = eval.probe_near_plane(
            &world,
            make_probe(cam, proj, Vec3::Y * -3.0, Quat::IDENTITY),
            sees,
        );
        assert_eq!(sub.state, SubmersionState3d::FullySubmerged);
        assert!((sub.camera_depth - 3.0).abs() < 1e-4);
        assert_eq!(eval.evaluator_preparations, 1, "cached evaluator reused");
    }

    #[test]
    fn evaluator_handles_45_90_180_roll_and_orthographic_projection() {
        let mut world = World::new();
        let cam = world.spawn_empty().id();
        world.spawn((
            flat_water(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
        let mut eval = CameraWaterlineEvaluator::default();
        eval.capture(&world, EnvironmentSnapshot3d::capture(&world), 0.0);
        let sees = |_: Entity, l: RenderLayers| l.intersects(RenderLayers::DEFAULT);
        let proj = CameraProjection::Perspective {
            fov_y: 1.0,
            near: 0.25,
            far: Some(100.0),
        };

        // 45° roll: diagonal waterline across screen.
        let roll45 = eval.probe_near_plane(
            &world,
            make_probe(cam, proj, Vec3::ZERO, Quat::from_rotation_z(FRAC_PI_4)),
            sees,
        );
        assert_eq!(roll45.state, SubmersionState3d::Straddling);
        // Top-right and bottom-left have opposite signs under 45° roll.
        assert!(
            roll45.evaluate_phi(Vec2::new(0.95, 0.05)) * roll45.evaluate_phi(Vec2::new(0.05, 0.95))
                < 0.0
        );
        assert!(roll45.screen_up_dir.x.abs() > 0.4 && roll45.screen_up_dir.y.abs() > 0.4);

        // 90° roll: vertical waterline separating left and right halves.
        let roll90 = eval.probe_near_plane(
            &world,
            make_probe(cam, proj, Vec3::ZERO, Quat::from_rotation_z(FRAC_PI_2)),
            sees,
        );
        assert_eq!(roll90.state, SubmersionState3d::Straddling);
        assert!(
            roll90.evaluate_phi(Vec2::new(0.05, 0.5)) * roll90.evaluate_phi(Vec2::new(0.95, 0.5))
                < 0.0
        );
        assert!(roll90.screen_up_dir.x.abs() > 0.95);

        // 180° roll (upside-down): bottom of screen is air (+), top of screen is water (-).
        let roll180 = eval.probe_near_plane(
            &world,
            make_probe(cam, proj, Vec3::ZERO, Quat::from_rotation_z(PI)),
            sees,
        );
        assert_eq!(roll180.state, SubmersionState3d::Straddling);
        assert!(roll180.evaluate_phi(Vec2::new(0.5, 0.05)) < 0.0);
        assert!(roll180.evaluate_phi(Vec2::new(0.5, 0.95)) > 0.0);
        assert!(roll180.screen_up_dir.y > 0.95);

        // Orthographic projection straddling.
        let ortho = CameraProjection::Orthographic {
            zoom: 1.0,
            height: 2.0,
            near: 0.1,
            far: 50.0,
        };
        let ortho_res = eval.probe_near_plane(
            &world,
            make_probe(cam, ortho, Vec3::ZERO, Quat::IDENTITY),
            sees,
        );
        assert_eq!(ortho_res.state, SubmersionState3d::Straddling);
        assert!(ortho_res.evaluate_phi(Vec2::new(0.5, 0.0)) > 0.5);
        assert!(ortho_res.evaluate_phi(Vec2::new(0.5, 1.0)) < -0.5);
    }

    #[test]
    fn evaluator_respects_exclusions_planar_reflection_guard_and_origin_rebase() {
        let mut world = World::new();
        let cam = world.spawn_empty().id();
        let guard_cam = world.spawn(PlanarReflectionGuard).id();
        world.spawn((
            flat_water(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
        let ex_id = world
            .spawn((
                WaterExclusion3d {
                    shape: super::super::WaterExclusionShape3d::Box {
                        half_extents: Vec3::splat(4.0),
                    },
                    enabled: true,
                    render_layers: RenderLayers::ALL,
                },
                GlobalTransform::from(Transform::from_translation(Vec3::Y * -2.0)),
                InheritedVisibility::VISIBLE,
            ))
            .id();

        let proj = CameraProjection::Perspective {
            fov_y: 1.0,
            near: 0.2,
            far: Some(100.0),
        };
        let sees = |_: Entity, l: RenderLayers| l.intersects(RenderLayers::DEFAULT);
        let mut eval = CameraWaterlineEvaluator::default();
        eval.capture(&world, EnvironmentSnapshot3d::capture(&world), 0.0);

        // Inside exclusion box below water -> Dry!
        let inside_box = eval.probe_near_plane(
            &world,
            make_probe(cam, proj, Vec3::Y * -2.0, Quat::IDENTITY),
            sees,
        );
        assert_eq!(inside_box.state, SubmersionState3d::Dry);

        // PlanarReflectionGuard camera -> always Dry even outside exclusion!
        let guarded = eval.probe_near_plane(
            &world,
            make_probe(guard_cam, proj, Vec3::new(20.0, -2.0, 0.0), Quat::IDENTITY),
            sees,
        );
        assert_eq!(guarded.state, SubmersionState3d::Dry);

        // Origin rebase invariance at 1e6 offset + OriginExempt camera!
        world.despawn(ex_id);
        world.insert_resource(WorldOriginOffset3d {
            accumulated_offset: [1_000_000.0, 1_000_000.0, -500_000.0],
            ..Default::default()
        });
        let exempt_cam = world.spawn(OriginExempt).id();
        eval.capture(&world, EnvironmentSnapshot3d::capture(&world), 0.0);

        // Rebased camera at local -1.5 (world Y = 1e6 - 1.5) against rebased water at local 0 (world Y = 1e6).
        let rebased = eval.probe_near_plane(
            &world,
            make_probe(cam, proj, Vec3::Y * -1.5, Quat::IDENTITY),
            sees,
        );
        assert_eq!(rebased.state, SubmersionState3d::FullySubmerged);
        assert!((rebased.camera_depth - 1.5).abs() < 1e-3);

        // OriginExempt camera at absolute world Y = 1e6 - 1.5 sees the exact same 1.5 m depth!
        let exempt = eval.probe_near_plane(
            &world,
            make_probe(
                exempt_cam,
                proj,
                Vec3::new(1_000_000.0, 999_998.5, -500_000.0),
                Quat::IDENTITY,
            ),
            sees,
        );
        assert_eq!(exempt.state, SubmersionState3d::FullySubmerged);
        assert!((exempt.camera_depth - 1.5).abs() < 1e-2);
    }

    #[test]
    fn sub_ulp_1e6_straddling_45_and_90_roll_preserves_precision() {
        // P1-5: OriginExempt camera at Y = 1_000_000 with near = 0.02 (half-height ~0.0109m < 0.0625m f32 ULP).
        let mut world = World::new();
        let cam = world.spawn(OriginExempt).id();
        world.spawn((
            flat_water(),
            GlobalTransform::from(Transform::from_translation(Vec3::Y * 1_000_000.0)),
            OriginExempt,
            InheritedVisibility::VISIBLE,
        ));
        let proj = CameraProjection::Perspective {
            fov_y: 1.0,
            near: 0.02,
            far: Some(100.0),
        };
        let sees = |_: Entity, l: RenderLayers| l.intersects(RenderLayers::DEFAULT);
        let mut eval = CameraWaterlineEvaluator::default();
        eval.capture(&world, EnvironmentSnapshot3d::capture(&world), 0.0);

        for (roll, expected_up) in [
            (0.0f32, Vec2::new(0.0, -1.0)),
            (FRAC_PI_4, Vec2::new(FRAC_PI_4.sin(), -FRAC_PI_4.cos())),
            (FRAC_PI_2, Vec2::new(1.0, 0.0)),
        ] {
            let p = eval.probe_near_plane(
                &world,
                make_probe(
                    cam,
                    proj,
                    Vec3::Y * 1_000_000.0,
                    Quat::from_rotation_z(roll),
                ),
                sees,
            );
            assert_eq!(p.state, SubmersionState3d::Straddling, "roll={roll}");
            // Verify exact pixel-metric screen-up direction on the 1280x720 (16:9) viewport.
            let pixel_up = (p.screen_up_dir * Vec2::new(1280.0, 720.0)).normalize();
            assert!(
                pixel_up.dot(expected_up) > 0.999,
                "roll={roll} pixel_up={pixel_up:?} expected={expected_up:?}",
            );
        }
    }

    #[test]
    fn dry_near_plane_with_submerged_eye_never_forces_fully_submerged() {
        // P1-6: Flat water Y = 0, eye at Y = -0.02, near = 0.1, looking straight up (+Y).
        let mut world = World::new();
        let cam = world.spawn_empty().id();
        world.spawn((
            flat_water(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
        let proj = CameraProjection::Perspective {
            fov_y: 1.0,
            near: 0.1,
            far: Some(100.0),
        };
        let sees = |_: Entity, l: RenderLayers| l.intersects(RenderLayers::DEFAULT);
        let mut eval = CameraWaterlineEvaluator::default();
        eval.capture(&world, EnvironmentSnapshot3d::capture(&world), 0.0);

        let look_up = Quat::from_rotation_x(FRAC_PI_2);
        let p = eval.probe_near_plane(
            &world,
            make_probe(cam, proj, Vec3::Y * -0.02, look_up),
            sees,
        );
        assert_eq!(p.state, SubmersionState3d::Dry);
        assert!(
            p.camera_depth > 0.015,
            "camera_depth retained independently"
        );
        assert!(p.evaluate_phi(Vec2::splat(0.5)) > 0.0);
    }

    #[test]
    fn monotone_hermite_never_overshoots_dry_sentinel_into_negative_phi() {
        // P1-7: [1000.0, 0.02, 0.02, 0.02] and [1000.0, 0.02, 0.05, 0.08] must stay >= 0.02.
        let mut profile = WaterlineProfile3d {
            state: SubmersionState3d::Straddling,
            ..Default::default()
        };
        for r in 0..4 {
            profile.phi_grid[0][r] = 1000.0;
            for col in profile.phi_grid.iter_mut().skip(1) {
                col[r] = 0.02;
            }
        }
        for i in 0..=60 {
            let u = i as f32 / 60.0;
            let phi = profile.evaluate_phi(Vec2::new(u, 0.5));
            assert!(phi >= 0.019, "spurious overshoot at u={u}: phi={phi}");
        }
        assert!((monotone_hermite(1000.0, 0.02, 0.02, 0.02, 0.5) - 0.02).abs() < 1e-6);
        let v = monotone_hermite(1000.0, 0.02, 0.05, 0.08, 0.5);
        assert!(
            (0.02..=0.05).contains(&v),
            "expected monotone in [0.02, 0.05], got {v}"
        );
    }

    #[test]
    fn fast_reject_handles_tilted_finite_pool_and_empty_hydrology_field() {
        // P2-1: Tilted finite pool must not be falsely rejected, while empty HydrologyField3d
        // must not bypass fast-reject for a high-altitude FFT camera.
        let mut world = World::new();
        let cam = world.spawn_empty().id();
        world.insert_resource(HydrologyField3d::default());
        let tilted_pool = world
            .spawn((
                Water3d {
                    infinite_ocean: false,
                    size: Vec2::new(40.0, 40.0),
                    wave_amplitude: 0.0,
                    ..Default::default()
                },
                GlobalTransform::from(Transform::from_rotation(Quat::from_rotation_x(0.45))),
                InheritedVisibility::VISIBLE,
            ))
            .id();
        let proj = CameraProjection::Perspective {
            fov_y: 1.0,
            near: 0.2,
            far: Some(100.0),
        };
        let sees = |_: Entity, l: RenderLayers| l.intersects(RenderLayers::DEFAULT);
        let mut eval = CameraWaterlineEvaluator::default();
        eval.capture(&world, EnvironmentSnapshot3d::capture(&world), 0.0);

        // In right-handed coordinates, +0.45 rad X rotation lifts local (0, 0, -15) to world Y ~ +6.5m!
        // Eye at (0, +4.0, -15) is ABOVE translation.y=0 yet BELOW the tilted pool surface -> submerged!
        let under_tilted = eval.probe_near_plane(
            &world,
            make_probe(cam, proj, Vec3::new(0.0, 4.0, -15.0), Quat::IDENTITY),
            sees,
        );
        assert_eq!(under_tilted.state, SubmersionState3d::FullySubmerged);

        // Now despawn pool and spawn an FFT ocean + empty HydrologyField3d; high-altitude camera
        // must fast-reject with 0 surface evaluator preparations!
        world.despawn(tilted_pool);
        world.spawn((
            Water3d {
                infinite_ocean: true,
                wave_model: super::super::WaterWaveModel::FftSpectrum(Default::default()),
                ..Default::default()
            },
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
        let mut fresh = CameraWaterlineEvaluator::default();
        fresh.capture(&world, EnvironmentSnapshot3d::capture(&world), 0.0);
        let high = fresh.probe_near_plane(
            &world,
            make_probe(cam, proj, Vec3::Y * 500.0, Quat::IDENTITY),
            sees,
        );
        assert_eq!(high.state, SubmersionState3d::Dry);
        assert_eq!(
            fresh.evaluator_preparations(),
            0,
            "empty HydrologyField3d must not trigger FFT preparation at high altitude"
        );
    }

    #[test]
    fn water_lens_settings_validate_and_sanitized_agree_on_all_bounds() {
        // P2-2: Every boundary value accepted by validate() must be an exact identity under sanitized().
        let min_valid = WaterLensSettings3d {
            enabled: true,
            meniscus_enabled: true,
            meniscus_thickness_px: WaterLensSettings3d::MENISCUS_THICKNESS_RANGE.0,
            meniscus_refraction: WaterLensSettings3d::MENISCUS_REFRACTION_RANGE.0,
            meniscus_chromatic_aberration: WaterLensSettings3d::MENISCUS_CHROMATIC_RANGE.0,
            meniscus_lip_highlight: WaterLensSettings3d::MENISCUS_LIP_HIGHLIGHT_RANGE.0,
            wet_lens_enabled: true,
            wet_lens_intensity: WaterLensSettings3d::WET_LENS_INTENSITY_RANGE.0,
            wet_lens_duration_s: WaterLensSettings3d::WET_LENS_DURATION_RANGE.0,
            wet_lens_refraction: WaterLensSettings3d::WET_LENS_REFRACTION_RANGE.0,
            wet_lens_rivulet_speed: WaterLensSettings3d::WET_LENS_RIVULET_SPEED_RANGE.0,
            center_clear_radius: WaterLensSettings3d::CENTER_CLEAR_RADIUS_RANGE.0,
        };
        assert!(min_valid.validate().is_ok());
        assert_eq!(min_valid.sanitized(), min_valid);

        let max_valid = WaterLensSettings3d {
            enabled: true,
            meniscus_enabled: true,
            meniscus_thickness_px: WaterLensSettings3d::MENISCUS_THICKNESS_RANGE.1,
            meniscus_refraction: WaterLensSettings3d::MENISCUS_REFRACTION_RANGE.1,
            meniscus_chromatic_aberration: WaterLensSettings3d::MENISCUS_CHROMATIC_RANGE.1,
            meniscus_lip_highlight: WaterLensSettings3d::MENISCUS_LIP_HIGHLIGHT_RANGE.1,
            wet_lens_enabled: true,
            wet_lens_intensity: WaterLensSettings3d::WET_LENS_INTENSITY_RANGE.1,
            wet_lens_duration_s: WaterLensSettings3d::WET_LENS_DURATION_RANGE.1,
            wet_lens_refraction: WaterLensSettings3d::WET_LENS_REFRACTION_RANGE.1,
            wet_lens_rivulet_speed: WaterLensSettings3d::WET_LENS_RIVULET_SPEED_RANGE.1,
            center_clear_radius: WaterLensSettings3d::CENTER_CLEAR_RADIUS_RANGE.1,
        };
        assert!(max_valid.validate().is_ok());
        assert_eq!(max_valid.sanitized(), max_valid);

        // Values above sanitized bounds must now be rejected by validate().
        for bad in [
            WaterLensSettings3d::default().with_meniscus_thickness_px(100.0),
            WaterLensSettings3d::default().with_wet_lens_duration_s(90.0),
            WaterLensSettings3d::default().with_wet_lens_duration_s(0.1),
            WaterLensSettings3d::default().with_wet_lens_rivulet_speed(10.0),
        ] {
            assert!(
                bad.validate().is_err(),
                "expected validation failure for {bad:?}"
            );
        }
    }

    #[test]
    fn evaluator_excludes_camera_inside_hull_profile_below_waterline() {
        let mut world = World::new();
        let cam = world.spawn_empty().id();
        world.spawn((
            flat_water(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
        let hull = HullProfile3d {
            half_length: 6.0,
            half_beam: 2.5,
            keel_y: -3.0,
            deck_y: 1.0,
            bow_power: 2.0,
            stern_power: 2.0,
            transom_ratio: 0.7,
            wall_inset: 0.15,
            local_offset: Vec3::new(2.0, 0.0, 0.0),
            yaw_offset: FRAC_PI_2,
            exclude_interior: true,
            enabled: true,
            render_layers: RenderLayers::ALL,
            ..Default::default()
        };
        let vessel = world
            .spawn((
                hull,
                GlobalTransform::from(Transform::from_translation(Vec3::new(10.0, 0.0, 0.0))),
                InheritedVisibility::VISIBLE,
                Visibility::Visible,
            ))
            .id();

        let proj = CameraProjection::Perspective {
            fov_y: 1.0,
            near: 0.15,
            far: Some(100.0),
        };
        let sees = |_: Entity, l: RenderLayers| l.intersects(RenderLayers::DEFAULT);
        let mut eval = CameraWaterlineEvaluator::default();
        eval.capture(&world, EnvironmentSnapshot3d::capture(&world), 0.0);

        // Midship cockpit sits at world (12.0, -1.0, 0.0), well below external waterline y = 0.
        let inside = eval.probe_near_plane(
            &world,
            make_probe(cam, proj, Vec3::new(12.0, -1.0, 0.0), Quat::IDENTITY),
            sees,
        );
        assert_eq!(
            inside.state,
            SubmersionState3d::Dry,
            "camera inside HullProfile3d cockpit below waterline must evaluate Dry"
        );

        // Outside the vessel at the same depth is FullySubmerged.
        let outside = eval.probe_near_plane(
            &world,
            make_probe(cam, proj, Vec3::new(30.0, -1.0, 0.0), Quat::IDENTITY),
            sees,
        );
        assert_eq!(outside.state, SubmersionState3d::FullySubmerged);

        // Disabling exclude_interior or hiding the vessel removes the dry pocket.
        world
            .get_mut::<HullProfile3d>(vessel)
            .unwrap()
            .exclude_interior = false;
        eval.capture(&world, EnvironmentSnapshot3d::capture(&world), 0.0);
        let no_exclude = eval.probe_near_plane(
            &world,
            make_probe(cam, proj, Vec3::new(12.0, -1.0, 0.0), Quat::IDENTITY),
            sees,
        );
        assert_eq!(no_exclude.state, SubmersionState3d::FullySubmerged);

        world
            .get_mut::<HullProfile3d>(vessel)
            .unwrap()
            .exclude_interior = true;
        *world.get_mut::<Visibility>(vessel).unwrap() = Visibility::Hidden;
        eval.capture(&world, EnvironmentSnapshot3d::capture(&world), 0.0);
        let hidden = eval.probe_near_plane(
            &world,
            make_probe(cam, proj, Vec3::new(12.0, -1.0, 0.0), Quat::IDENTITY),
            sees,
        );
        assert_eq!(hidden.state, SubmersionState3d::FullySubmerged);
    }

    #[test]
    fn screen_up_dir_never_flips_at_tiny_near_plane_and_steep_downward_pitch() {
        let mut world = World::new();
        let cam = world.spawn_empty().id();
        world.spawn((
            flat_water(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
        let mut eval = CameraWaterlineEvaluator::default();
        eval.capture(&world, EnvironmentSnapshot3d::capture(&world), 0.0);
        let sees = |_: Entity, l: RenderLayers| l.intersects(RenderLayers::DEFAULT);

        for (near, pitch_deg) in [(0.001f32, -80.0f32), (0.0005, -85.0), (0.001, 80.0)] {
            let proj = CameraProjection::Perspective {
                fov_y: 1.0,
                near,
                far: Some(100.0),
            };
            let rot = Quat::from_rotation_x(pitch_deg.to_radians());
            let profile =
                eval.probe_near_plane(&world, make_probe(cam, proj, Vec3::Y * -0.5, rot), sees);
            assert!(
                profile.screen_up_dir.y < -0.99 && profile.screen_up_dir.x.abs() < 1e-4,
                "near={near} pitch={pitch_deg}deg flipped screen_up_dir={:?}",
                profile.screen_up_dir
            );
        }

        // Combined tiny near + -80 deg pitch + 45 deg roll keeps consistent +X/-Y upward quadrant.
        let proj = CameraProjection::Perspective {
            fov_y: 1.0,
            near: 0.001,
            far: Some(100.0),
        };
        let rot =
            Quat::from_rotation_x((-80.0_f32).to_radians()) * Quat::from_rotation_z(FRAC_PI_4);
        let rolled =
            eval.probe_near_plane(&world, make_probe(cam, proj, Vec3::Y * -0.5, rot), sees);
        assert!(
            rolled.screen_up_dir.x > 0.3 && rolled.screen_up_dir.y < -0.3,
            "tiny near pitched + rolled screen_up_dir={:?}",
            rolled.screen_up_dir
        );
    }

    #[test]
    fn filtered_river_query_matches_layer_and_exclusion_semantics_without_cloning() {
        use crate::RiverControlPoint3d;
        let make_river = |layers: RenderLayers, height: f32| River3d {
            points: vec![
                RiverControlPoint3d {
                    position: Vec3::new(0.0, height, -10.0),
                    half_width: 4.0,
                    bed_depth: 2.0,
                    flow_speed: 1.0,
                    rapids: 0.0,
                    shoreline_ice_bias: 0.0,
                    ..Default::default()
                },
                RiverControlPoint3d {
                    position: Vec3::new(0.0, height, 10.0),
                    half_width: 4.0,
                    bed_depth: 2.0,
                    flow_speed: 1.0,
                    rapids: 0.0,
                    shoreline_ice_bias: 0.0,
                    ..Default::default()
                },
            ],
            render_layers: layers,
            ..Default::default()
        };

        let mut field = HydrologyField3d::default();
        field.rebuild(
            [
                &make_river(RenderLayers::layer(1), 1.0),
                &make_river(RenderLayers::layer(2), 0.0),
                &make_river(RenderLayers::layer(3).union(RenderLayers::layer(4)), -0.5),
            ],
            [],
            Default::default(),
        );
        // Add an internal field exclusion covering layer 1 only (inside |x|,|y|,|z| <= 2).
        field.set_exclusions(
            [0.0; 3],
            [(
                WaterExclusion3d {
                    shape: super::super::WaterExclusionShape3d::Box {
                        half_extents: Vec3::splat(2.0),
                    },
                    enabled: true,
                    render_layers: RenderLayers::layer(1),
                },
                Affine3A::IDENTITY,
            )],
        );

        let pt = [0.0, -0.25, 0.0];
        // Layer 1 is excluded by field's internal exclusion -> None for layer 1 camera.
        assert!(
            field
                .sample_river_filtered(pt, RenderLayers::layer(1), RenderLayers::NONE)
                .is_none()
        );
        // Layer 2 sees the layer-2 river at y = 0.0 (not layer 1!).
        let hit2 = field
            .sample_river_filtered(pt, RenderLayers::layer(2), RenderLayers::NONE)
            .expect("layer 2 river visible");
        assert!((hit2.surface_y - 0.0).abs() < 1e-6);
        // Excluding layer 2 hides the layer-2 river cleanly.
        assert!(
            field
                .sample_river_filtered(pt, RenderLayers::layer(2), RenderLayers::layer(2))
                .is_none()
        );
        // Layer 3 camera sees the multi-layer (layer 3 | layer 4) river (previously broken by
        // putting !view_layers into excluded, which wrongly masked out layer 4!).
        let hit3 = field
            .sample_river_filtered(pt, RenderLayers::layer(3), RenderLayers::NONE)
            .expect("multi-layer (3|4) river visible to layer 3 camera");
        assert!((hit3.surface_y - (-0.5)).abs() < 1e-6);
        // Outside the layer-1 exclusion box (z = 5.0), layer 1 is visible again!
        let hit1_outside = field
            .sample_river_filtered([0.0, 0.0, 5.0], RenderLayers::layer(1), RenderLayers::NONE)
            .expect("layer 1 river visible outside exclusion box");
        assert!((hit1_outside.surface_y - 1.0).abs() < 1e-6);

        // Verify CameraWaterlineEvaluator uses filtered river query end-to-end with HydrologyField3d.
        let mut world = World::new();
        let cam = world.spawn_empty().id();
        world.insert_resource(field);
        let proj = CameraProjection::Perspective {
            fov_y: 1.0,
            near: 0.1,
            far: Some(50.0),
        };
        let mut probe_view = make_probe(cam, proj, Vec3::new(0.0, -0.4, 0.0), Quat::IDENTITY);
        probe_view.render_layers = RenderLayers::layer(2);
        let mut eval = CameraWaterlineEvaluator::default();
        eval.capture(&world, EnvironmentSnapshot3d::capture(&world), 0.0);
        let sub = eval.probe_near_plane(&world, probe_view, |_, l| {
            l.intersects(RenderLayers::layer(2))
        });
        assert_eq!(sub.state, SubmersionState3d::FullySubmerged);
        assert!((sub.water_y_center - 0.0).abs() < 1e-5);
    }

    #[test]
    fn hull_exclusion_capture_matches_hydrology_determinant_and_extents_contract() {
        let mut world = World::new();
        let cam = world.spawn_empty().id();
        world.spawn((
            Water3d {
                infinite_ocean: true,
                wave_amplitude: 0.0,
                ..Default::default()
            },
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
        // Large scaled hull whose inverse determinant is ~1e-9 (< 1e-7) yet finite and non-zero,
        // plus sub-0.05 half_beam that `as_exclusion().half_extents()` still admits.
        world.spawn((
            super::super::HullProfile3d {
                half_length: 0.04,
                half_beam: 0.04,
                keel_y: -0.02,
                deck_y: 0.02,
                wall_inset: 0.001,
                exclude_interior: true,
                enabled: true,
                ..Default::default()
            },
            GlobalTransform::from(nara_scene::spatial::Transform::from_scale(Vec3::splat(
                1000.0,
            ))),
            InheritedVisibility::VISIBLE,
            Visibility::Visible,
        ));
        let proj = CameraProjection::Perspective {
            fov_y: 1.0,
            near: 0.1,
            far: Some(50.0),
        };
        let probe_view = make_probe(cam, proj, Vec3::new(0.0, -5.0, 0.0), Quat::IDENTITY);
        let mut eval = CameraWaterlineEvaluator::default();
        eval.capture(&world, EnvironmentSnapshot3d::capture(&world), 0.0);
        let profile = eval.probe_near_plane(&world, probe_view, |_, _| true);
        assert_eq!(
            profile.state,
            SubmersionState3d::Dry,
            "large-scale HullProfile3d with finite non-zero det/inv_det must exclude water matching hydrology/mod.rs"
        );
    }
}
