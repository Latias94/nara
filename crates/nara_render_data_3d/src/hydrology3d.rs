//! Authored rivers and CPU water fields shared by simulation and rendering.

use std::sync::Arc;

use nara_core::{Affine3A, Color, Vec2, Vec3};
use nara_ecs::{Component, Resource};
use nara_reflect::{Schema, SchemaValue};
use nara_scene::{EnvironmentFrame3d, WorldWind3d};

use crate::sanitize::{clamp_finite, nonneg_finite};
use crate::world3d::horizontal;

mod proximity;
pub use proximity::WaterProximitySample;

const SUBDIVISIONS: usize = 16;
const GRID_SIDE: usize = 32;
// Bound index amplification even for rivers folded back over the entire grid.
const MAX_LOCAL_CELLS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct RiverControlPoint3d {
    /// World-space center of the water surface.
    pub position: Vec3,
    pub half_width: f32,
    pub bed_depth: f32,
    pub flow_speed: f32,
    pub rapids: f32,
    pub shoreline_ice_bias: f32,
    pub tint: Color,
    pub clarity: f32,
}

impl Default for RiverControlPoint3d {
    fn default() -> Self {
        Self {
            position: Vec3::ZERO,
            half_width: 2.0,
            bed_depth: 0.8,
            flow_speed: 1.0,
            rapids: 0.25,
            shoreline_ice_bias: 0.5,
            tint: Color::rgb(0.04, 0.34, 0.28),
            clarity: 0.75,
        }
    }
}

/// Control points are absolute world positions. A river has no local transform requirement.
#[derive(Clone, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.River3d",
    version = 1,
    group = "World",
    default,
    authoring_initial
)]
pub struct River3d {
    pub points: Vec<RiverControlPoint3d>,
    pub render_layers: nara_render_data::RenderLayers,
    /// Keeps the river in CPU and GPU hydrology fields while omitting its visual ribbon mesh
    /// (for example where a planar-reflected [`crate::Water3d`] basin covers the same reach).
    #[schema(default)]
    pub hydrology_only: bool,
}

impl Default for River3d {
    fn default() -> Self {
        let start = RiverControlPoint3d::default();
        Self {
            points: vec![
                start,
                RiverControlPoint3d {
                    position: Vec3::Z * 8.0,
                    ..start
                },
            ],
            render_layers: nara_render_data::RenderLayers::DEFAULT,
            hydrology_only: false,
        }
    }
}

impl River3d {
    /// Samples a clamped Catmull–Rom spline. The parameter advances one unit per control span.
    pub fn sample(&self, parameter: f32) -> Option<RiverControlPoint3d> {
        self.sample_relative(parameter, Vec3::ZERO)
    }

    fn sample_relative(&self, parameter: f32, anchor: Vec3) -> Option<RiverControlPoint3d> {
        if self.points.len() < 2 || !parameter.is_finite() {
            return None;
        }
        let last = self.points.len() - 1;
        let parameter = parameter.clamp(0.0, last as f32);
        let i = (parameter as usize).min(last - 1);
        let t = parameter - i as f32;
        let a = self.points[i.saturating_sub(1)];
        let b = self.points[i];
        let c = self.points[i + 1];
        let d = self.points[(i + 2).min(last)];
        let base = b.position.as_dvec3();
        let [before, next, after] = [a, c, d].map(|point| point.position.as_dvec3() - base);
        let u = f64::from(t);
        let offset = 0.5
            * u
            * ((next - before)
                + u * (2.0 * before + 4.0 * next - after + u * (after - before - 3.0 * next)));
        let position = (base - anchor.as_dvec3() + offset).as_vec3();
        let lerp = |x: f32, y: f32| x * (1.0 - t) + y * t;
        let point = RiverControlPoint3d {
            position,
            half_width: lerp(b.half_width, c.half_width),
            bed_depth: lerp(b.bed_depth, c.bed_depth),
            flow_speed: lerp(b.flow_speed, c.flow_speed),
            rapids: lerp(b.rapids, c.rapids),
            shoreline_ice_bias: lerp(b.shoreline_ice_bias, c.shoreline_ice_bias),
            tint: Color::rgb(
                lerp(b.tint.r, c.tint.r),
                lerp(b.tint.g, c.tint.g),
                lerp(b.tint.b, c.tint.b),
            ),
            clarity: lerp(b.clarity, c.clarity),
        };
        (position.is_finite()
            && [
                point.half_width,
                point.bed_depth,
                point.flow_speed,
                point.rapids,
                point.shoreline_ice_bias,
                point.clarity,
                point.tint.r,
                point.tint.g,
                point.tint.b,
            ]
            .into_iter()
            .all(f32::is_finite))
        .then_some(point)
    }

    /// Samples the river cross sections in absolute world coordinates.
    pub fn stations(&self) -> Option<Vec<RiverControlPoint3d>> {
        self.stations_relative(Vec3::ZERO)
    }

    /// Returns the absolute anchor and cross sections relative to that anchor.
    /// Use these stations to preserve narrow channels at large world coordinates.
    pub fn local_stations(&self) -> Option<([f64; 3], Vec<RiverControlPoint3d>)> {
        let anchor = self.points.first()?.position;
        Some((
            anchor.as_dvec3().to_array(),
            self.stations_relative(anchor)?,
        ))
    }

    fn stations_relative(&self, anchor: Vec3) -> Option<Vec<RiverControlPoint3d>> {
        let count = self.station_count()?;
        let mut stations = Vec::new();
        stations.try_reserve_exact(count).ok()?;
        for i in 0..count {
            stations.push(self.sample_relative(i as f32 / SUBDIVISIONS as f32, anchor)?);
        }
        Some(stations)
    }

    fn station_count(&self) -> Option<usize> {
        let spans = self.points.len().checked_sub(1)?;
        if spans == 0 {
            return None;
        }
        spans.checked_mul(SUBDIVISIONS)?.checked_add(1)
    }
}

/// Continuous water animation clock in unwrapped radians.
#[derive(Clone, Copy, Debug, Default, PartialEq, Resource)]
pub struct WaterPhase3d {
    pub flow: f64,
    pub ripple: f64,
}

#[cfg(feature = "runtime")]
impl nara_app::FixedResourceCheckpoint for WaterPhase3d {
    const KEY: &'static str = "nara.WaterPhase3d";
    fn optional() -> bool {
        true
    }
    fn capture(
        &self,
        _: &nara_ecs::World,
    ) -> Result<nara_app::FixedCapturedResource, nara_app::FixedCheckpointError> {
        Ok(crate::capture_resource(*self))
    }
    fn encode(&self, _: &nara_ecs::World, out: &mut nara_app::FixedBytes<'_>) {
        self.encode_phase(out);
    }
}

impl WaterPhase3d {
    #[cfg(feature = "runtime")]
    fn encode_phase(&self, out: &mut nara_app::FixedBytes<'_>) {
        out.f64(self.flow);
        out.f64(self.ripple);
    }

