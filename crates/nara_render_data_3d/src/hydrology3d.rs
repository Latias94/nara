//! Authored rivers and CPU water fields shared by simulation and rendering.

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

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HydrologySample3d {
    pub submerged: bool,
    pub surface_y: f64,
    /// Water column below the surface at this horizontal position.
    pub depth: f32,
    /// Distance to the bank in meters, positive inside the channel.
    pub bank_distance: f32,
    pub flow_velocity: Vec2,
    pub ice_thickness: f32,
    pub ice_coverage: f32,
}

impl HydrologySample3d {
    pub const SOLID_ICE_THICKNESS: f32 = 0.08;
    pub const ICE_FREEBOARD_RATIO: f32 = 0.1;

    /// Fraction of the animated surface displacement retained through the ice.
    pub fn wave_transmission(self) -> f32 {
        1.0 - (self.ice_thickness / 0.18).clamp(0.0, 1.0)
    }

    pub fn apply_freeze(&mut self, potential: f32, bias: f32) {
        let potential = clamp_finite(potential, 0.0, 1.0);
        let bias = clamp_finite(bias, 0.0, 1.0);
        self.depth = nonneg_finite(self.depth);
        if !self.flow_velocity.is_finite() {
            self.flow_velocity = Vec2::ZERO;
        }
        let stillness = (1.0 - self.flow_velocity.length() / 1.2).clamp(0.0, 1.0);
        let shallow = (1.0 - self.depth / 0.85).clamp(0.0, 1.0);
        let cold = potential * stillness * shallow * (0.7 + 0.3 * bias);
        self.ice_coverage = ((cold - 0.15) / 0.55).clamp(0.0, 1.0);
        self.ice_thickness = (0.22 * self.ice_coverage).min(self.depth);
        self.flow_velocity *= (1.0 - 0.6 * potential) * (1.0 - self.ice_coverage);
    }
}