    pub fn advance(&mut self, seconds: f64, flow_rate: f64, ripple_rate: f64) {
        if seconds.is_finite() && seconds > 0.0 && flow_rate.is_finite() && ripple_rate.is_finite()
        {
            let flow = self.flow + seconds * flow_rate;
            let ripple = self.ripple + seconds * ripple_rate;
            if flow.is_finite() && ripple.is_finite() {
                *self = Self { flow, ripple };
            }
        }
    }

    pub fn advance_environment(&mut self, seconds: f64, frame: EnvironmentFrame3d) {
        let chill = f64::from(freeze_potential(frame));
        self.advance(seconds, 1.0 - 0.65 * chill, 1.7 - 1.15 * chill);
    }
}

pub fn freeze_potential(frame: EnvironmentFrame3d) -> f32 {
    clamp_finite(-frame.temperature_c / 12.0, 0.0, 1.0)
        * clamp_finite(frame.surface_targets.frost, 0.0, 1.0)
}

/// Canonical world-space water surface evaluation shared by hydrology fields, buoyancy physics,
/// and CPU water samplers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaterSample3d {
    /// World-space Y elevation of the water surface.
    pub surface_y: f64,
    /// Upward-facing unit surface normal in world space.
    pub normal: Vec3,
    /// World-space 3D surface velocity (m/s), combining wave orbital velocity and river/ambient current.
    pub velocity: Vec3,
    /// Water column depth below the surface at this horizontal position (m).
    pub depth: f32,
    /// Distance to the bank in meters, positive inside the channel (`f32::INFINITY` for infinite ocean).
    pub bank_distance: f32,
    /// Surface ice thickness in meters (`0.0` when unfrozen).
    pub ice_thickness: f32,
    /// Breaking-crest or rapids foam coverage in `[0.0, 1.0]`.
    pub foam: f32,
}

impl Default for WaterSample3d {
    fn default() -> Self {
        Self {
            surface_y: 0.0,
            normal: Vec3::Y,
            velocity: Vec3::ZERO,
            depth: 0.0,
            bank_distance: 0.0,
            ice_thickness: 0.0,
            foam: 0.0,
        }
    }
}

impl WaterSample3d {
    pub const SOLID_ICE_THICKNESS: f32 = 0.08;
    pub const ICE_FREEBOARD_RATIO: f32 = 0.1;

    /// Returns `true` when `world_y` is at or below the water surface.
    #[must_use]
    pub fn is_submerged(self, world_y: f64) -> bool {
        world_y.is_finite() && self.surface_y.is_finite() && world_y <= self.surface_y
    }

    /// Vertical submersion depth below the surface (`(surface_y - world_y).max(0.0)`).
    #[must_use]
    pub fn submersion(self, world_y: f64) -> f64 {
        if world_y.is_finite() && self.surface_y.is_finite() {
            (self.surface_y - world_y).max(0.0)
        } else {
            0.0
        }
    }

    /// Returns `true` when the surface ice crust is thick enough to support solid loads.
    #[must_use]
    pub fn is_solid_ice(self) -> bool {
        self.ice_thickness.is_finite() && self.ice_thickness >= Self::SOLID_ICE_THICKNESS
    }

    /// Horizontal `(x, z)` velocity component.
    #[must_use]
    pub fn horizontal_velocity(self) -> Vec2 {
        Vec2::new(self.velocity.x, self.velocity.z)
    }

    /// Fraction of the animated surface displacement retained through the ice.
    #[must_use]
    pub fn wave_transmission(self) -> f32 {
        1.0 - (self.ice_thickness / 0.18).clamp(0.0, 1.0)
    }

    pub fn apply_freeze(&mut self, potential: f32, bias: f32) {
        let potential = clamp_finite(potential, 0.0, 1.0);
        let bias = clamp_finite(bias, 0.0, 1.0);
        self.depth = nonneg_finite(self.depth);
        if !self.velocity.is_finite() {
            self.velocity = Vec3::ZERO;
        }
        let stillness = (1.0 - self.horizontal_velocity().length() / 1.2).clamp(0.0, 1.0);
        let shallow = (1.0 - self.depth / 0.85).clamp(0.0, 1.0);
        let cold = potential * stillness * shallow * (0.7 + 0.3 * bias);
        let ice_coverage = ((cold - 0.15) / 0.55).clamp(0.0, 1.0);
        self.ice_thickness = (0.22 * ice_coverage).min(self.depth);
        self.velocity *= (1.0 - 0.6 * potential) * (1.0 - ice_coverage);
        self.foam = clamp_finite(self.foam, 0.0, 1.0) * (1.0 - ice_coverage);
    }
}

fn heightfield_slope_xz(normal: Vec3) -> Vec2 {
    let unit = if normal.is_finite() {
        let u = normal.normalize_or(Vec3::Y);
        if u.y < 0.0 { -u } else { u }
    } else {
        Vec3::Y
    };
    let ny = unit.y.max(1.0e-4);
    Vec2::new(unit.x / ny, unit.z / ny)
}

/// Composes a local heightfield perturbation (such as ripples or wakes) onto a base water sample,
/// summing heights, velocities, and exact heightfield gradients `(nx/ny, nz/ny)`.
#[must_use]
pub fn compose_water_sample(base: WaterSample3d, local: WaterSample3d) -> WaterSample3d {
    let slope = heightfield_slope_xz(base.normal) + heightfield_slope_xz(local.normal);
    let normal = Vec3::new(slope.x, 1.0, slope.y).normalize_or(Vec3::Y);
    WaterSample3d {
        surface_y: base.surface_y + local.surface_y,
        normal,
        velocity: base.velocity + local.velocity,
        depth: (nonneg_finite(base.depth) + local.depth).max(0.0),
        bank_distance: base.bank_distance,
        ice_thickness: nonneg_finite(base.ice_thickness).max(nonneg_finite(local.ice_thickness)),
        foam: clamp_finite(
            clamp_finite(base.foam, 0.0, 1.0) + clamp_finite(local.foam, 0.0, 1.0),
            0.0,
            1.0,
        ),
    }
}

/// Computes world-space bank clearance for a finite water body (`f32::INFINITY` for infinite
/// ocean), returning `None` when outside the footprint or when the transform is horizontally
/// singular. Shared by [`PreparedHydrologyWaterBody3d`] and `WaterSurfaceSampler3d`.
#[must_use]
pub fn finite_water_bank_distance(
    water: &crate::Water3d,
    world_from_local: Affine3A,
    local_xz: Vec2,
) -> Option<f32> {
    if water.infinite_ocean {
        return Some(f32::INFINITY);
    }
    let distance = water.size.abs() * 0.5 - local_xz.abs();
    let x = horizontal(world_from_local.transform_vector3(Vec3::X));
    let z = horizontal(world_from_local.transform_vector3(Vec3::Z));
    let axes = Vec2::new(z.length(), x.length());
    if !axes.is_finite() || axes.min_element() <= 0.0 {
        return None;
    }
    let width_scale = x.perp_dot(z).abs() / axes;
    if !width_scale.is_finite() || width_scale.min_element() <= 0.0 {
        return None;
    }
    let bank = (distance * width_scale).min_element();
    (bank.is_finite() && bank >= 0.0).then_some(bank)
}

/// Parabolic cross-section attenuation profile (`1 - (across / half_width)^2`) shared by
/// [`HydrologyField3d`] and `WaterSurfaceSampler3d` for river depth and flow velocity.
#[must_use]
pub fn river_channel_profile(across: f32, half_width: f32) -> f32 {
    if !across.is_finite() || !half_width.is_finite() || half_width <= 0.0 {
        return 0.0;
    }
    let frac = (across / half_width.max(0.01)).clamp(0.0, 1.0);
    (1.0 - frac * frac).max(0.0)
}

pub trait WaterSurfaceQuery {
    fn sample_water(&self, world: [f64; 3]) -> Option<WaterSample3d>;
}

#[derive(Clone, Copy, Debug)]
pub struct HydrologyWaterBody3d {
    pub water: crate::Water3d,
    pub world_from_local: Affine3A,
    pub origin_offset: [f64; 3],
    pub seconds: f64,
    pub wind: Option<WorldWind3d>,
}

impl WaterSurfaceQuery for HydrologyWaterBody3d {
    fn sample_water(&self, world: [f64; 3]) -> Option<WaterSample3d> {
        self.evaluate(world)
    }
}

impl HydrologyWaterBody3d {
    fn mean_bounds(&self) -> [[f64; 2]; 2] {
        if self.water.infinite_ocean {
            return [[f64::NEG_INFINITY; 2], [f64::INFINITY; 2]];
        }
        let transform = self.world_from_local;
        let half = self.water.size.abs() * 0.5;
        let center = horizontal(transform.translation.into());
        let radius = horizontal(transform.transform_vector3(Vec3::X)).abs() * half.x
            + horizontal(transform.transform_vector3(Vec3::Z)).abs() * half.y;
        // Cover rounding when evaluate_wave converts the rebased query to f32.
        let radius = radius + (center.abs() + radius) * (8.0 * f32::EPSILON);
        [center - radius, center + radius].map(|p| {
            [
                self.origin_offset[0] + f64::from(p.x),
                self.origin_offset[2] + f64::from(p.y),
            ]
        })
    }

    /// Uses the authored water column without displacement or orbital velocity.
    pub fn calm(self) -> Self {
        Self {
            water: crate::Water3d {
                wave_model: crate::WaterWaveModel::Gerstner,
                wave_amplitude: 0.0,
                ..self.water
            },
            seconds: 0.0,
            wind: None,
            ..self
        }
    }

    /// Prepare this body once for repeated physics probes. The public input stays Copy.
    pub fn prepare(mut self) -> Option<PreparedHydrologyWaterBody3d> {
        // Bounds and bank distances use the same unsigned footprint.
        self.water.size = self.water.size.abs();
        if !self.water.has_surface()
            || !self.seconds.is_finite()
            || !self.origin_offset.into_iter().all(f64::is_finite)
        {
            return None;
        }
        Some(PreparedHydrologyWaterBody3d {
            surface: self
                .water
                .prepare_surface(self.world_from_local, self.wind)?,
            body: self,
            bounds: self.mean_bounds(),
        })
    }

    pub fn evaluate(&self, world: [f64; 3]) -> Option<WaterSample3d> {
        self.prepare()?.evaluate(world)
    }
}

#[derive(Clone, Debug)]
pub struct PreparedHydrologyWaterBody3d {
    body: HydrologyWaterBody3d,
    surface: crate::WaterSurfaceEvaluator,
    bounds: [[f64; 2]; 2],
}

impl WaterSurfaceQuery for PreparedHydrologyWaterBody3d {
    fn sample_water(&self, world: [f64; 3]) -> Option<WaterSample3d> {
        self.evaluate(world)
    }
}

impl PreparedHydrologyWaterBody3d {
    fn sample_frozen(&self, world: [f64; 3], potential: f32) -> Option<WaterSample3d> {
        let frozen = (potential > 0.0)
            .then(|| {
                let mut mean = self.body.calm().sample_water(world)?;
                mean.apply_freeze(potential, 0.5);
                (mean.ice_thickness > 0.0).then_some(mean)
            })
            .flatten();
        let Some(mut sample) = frozen else {
            return self.evaluate(world).map(|mut sample| {
                let horiz = 1.0 - 0.6 * potential;
                sample.velocity.x *= horiz;
                sample.velocity.z *= horiz;
                sample
            });
        };
        let transmission = sample.wave_transmission();
        if let Some((_, wave)) = self.evaluate_wave(world) {
            let animated_y = f64::from(wave.height) + self.body.origin_offset[1];
            sample.surface_y += (animated_y - sample.surface_y) * f64::from(transmission);
            let wave_normal = if wave.normal.y < 0.0 {
                -wave.normal
            } else {
                wave.normal
            }
            .normalize_or(Vec3::Y);
            sample.normal = sample
                .normal
                .lerp(wave_normal, transmission)
                .normalize_or(Vec3::Y);
            let horiz_scale = (1.0 - 0.6 * potential) * transmission;
            sample.velocity.x += wave.velocity.x * horiz_scale;
            sample.velocity.y += wave.velocity.y * transmission;
            sample.velocity.z += wave.velocity.z * horiz_scale;
            sample.foam = (sample.foam + wave.foam * transmission).clamp(0.0, 1.0);
        }
        sample.surface_y +=
            f64::from(sample.ice_thickness) * f64::from(WaterSample3d::ICE_FREEBOARD_RATIO);
        Some(sample)
    }

    /// Evaluates exact wave geometry, normal, 3D orbital velocity, and foam for this body.
    pub fn evaluate(&self, world: [f64; 3]) -> Option<WaterSample3d> {
        let (local, wave) = self.evaluate_wave(world)?;
        let surface_y = f64::from(wave.height) + self.body.origin_offset[1];
        if !surface_y.is_finite() {
            return None;
        }
        let bank = finite_water_bank_distance(&self.body.water, self.body.world_from_local, local)?;
        let normal = if wave.normal.y < 0.0 {
            -wave.normal
        } else {
            wave.normal
        }
        .normalize_or(Vec3::Y);
        Some(WaterSample3d {
            surface_y,
            normal,
            velocity: wave.velocity,
            depth: if self.body.water.infinite_ocean {
                64.0
            } else {
                bank.clamp(0.0, 4.0)
            },
            bank_distance: bank,
            ice_thickness: 0.0,
            foam: clamp_finite(wave.foam, 0.0, 1.0),
        })
    }
    fn evaluate_wave(&self, world: [f64; 3]) -> Option<(Vec2, crate::WaterSurfaceSample)> {
        if !world.into_iter().all(f64::is_finite) {
            return None;
        }
        let [x, _, z] = self.body.origin_offset;
        let xz = Vec2::new((world[0] - x) as f32, (world[2] - z) as f32);
        self.surface.evaluate(xz, self.body.seconds)
    }
}

/// Submitted vs applied count when a bounded 3D world budget trims overflow candidates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorldBudgetCount3d {
    /// Eligible candidates evaluated before enforcing the budget cap.
    pub submitted: usize,
    /// Candidates retained after enforcing the budget cap.
    pub applied: usize,
}