pub trait WaterSurfaceQuery {
    fn sample_water(&self, world: [f64; 3]) -> Option<HydrologySample3d>;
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
    fn sample_water(&self, world: [f64; 3]) -> Option<HydrologySample3d> {
        self.evaluate(world).map(|(sample, _)| sample)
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

    pub fn evaluate(
        &self,
        world: [f64; 3],
    ) -> Option<(HydrologySample3d, crate::WaterSurfaceSample)> {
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
    fn sample_water(&self, world: [f64; 3]) -> Option<HydrologySample3d> {
        self.evaluate(world).map(|(sample, _)| sample)
    }
}

impl PreparedHydrologyWaterBody3d {
    fn sample_frozen(&self, world: [f64; 3], potential: f32) -> Option<(HydrologySample3d, f32)> {
        let frozen = (potential > 0.0)
            .then(|| {
                let mut mean = self.body.calm().sample_water(world)?;
                mean.apply_freeze(potential, 0.5);
                (mean.ice_thickness > 0.0).then_some(mean)
            })
            .flatten();
        let Some(mut sample) = frozen else {
            return self.evaluate(world).map(|(mut sample, wave)| {
                sample.flow_velocity *= 1.0 - 0.6 * potential;
                (sample, wave.velocity.y)
            });
        };
        let transmission = sample.wave_transmission();
        let mut vertical_speed = 0.0;
        if let Some((_, wave)) = self.evaluate_wave(world) {
            let animated_y = f64::from(wave.height) + self.body.origin_offset[1];
            sample.surface_y += (animated_y - sample.surface_y) * f64::from(transmission);
            sample.flow_velocity += Vec2::new(wave.velocity.x, wave.velocity.z)
                * ((1.0 - 0.6 * potential) * transmission);
            vertical_speed = wave.velocity.y * transmission;
        }
        sample.surface_y +=
            f64::from(sample.ice_thickness) * f64::from(HydrologySample3d::ICE_FREEBOARD_RATIO);
        sample.submerged = world[1] <= sample.surface_y;
        Some((sample, vertical_speed))
    }

    /// Also returns wave geometry and vertical velocity for physics probes.
    pub fn evaluate(
        &self,
        world: [f64; 3],
    ) -> Option<(HydrologySample3d, crate::WaterSurfaceSample)> {
        let (local, wave) = self.evaluate_wave(world)?;
        let surface_y = f64::from(wave.height) + self.body.origin_offset[1];
        let distance = self.body.water.size * 0.5 - local.abs();
        let x = horizontal(self.body.world_from_local.transform_vector3(Vec3::X));
        let z = horizontal(self.body.world_from_local.transform_vector3(Vec3::Z));
        let axes = Vec2::new(z.length(), x.length());
        if !surface_y.is_finite() || !axes.is_finite() || axes.min_element() <= 0.0 {
            return None;
        }
        let width_scale = x.perp_dot(z).abs() / axes;
        if !width_scale.is_finite() || width_scale.min_element() <= 0.0 {
            return None;
        }
        let bank = (distance * width_scale).min_element();
        if !self.body.water.infinite_ocean && (!bank.is_finite() || bank < 0.0) {
            return None;
        }
        Some((
            HydrologySample3d {
                submerged: world[1] <= surface_y,
                surface_y,
                depth: if self.body.water.infinite_ocean {
                    64.0
                } else {
                    bank.clamp(0.0, 4.0)
                },
                bank_distance: if self.body.water.infinite_ocean {
                    f32::INFINITY
                } else {
                    bank
                },
                flow_velocity: Vec2::new(wave.velocity.x, wave.velocity.z),
                ..Default::default()
            },
            wave,
        ))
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

/// XZ grid of channel candidates. Queries evaluate the channel at the requested coordinates.
#[derive(Clone, Debug, Default, Resource)]
pub struct HydrologyField3d {
    segments: Vec<RiverSegment>,
    anchors: Vec<[f64; 3]>,
    river_layers: nara_render_data::RenderLayers,
    bodies: Vec<PreparedHydrologyWaterBody3d>,
    static_bodies: Vec<HydrologyWaterBody3d>,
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
    pub fn sample(&self, world: [f64; 3]) -> Option<HydrologySample3d> {
        self.sample_water(world)
    }

    /// Absolute XZ bounds of the indexed river channels.
    pub fn river_bounds(&self) -> Option<[[f64; 2]; 2]> {
        (self.resolution != 0).then_some([self.min, self.max])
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

    pub fn sample_river(&self, world: [f64; 3]) -> Option<HydrologySample3d> {
        if !world.into_iter().all(f64::is_finite) {
            return None;
        }
        self.frozen_channel(world, self.excluded_layers(world))
    }

    fn frozen_channel(
        &self,
        world: [f64; 3],
        excluded: nara_render_data::RenderLayers,
    ) -> Option<HydrologySample3d> {
        let mut sample = self.sample_channel(world, excluded)?;
        sample.surface_y +=
            f64::from(sample.ice_thickness) * f64::from(HydrologySample3d::ICE_FREEBOARD_RATIO);
        sample.submerged = world[1] <= sample.surface_y;
        Some(sample)
    }

    fn sample_channel(
        &self,
        world: [f64; 3],
        excluded: nara_render_data::RenderLayers,
    ) -> Option<HydrologySample3d> {
        let point = [world[0], world[2]];
        if self.resolution == 0 || !(0..2).all(|i| (self.min[i]..=self.max[i]).contains(&point[i]))
        {
            return None;
        }
        let [x, z] = self.cell(point);
        let Some(index) = &self.index else {
            return self.nearest(world, excluded, 0..self.segments.len());
        };
        let cell = &index.cells[z * self.resolution + x];
        self.nearest(world, excluded, cell.iter().chain(&index.overflow).copied())
    }

    fn nearest(
        &self,
        world: [f64; 3],
        excluded: nara_render_data::RenderLayers,
        candidates: impl Iterator<Item = usize>,
    ) -> Option<HydrologySample3d> {
        let point = [world[0], world[2]];
        let mut nearest: Option<(f32, usize, HydrologySample3d)> = None;
        for index in candidates {
            let segment = self.segments[index];
            if self.channel_layers[segment.river].intersects(excluded) {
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
            let across = distance / width;
            let profile = (1.0 - across * across).max(0.0);
            let surface_y = anchor_y
                + f64::from(a.position.y)
                + f64::from(t) * (f64::from(b.position.y) - f64::from(a.position.y));
            let mut sample = HydrologySample3d {
                submerged: world[1] <= surface_y,
                surface_y,
                depth: lerp(a.bed_depth, b.bed_depth).max(0.0) * profile,
                bank_distance: width - distance,
                flow_velocity: segment.dir * (lerp(a.flow_speed, b.flow_speed) * profile),
                ..Default::default()
            };
            sample.apply_freeze(
                self.potential,
                lerp(a.shoreline_ice_bias, b.shoreline_ice_bias),
            );
            nearest = Some((distance, index, sample));
        }
        nearest.map(|(_, _, sample)| sample)
    }

    /// Evaluates the calm column used to construct the renderer's hydrology field.
    pub fn sample_mean_water(&self, world: [f64; 3]) -> Option<HydrologySample3d> {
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
            .chain(self.sample_channel(world, excluded))
            .max_by(|a, b| a.surface_y.total_cmp(&b.surface_y))
    }

    /// Includes the vertical surface speed of animated water bodies for buoyancy.
    pub fn sample_with_vertical_speed(&self, world: [f64; 3]) -> Option<(HydrologySample3d, f32)> {
        if !world.into_iter().all(f64::is_finite) {
            return None;
        }
        let excluded = self.excluded_layers(world);
        let river = self
            .frozen_channel(world, excluded)
            .map(|sample| (sample, 0.0));
        self.bodies
            .iter()
            .filter(|body| !body.body.water.render_layers.intersects(excluded))
            .filter_map(|body| body.sample_frozen(world, self.potential))
            .chain(river)
            .max_by(|(a, _), (b, _)| a.surface_y.total_cmp(&b.surface_y))
    }
}

impl WaterSurfaceQuery for HydrologyField3d {
    fn sample_water(&self, world: [f64; 3]) -> Option<HydrologySample3d> {
        self.sample_with_vertical_speed(world)
            .map(|(sample, _)| sample)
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
                field.sample_channel(world, excluded),
                field.nearest(world, excluded, 0..field.segments.len())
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
            let expected =
                field.nearest(point, field.excluded_layers(point), 0..field.segments.len());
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
        let mut sample = HydrologySample3d {
            flow_velocity: Vec2::X,
            depth: 2.0,
            ..Default::default()
        };
        sample.apply_freeze(10.0, f32::NAN);
        assert!(sample.flow_velocity.x > 0.0 && sample.ice_coverage.is_finite());
    }
}