impl WorldBudgetCount3d {
    #[must_use]
    pub const fn new(submitted: usize, applied: usize) -> Self {
        Self { submitted, applied }
    }

    #[must_use]
    pub const fn dropped(self) -> usize {
        self.submitted.saturating_sub(self.applied)
    }

    pub fn record(&mut self, submitted: usize, applied: usize) {
        self.submitted = self.submitted.saturating_add(submitted);
        self.applied = self.applied.saturating_add(applied);
    }
}

/// Published CPU snapshot of a localized [`crate::ShallowWaterDomain3d`] for canonical
/// [`WaterSample3d`] queries inside [`HydrologyField3d`].
#[derive(Clone, Debug)]
pub struct HydrologyShallowWater3d {
    pub world_from_local: Affine3A,
    pub local_from_world: Affine3A,
    pub origin_offset: [f64; 3],
    pub size: Vec2,
    pub resolution: u32,
    pub dry_epsilon: f32,
    pub render_layers: nara_render_data::RenderLayers,
    /// Bed elevations `B[z * resolution + x]` in domain-local Y (meters).
    pub bed: Arc<[f32]>,
    /// Conservative state `[h, hu, hv, foam]` per cell `[z * resolution + x]`.
    pub state: Arc<[[f32; 4]]>,
}

/// Canonical Kurganov–Petrova velocity desingularization shared by CPU shallow-water solvers
/// and [`HydrologyShallowWater3d`]:
/// `u = sqrt(2) * h * hu / sqrt(h^4 + max(h^4, eps^4))` (clamped cleanly for stability).
#[must_use]
pub fn kp_velocity_from_momentum(h: f32, hu: f32, hv: f32, dry_epsilon: f32) -> Vec2 {
    let eps = if dry_epsilon.is_finite() {
        dry_epsilon.max(1.0e-5)
    } else {
        0.002
    };
    if !h.is_finite() || h <= eps || !hu.is_finite() || !hv.is_finite() {
        return Vec2::ZERO;
    }
    let h4 = h * h * h * h;
    let eps4 = eps * eps * eps * eps;
    let denom = (h4 + h4.max(eps4)).sqrt().max(1.0e-12);
    let inv_h = std::f32::consts::SQRT_2 * h / denom;
    let vx = hu * inv_h;
    let vz = hv * inv_h;
    let speed = vx.hypot(vz);
    const MAX_SPEED: f32 = 64.0;
    if speed > MAX_SPEED {
        let scale = MAX_SPEED / speed;
        Vec2::new(vx * scale, vz * scale)
    } else {
        Vec2::new(vx, vz)
    }
}

impl HydrologyShallowWater3d {
    /// Bilinearly samples wet cells in this shallow-water domain at absolute `world` coordinates.
    #[must_use]
    pub fn sample_water(&self, world: [f64; 3]) -> Option<WaterSample3d> {
        let n = self.resolution as usize;
        if n < 2
            || self.bed.len() != n * n
            || self.state.len() != n * n
            || !self.size.is_finite()
            || self.size.min_element() <= 0.0
            || !world.into_iter().all(f64::is_finite)
        {
            return None;
        }
        let rel = Vec3::new(
            (world[0] - self.origin_offset[0]) as f32,
            (world[1] - self.origin_offset[1]) as f32,
            (world[2] - self.origin_offset[2]) as f32,
        );
        let local = self.local_from_world.transform_point3(rel);
        let u = local.x / self.size.x + 0.5;
        let v = local.z / self.size.y + 0.5;
        if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
            return None;
        }
        let eps = self.dry_epsilon.max(1.0e-5);
        let fx = (u * n as f32 - 0.5).clamp(0.0, (n - 1) as f32);
        let fz = (v * n as f32 - 0.5).clamp(0.0, (n - 1) as f32);
        let x0 = (fx.floor() as usize).min(n - 1);
        let z0 = (fz.floor() as usize).min(n - 1);
        let x1 = (x0 + 1).min(n - 1);
        let z1 = (z0 + 1).min(n - 1);
        let tx = fx - x0 as f32;
        let tz = fz - z0 as f32;

        let mut sum_w = 0.0_f32;
        let mut sum_eta = 0.0_f32;
        let mut sum_h = 0.0_f32;
        let mut sum_vx = 0.0_f32;
        let mut sum_vz = 0.0_f32;
        let mut sum_foam = 0.0_f32;
        let corners = [
            (x0, z0, (1.0 - tx) * (1.0 - tz)),
            (x1, z0, tx * (1.0 - tz)),
            (x0, z1, (1.0 - tx) * tz),
            (x1, z1, tx * tz),
        ];
        for (cx, cz, w) in corners {
            let idx = cz * n + cx;
            let s = self.state[idx];
            if s[0] > eps && s[0].is_finite() && self.bed[idx].is_finite() {
                let h = s[0];
                let eta = self.bed[idx] + h;
                let vel = kp_velocity_from_momentum(h, s[1], s[2], eps);
                sum_w += w;
                sum_eta += w * eta;
                sum_h += w * h;
                sum_vx += w * vel.x;
                sum_vz += w * vel.y;
                sum_foam += w * s[3];
            }
        }
        if sum_w <= 1.0e-4 {
            return None;
        }
        let inv_w = sum_w.recip();
        let eta_local = sum_eta * inv_w;
        let depth_local = (sum_h * inv_w).max(0.0);
        let local_vel = Vec3::new(sum_vx * inv_w, 0.0, sum_vz * inv_w);
        let dx = self.size.x / n as f32;
        let dz = self.size.y / n as f32;
        let wet_stage = |ix: usize, iz: usize| -> Option<f32> {
            let idx = iz * n + ix;
            let h = self.state[idx][0];
            let b = self.bed[idx];
            (h > eps && h.is_finite() && b.is_finite()).then_some(b + h)
        };
        let xm = x0.saturating_sub(1);
        let xp = (x0 + 1).min(n - 1);
        let zm = z0.saturating_sub(1);
        let zp = (z0 + 1).min(n - 1);
        let wx_m = wet_stage(xm, z0);
        let wx_p = wet_stage(xp, z0);
        let span_x = if wx_p.is_some() {
            (xp - x0) as f32
        } else {
            0.0
        } + if wx_m.is_some() {
            (x0 - xm) as f32
        } else {
            0.0
        };
        let deta_dx = if span_x > 0.0 {
            (wx_p.unwrap_or(eta_local) - wx_m.unwrap_or(eta_local)) / (span_x * dx)
        } else {
            0.0
        };
        let wz_m = wet_stage(x0, zm);
        let wz_p = wet_stage(x0, zp);
        let span_z = if wz_p.is_some() {
            (zp - z0) as f32
        } else {
            0.0
        } + if wz_m.is_some() {
            (z0 - zm) as f32
        } else {
            0.0
        };
        let deta_dz = if span_z > 0.0 {
            (wz_p.unwrap_or(eta_local) - wz_m.unwrap_or(eta_local)) / (span_z * dz)
        } else {
            0.0
        };
        let local_normal = Vec3::new(-deta_dx, 1.0, -deta_dz).normalize_or(Vec3::Y);
        let world_surface = self
            .world_from_local
            .transform_point3(Vec3::new(local.x, eta_local, local.z));
        let world_vel = self.world_from_local.transform_vector3(local_vel);
        let normal_matrix = nara_core::Mat3::from(self.local_from_world.matrix3).transpose();
        let mut world_normal = normal_matrix.mul_vec3(local_normal).normalize_or(Vec3::Y);
        if world_normal.y < 0.0 {
            world_normal = -world_normal;
        }
        let scale_x = self.world_from_local.matrix3.x_axis.length().max(1.0e-5);
        let scale_y = self.world_from_local.matrix3.y_axis.length().max(1.0e-5);
        let scale_z = self.world_from_local.matrix3.z_axis.length().max(1.0e-5);
        let bank_x = (0.5 * self.size.x - local.x.abs()).max(0.0) * scale_x;
        let bank_z = (0.5 * self.size.y - local.z.abs()).max(0.0) * scale_z;
        Some(WaterSample3d {
            surface_y: self.origin_offset[1] + f64::from(world_surface.y),
            normal: world_normal,
            velocity: world_vel,
            depth: depth_local * scale_y,
            bank_distance: bank_x.min(bank_z),
            ice_thickness: 0.0,
            foam: clamp_finite(sum_foam * inv_w, 0.0, 1.0),
        })
    }
}

/// XZ grid of channel candidates. Queries evaluate the channel at the requested coordinates.
#[derive(Clone, Debug, Default, Resource)]
pub struct HydrologyField3d {
    segments: Vec<RiverSegment>,
    anchors: Vec<[f64; 3]>,
    river_layers: nara_render_data::RenderLayers,
    bodies: Vec<PreparedHydrologyWaterBody3d>,
    static_bodies: Vec<HydrologyWaterBody3d>,
    shallow_domains: Vec<HydrologyShallowWater3d>,
    exclusions: Vec<(crate::WaterExclusion3d, Affine3A)>,
    exclusion_stats: WorldBudgetCount3d,
    exclusion_origin: [f64; 3],
    channel_layers: Vec<nara_render_data::RenderLayers>,
    index: Option<RiverIndex>,
    min: [f64; 2],
    max: [f64; 2],
    resolution: usize,
    potential: f32,
}

impl HydrologyField3d {
    pub fn rebuild<'a>(
        &mut self,
        rivers: impl IntoIterator<Item = &'a River3d>,
        bodies: impl IntoIterator<Item = HydrologyWaterBody3d>,
        frame: EnvironmentFrame3d,
    ) {
        self.exclusions.clear();
        self.exclusion_stats = WorldBudgetCount3d::default();
        self.channel_layers.clear();
        self.segments.clear();
        self.anchors.clear();
        self.river_layers = nara_render_data::RenderLayers::NONE;
        self.bodies.clear();
        self.static_bodies.clear();
        for body in bodies {
            let mut mean = body.calm();
            mean.water.size = mean.water.size.abs();
            if mean.water.has_surface() && mean.origin_offset.into_iter().all(f64::is_finite) {
                self.static_bodies.push(mean);
            }
            self.bodies.extend(body.prepare());
        }
        self.potential = freeze_potential(frame);
        self.min = [f64::INFINITY; 2];
        self.max = [f64::NEG_INFINITY; 2];
        for river in rivers {
            let Some(count) = river.station_count() else {
                continue;
            };
            if self.segments.try_reserve(count - 1).is_err()
                || self.anchors.try_reserve(1).is_err()
                || self.channel_layers.try_reserve(1).is_err()
            {
                continue;
            }
            let Some((anchor, points)) = river.local_stations() else {
                continue;
            };
            let first_segment = self.segments.len();
            for pair in points.windows(2) {
                if let Some(segment) = RiverSegment::new([pair[0], pair[1]], self.anchors.len()) {
                    let [min, max] = segment.world_bounds(anchor);
                    for (axis, (min, max)) in min.into_iter().zip(max).enumerate() {
                        self.min[axis] = self.min[axis].min(min);
                        self.max[axis] = self.max[axis].max(max);
                    }
                    self.segments.push(segment);
                }
            }
            if self.segments.len() > first_segment {
                self.anchors.push(anchor);
                self.channel_layers.push(river.render_layers);
                self.river_layers = self.river_layers.union(river.render_layers);
            }
        }
        self.resolution = if self.segments.is_empty() {
            0
        } else {
            GRID_SIDE
        };
        if self.segments.capacity() > self.segments.len().saturating_mul(4) {
            self.segments.shrink_to_fit();
        }
        let index = self.index.take().unwrap_or_default();
        self.index = index.build(self);
    }

    /// Replace the exclusions after rebuilding. Each inverse maps rebased world space to local.
    pub fn set_exclusions(
        &mut self,
        origin_offset: [f64; 3],
        exclusions: impl IntoIterator<Item = (crate::WaterExclusion3d, Affine3A)>,
    ) {
        self.exclusion_origin = origin_offset;
        self.exclusions.clear();
        self.exclusions.extend(exclusions);
        self.exclusion_stats =
            WorldBudgetCount3d::new(self.exclusions.len(), self.exclusions.len());
    }

    /// Replace the exclusions while preserving submitted/applied overflow diagnostics.
    pub fn set_exclusions_with_stats(
        &mut self,
        origin_offset: [f64; 3],
        exclusions: impl IntoIterator<Item = (crate::WaterExclusion3d, Affine3A)>,
        stats: WorldBudgetCount3d,
    ) {
        self.exclusion_origin = origin_offset;
        self.exclusions.clear();
        self.exclusions.extend(exclusions);
        self.exclusion_stats = stats;
    }

    /// Submitted vs applied exclusion volume counts from the latest rebuild.
    #[must_use]
    pub const fn exclusion_stats(&self) -> WorldBudgetCount3d {
        self.exclusion_stats
    }

    fn excluded_layers(&self, world: [f64; 3]) -> nara_render_data::RenderLayers {
        if self.exclusions.is_empty() {
            return nara_render_data::RenderLayers::NONE;
        }
        let point = Vec3::from_array(std::array::from_fn(|i| {
            (world[i] - self.exclusion_origin[i]) as f32
        }));
        self.exclusions
            .iter()
            .filter(|(volume, inverse)| volume.contains_world_point(point, *inverse))
            .fold(
                nara_render_data::RenderLayers::NONE,
                |layers, (volume, _)| layers.union(volume.render_layers),
            )
    }

    /// Whether an active volume covers this absolute point on any layer.
    pub fn is_excluded(&self, world: [f64; 3]) -> bool {
        self.excluded_layers(world) != nara_render_data::RenderLayers::NONE
    }

    /// Highest non-excluded surface at this absolute world point.
    pub fn sample(&self, world: [f64; 3]) -> Option<WaterSample3d> {
        self.sample_water(world)
    }

    /// Absolute XZ bounds of the indexed river channels.
    pub fn river_bounds(&self) -> Option<[[f64; 2]; 2]> {
        (self.resolution != 0).then_some([self.min, self.max])
    }

    /// True when the field contains any indexed river channels or prepared water bodies.
    #[must_use]
    pub fn has_water(&self) -> bool {
        self.resolution != 0 || !self.bodies.is_empty()
    }

    pub fn river_render_layers(&self) -> nara_render_data::RenderLayers {
        self.river_layers
    }

    fn cell(&self, point: [f64; 2]) -> [usize; 2] {
        std::array::from_fn(|axis| {
            let fraction = (point[axis] - self.min[axis]) / (self.max[axis] - self.min[axis]);
            ((fraction * self.resolution as f64) as usize).min(self.resolution - 1)
        })
    }

    pub fn sample_river(&self, world: [f64; 3]) -> Option<WaterSample3d> {
        if !world.into_iter().all(f64::is_finite) {
            return None;
        }
        self.frozen_channel(
            world,
            nara_render_data::RenderLayers::ALL,
            self.excluded_layers(world),
        )
    }

    /// Samples the nearest river channel at `world` visible on `visible_layers` and not excluded
    /// by either this field's own exclusion volumes or `extra_excluded`, with zero allocations.
    #[must_use]
    pub fn sample_river_filtered(
        &self,
        world: [f64; 3],
        visible_layers: nara_render_data::RenderLayers,
        extra_excluded: nara_render_data::RenderLayers,
    ) -> Option<WaterSample3d> {
        if !world.into_iter().all(f64::is_finite) || !self.river_layers.intersects(visible_layers) {
            return None;
        }
        let excluded = self.excluded_layers(world).union(extra_excluded);
        self.frozen_channel(world, visible_layers, excluded)
    }

    fn frozen_channel(
        &self,
        world: [f64; 3],
        visible: nara_render_data::RenderLayers,
        excluded: nara_render_data::RenderLayers,
    ) -> Option<WaterSample3d> {
        let mut sample = self.sample_channel(world, visible, excluded)?;
        sample.surface_y +=
            f64::from(sample.ice_thickness) * f64::from(WaterSample3d::ICE_FREEBOARD_RATIO);
        Some(sample)
    }

    fn sample_channel(
        &self,
        world: [f64; 3],
        visible: nara_render_data::RenderLayers,
        excluded: nara_render_data::RenderLayers,
    ) -> Option<WaterSample3d> {
        let point = [world[0], world[2]];
        if self.resolution == 0 || !(0..2).all(|i| (self.min[i]..=self.max[i]).contains(&point[i]))
        {
            return None;
        }
        let [x, z] = self.cell(point);
        let Some(index) = &self.index else {
            return self.nearest(world, visible, excluded, 0..self.segments.len());
        };
        let cell = &index.cells[z * self.resolution + x];
        self.nearest(
            world,
            visible,
            excluded,
            cell.iter().chain(&index.overflow).copied(),
        )
    }

    fn nearest(
        &self,
        world: [f64; 3],
        visible: nara_render_data::RenderLayers,
        excluded: nara_render_data::RenderLayers,
        candidates: impl Iterator<Item = usize>,
    ) -> Option<WaterSample3d> {
        let point = [world[0], world[2]];
        let mut nearest: Option<(f32, usize, WaterSample3d)> = None;
        for index in candidates {
            let segment = self.segments[index];
            let layers = self.channel_layers[segment.river];
            if !layers.intersects(visible) || layers.intersects(excluded) {
                continue;
            }
            let [anchor_x, anchor_y, anchor_z] = self.anchors[segment.river];
            let point = Vec2::new((point[0] - anchor_x) as f32, (point[1] - anchor_z) as f32);
            let [a, b] = segment.points;
            let offset = point - horizontal(a.position);
            let along = offset.dot(segment.dir);
            let past_end = offset - segment.delta;
            // Outside a segment's strip, only accept the rounded join with its neighbor.
            // The first and last stations have no neighbor beyond their flat caps.
            let inside_start = along >= 0.0
                || self.segments[..index].last().is_some_and(|previous| {
                    previous.river == segment.river && offset.dot(previous.dir) >= 0.0
                });
            let inside_end = past_end.dot(segment.dir) <= 0.0
                || self.segments.get(index + 1).is_some_and(|next| {
                    next.river == segment.river && past_end.dot(next.dir) <= 0.0
                });
            if !inside_start || !inside_end {
                continue;
            }
            let t = (along * segment.inv_len).clamp(0.0, 1.0);
            let distance = (offset - t * segment.delta).length();
            let lerp = |a: f32, b: f32| (1.0 - t) * a + t * b;
            let width = lerp(a.half_width, b.half_width).max(0.01);
            if !distance.is_finite()
                || distance > width
                || nearest.is_some_and(|(best, ordinal, _)| (distance, index) >= (best, ordinal))
            {
                continue;
            }
            let profile = river_channel_profile(distance, width);
            let surface_y = anchor_y
                + f64::from(a.position.y)
                + f64::from(t) * (f64::from(b.position.y) - f64::from(a.position.y));
            let tangent = (b.position - a.position)
                .try_normalize()
                .unwrap_or(Vec3::new(segment.dir.x, 0.0, segment.dir.y));
            let side = Vec3::new(-tangent.z, 0.0, tangent.x).normalize_or(Vec3::X);
            let mut normal = side.cross(tangent).normalize_or(Vec3::Y);
            if normal.y < 0.0 {
                normal = -normal;
            }
            let mut sample = WaterSample3d {
                surface_y,
                normal,
                velocity: tangent * (lerp(a.flow_speed, b.flow_speed) * profile),
                depth: lerp(a.bed_depth, b.bed_depth).max(0.0) * profile,
                bank_distance: width - distance,
                ice_thickness: 0.0,
                foam: clamp_finite(lerp(a.rapids, b.rapids), 0.0, 1.0),
            };
            sample.apply_freeze(
                self.potential,
                lerp(a.shoreline_ice_bias, b.shoreline_ice_bias),
            );
            nearest = Some((distance, index, sample));
        }
        nearest.map(|(_, _, sample)| sample)
    }

    /// Replaces active CPU shallow-water domains composed into [`Self::sample_water`].
    pub fn set_shallow_domains(
        &mut self,
        domains: impl IntoIterator<Item = HydrologyShallowWater3d>,
    ) {
        self.shallow_domains.clear();
        self.shallow_domains.extend(domains);
    }

    fn sample_shallow_domains(
        &self,
        world: [f64; 3],
        excluded: nara_render_data::RenderLayers,
    ) -> Option<WaterSample3d> {
        self.shallow_domains
            .iter()
            .filter(|domain| !domain.render_layers.intersects(excluded))
            .filter_map(|domain| domain.sample_water(world))
            .max_by(|a, b| a.surface_y.total_cmp(&b.surface_y))
    }

    /// Evaluates the calm column used to construct the renderer's hydrology field.
    pub fn sample_mean_water(&self, world: [f64; 3]) -> Option<WaterSample3d> {
        if !world.into_iter().all(f64::is_finite) {
            return None;
        }
        let excluded = self.excluded_layers(world);
        self.bodies
            .iter()
            .filter(|body| !body.body.water.render_layers.intersects(excluded))
            .filter_map(|body| {
                let [min, max] = body.bounds;
                if world[0] < min[0] || world[0] > max[0] || world[2] < min[1] || world[2] > max[1]
                {
                    return None;
                }
                let mut sample = body.body.calm().sample_water(world)?;
                sample.apply_freeze(self.potential, 0.5);
                Some(sample)
            })
            .chain(self.sample_channel(world, nara_render_data::RenderLayers::ALL, excluded))
            .chain(self.sample_shallow_domains(world, excluded))
            .max_by(|a, b| a.surface_y.total_cmp(&b.surface_y))
    }
}

impl WaterSurfaceQuery for HydrologyField3d {
    fn sample_water(&self, world: [f64; 3]) -> Option<WaterSample3d> {
        if !world.into_iter().all(f64::is_finite) {
            return None;
        }
        let excluded = self.excluded_layers(world);
        let base = self
            .bodies
            .iter()
            .filter(|body| !body.body.water.render_layers.intersects(excluded))
            .filter_map(|body| body.sample_frozen(world, self.potential))
            .chain(self.frozen_channel(world, nara_render_data::RenderLayers::ALL, excluded))
            .max_by(|a, b| a.surface_y.total_cmp(&b.surface_y));
        let shallow = self.sample_shallow_domains(world, excluded);
        match (base, shallow) {
            (Some(b), Some(s)) if s.surface_y > b.surface_y => Some(s),
            (Some(b), Some(_)) | (Some(b), None) => Some(b),
            (None, Some(s)) => Some(s),
            (None, None) => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct RiverSegment {
    points: [RiverControlPoint3d; 2],
    river: usize,
    delta: Vec2,
    dir: Vec2,
    inv_len: f32,
    min: Vec2,
    max: Vec2,
}

impl RiverSegment {
    fn world_bounds(self, [x, _, z]: [f64; 3]) -> [[f64; 2]; 2] {
        [self.min, self.max].map(|point| [x + f64::from(point.x), z + f64::from(point.y)])
    }

    fn new(points: [RiverControlPoint3d; 2], river: usize) -> Option<Self> {
        let [a, b] = points;
        let (start, end) = (horizontal(a.position), horizontal(b.position));
        let delta = end - start;
        let len_squared = delta.length_squared();
        if !len_squared.is_finite() || len_squared <= 1.0e-12 {
            return None;
        }
        let inv_len = len_squared.sqrt().recip();
        let pad = a.half_width.max(b.half_width).max(0.01);
        let min = start.min(end) - pad;
        let max = start.max(end) + pad;
        (min.is_finite() && max.is_finite()).then_some(Self {
            points,
            river,
            delta,
            dir: delta * inv_len,
            inv_len,
            min,
            max,
        })
    }
}

#[derive(Clone, Debug, Default)]
struct RiverIndex {
    cells: Vec<Vec<usize>>,
    overflow: Vec<usize>,
}

impl RiverIndex {
    // Preflight exact bucket lengths. A failed allocation falls back to a direct scan.
    fn build(mut self, field: &HydrologyField3d) -> Option<Self> {
        let side = field.resolution;
        let cells = side.checked_mul(side)?;
        field.segments.len().checked_mul(MAX_LOCAL_CELLS)?;
        let mut counts = [0usize; GRID_SIDE * GRID_SIDE + 1];
        let buckets = |segment: &RiverSegment| {
            let [min, max] = segment.world_bounds(field.anchors[segment.river]);
            let [x0, z0] = field.cell(min);
            let [x1, z1] = field.cell(max);
            // Both dimensions are bounded by GRID_SIDE. The last bucket is global.
            let wide = (x1 - x0 + 1) * (z1 - z0 + 1) > MAX_LOCAL_CELLS;
            let local = (z0..=z1).flat_map(move |z| (x0..=x1).map(move |x| z * side + x));
            local
                .take(if wide { 0 } else { MAX_LOCAL_CELLS })
                .chain(wide.then_some(cells))
        };
        for segment in &field.segments {
            for bucket in buckets(segment) {
                counts[bucket] += 1;
            }
        }
        self.cells
            .try_reserve_exact(cells.saturating_sub(self.cells.len()))
            .ok()?;
        self.cells.resize_with(cells, Vec::new);
        for (bucket, count) in self
            .cells
            .iter_mut()
            .chain([&mut self.overflow])
            .zip(counts)
        {
            bucket.clear();
            if bucket.capacity() > count.saturating_mul(4) {
                *bucket = Vec::new();
            }
            bucket.try_reserve_exact(count).ok()?;
        }
        for (index, segment) in field.segments.iter().enumerate() {
            for bucket in buckets(segment) {
                self.cells
                    .get_mut(bucket)
                    .unwrap_or(&mut self.overflow)
                    .push(index);
            }
        }
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folded_wide_river_has_linear_storage_and_matches_direct_scan() {
        let river = River3d {
            points: (0..=8192)
                .map(|i| RiverControlPoint3d {
                    position: Vec3::new((i % 2) as f32, (i % 5) as f32, (i % 3) as f32),
                    half_width: 100.0,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let mut field = HydrologyField3d::default();
        field.rebuild([&river], [], EnvironmentFrame3d::default());
        let index = field.index.as_ref().unwrap();
        assert_eq!(index.overflow.len(), 8192 * SUBDIVISIONS);
        assert_eq!(index.cells.iter().map(Vec::capacity).sum::<usize>(), 0);
        assert_eq!(index.overflow.capacity(), index.overflow.len());
        for world in [[0.0; 3], [0.5, 0.0, 1.0], [-12.0, 1.0, 5.0], [110.0; 3]] {
            let excluded = field.excluded_layers(world);
            assert_eq!(
                field.sample_channel(world, nara_render_data::RenderLayers::ALL, excluded),
                field.nearest(
                    world,
                    nara_render_data::RenderLayers::ALL,
                    excluded,
                    0..field.segments.len()
                )
            );
        }
        field.rebuild([&River3d::default()], [], EnvironmentFrame3d::default());
        assert!(field.index.unwrap().overflow.capacity() <= SUBDIVISIONS);
    }

    #[test]
    fn mixed_buckets_preserve_source_order_for_equal_distances() {
        let mut wide = River3d::default();
        for point in &mut wide.points {
            point.half_width = 100.0;
            point.position.y = 1.0;
        }
        let narrow = River3d::default();
        let mut field = HydrologyField3d::default();
        for rivers in [[&wide, &narrow], [&narrow, &wide]] {
            field.rebuild(rivers, [], EnvironmentFrame3d::default());
            let index = field.index.as_ref().unwrap();
            assert_eq!(index.overflow.len(), SUBDIVISIONS);
            assert!(index.cells.iter().any(|cell| !cell.is_empty()));
            let point = [0.0, 0.0, 4.0];
            let expected = field.nearest(
                point,
                nara_render_data::RenderLayers::ALL,
                field.excluded_layers(point),
                0..field.segments.len(),
            );
            assert_eq!(field.sample_river(point), expected);
            assert_eq!(
                expected.unwrap().surface_y,
                f64::from(rivers[0].points[0].position.y)
            );
        }
    }

    #[test]
    fn freeze_and_phase_reject_nonfinite_inputs_and_overflow() {
        let mut phase = WaterPhase3d::default();
        phase.advance(f64::MAX, 1.0, 2.0);
        assert_eq!(phase, WaterPhase3d::default());
        let mut sample = WaterSample3d {
            velocity: Vec3::X,
            depth: 2.0,
            ..Default::default()
        };
        sample.apply_freeze(10.0, f32::NAN);
        assert!(sample.velocity.x > 0.0 && sample.ice_thickness.is_finite());
    }

    #[test]
    fn compose_water_sample_preserves_exact_slope_additivity() {
        // h_base(x, z) = 0.25 x - 0.15 z -> normal proportional to (-0.25, 1, 0.15)
        // h_local(x, z) = -0.10 x + 0.35 z -> normal proportional to (0.10, 1, -0.35)
        // h_sum(x, z) = 0.15 x + 0.20 z -> normal proportional to (-0.15, 1, -0.20)
        let base = WaterSample3d {
            surface_y: 4.5,
            normal: Vec3::new(-0.25, 1.0, 0.15).normalize(),
            velocity: Vec3::new(1.2, -0.3, 0.4),
            depth: 2.0,
            bank_distance: 3.5,
            ice_thickness: 0.02,
            foam: 0.3,
        };
        let local = WaterSample3d {
            surface_y: 0.25,
            normal: Vec3::new(0.10, 1.0, -0.35).normalize(),
            velocity: Vec3::new(-0.2, 0.5, 0.6),
            depth: 0.0,
            bank_distance: 0.0,
            ice_thickness: 0.0,
            foam: 0.4,
        };
        let composed = compose_water_sample(base, local);
        let expected_normal = Vec3::new(-0.15, 1.0, -0.20).normalize();
        assert!((composed.surface_y - 4.75).abs() < 1.0e-12);
        assert!(
            composed.normal.distance(expected_normal) < 1.0e-6,
            "composed={:?} vs expected={:?}",
            composed.normal,
            expected_normal
        );
        assert!(composed.velocity.distance(Vec3::new(1.0, 0.2, 1.0)) < 1.0e-6);
        assert_eq!(composed.depth, 2.0);
        assert_eq!(composed.bank_distance, 3.5);
        assert_eq!(composed.ice_thickness, 0.02);
        assert!((composed.foam - 0.7).abs() < 1.0e-6);

        // Right-identity check.
        let identity = compose_water_sample(base, WaterSample3d::default());
        assert_eq!(identity.surface_y, base.surface_y);
        assert!(identity.normal.distance(base.normal) < 1.0e-6);
        assert_eq!(identity.velocity, base.velocity);
        assert_eq!(identity.bank_distance, base.bank_distance);
    }

    #[test]
    fn shallow_water_hydrology_recovers_exact_kp_velocity_wet_only_normals_and_standalone_column() {
        // P1-5: verify exact Kurganov-Petrova velocity recovery for h=2, hu=2 and h=0.1, hu=0.1.
        let v_deep = kp_velocity_from_momentum(2.0, 2.0, 0.0, 0.002);
        assert!(
            (v_deep.x - 1.0).abs() < 1.0e-5 && v_deep.y.abs() < 1.0e-6,
            "expected u=1.0 for h=2, hu=2, got {v_deep:?}"
        );
        let v_shallow = kp_velocity_from_momentum(0.1, 0.1, -0.05, 0.002);
        assert!(
            (v_shallow.x - 1.0).abs() < 1.0e-4 && (v_shallow.y + 0.5).abs() < 1.0e-4,
            "expected u=(1.0,-0.5) for h=0.1, hu=0.1, hv=-0.05, got {v_shallow:?}"
        );

        // P2-12: flat water adjacent to a 1e5 obstacle cell must keep vertical Vec3::Y normal.
        let n = 4usize;
        let mut bed = vec![0.0_f32; n * n];
        let mut state = vec![[2.0_f32, 2.0, 0.0, 0.0]; n * n];
        // Rightmost column is a towering dry obstacle wall.
        for iz in 0..n {
            bed[iz * n + 3] = 1.0e5;
            state[iz * n + 3] = [0.0; 4];
        }
        let domain = HydrologyShallowWater3d {
            world_from_local: Affine3A::from_scale(Vec3::new(1.0, 1.0, 1.0)),
            local_from_world: Affine3A::IDENTITY,
            origin_offset: [0.0; 3],
            size: Vec2::splat(8.0),
            resolution: n as u32,
            dry_epsilon: 0.002,
            render_layers: nara_render_data::RenderLayers::DEFAULT,
            bed: bed.into(),
            state: state.into(),
        };
        let s = domain
            .sample_water([1.0, 0.0, 0.0])
            .expect("wet cell sample");
        assert!(
            (s.velocity.x - 1.0).abs() < 1.0e-4,
            "expected world velocity 1.0 m/s, got {:?}",
            s.velocity
        );
        assert!(
            (s.normal - Vec3::Y).length() < 1.0e-5,
            "obstacle neighbor must not tilt flat water normal, got {:?}",
            s.normal
        );

        // P2-13: elevated standalone shallow pool above deep ocean must return its own depth,
        // not the ocean's depth.
        let ocean = crate::Water3d {
            infinite_ocean: true,
            ..Default::default()
        };
        let mut field = HydrologyField3d::default();
        field.rebuild(
            [],
            [HydrologyWaterBody3d {
                water: ocean,
                world_from_local: Affine3A::from_translation(Vec3::new(0.0, -5.0, 0.0)),
                origin_offset: [0.0; 3],
                seconds: 0.0,
                wind: None,
            }],
            nara_scene::EnvironmentFrame3d::default(),
        );
        let pool = HydrologyShallowWater3d {
            world_from_local: Affine3A::from_translation(Vec3::new(0.0, 10.0, 0.0)),
            local_from_world: Affine3A::from_translation(Vec3::new(0.0, -10.0, 0.0)),
            origin_offset: [0.0; 3],
            size: Vec2::splat(8.0),
            resolution: 4,
            dry_epsilon: 0.002,
            render_layers: nara_render_data::RenderLayers::DEFAULT,
            bed: vec![0.0; 16].into(),
            state: vec![[0.5, 0.25, 0.0, 0.0]; 16].into(),
        };
        field.set_shallow_domains([pool]);
        let hit = field.sample_water([0.0, 10.0, 0.0]).expect("pool sample");
        assert!((hit.surface_y - 10.5).abs() < 1.0e-4);
        assert!(
            (hit.depth - 0.5).abs() < 1.0e-4,
            "standalone pool must report its own 0.5m depth, got {}",
            hit.depth
        );
        assert!((hit.velocity.x - 0.5).abs() < 1.0e-4);
    }
}
