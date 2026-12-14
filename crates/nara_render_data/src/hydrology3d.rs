//! Authored rivers and CPU water fields shared by simulation and rendering.

use nara_core::{Affine3A, Color, Vec2, Vec3};
use nara_ecs::{Component, Resource};
use nara_reflect::{Schema, SchemaValue};
use nara_scene::{EnvironmentFrame3d, WorldWind3d};

use crate::world3d::horizontal;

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
    pub render_layers: crate::RenderLayers,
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
            render_layers: crate::RenderLayers::DEFAULT,
            hydrology_only: false,
        }
    }
}

impl River3d {
    /// Samples a clamped Catmull–Rom spline. The parameter advances one unit per control span.
    pub fn sample(&self, parameter: f32) -> Option<RiverControlPoint3d> {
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
        let position = b.position
            + 0.5
                * t
                * ((c.position - a.position)
                    + t * ((2.0 * a.position - 5.0 * b.position + 4.0 * c.position - d.position)
                        + t * (3.0 * (b.position - c.position) + d.position - a.position)));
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

    /// Common cross sections used for the rendered ribbon and the CPU channel index.
    pub fn stations(&self) -> Option<Vec<RiverControlPoint3d>> {
        let steps = self.points.len().checked_sub(1)?.checked_mul(16)?;
        (0..=steps).map(|i| self.sample(i as f32 / 16.0)).collect()
    }
}

/// Continuous water animation clock in unwrapped radians.
#[derive(Clone, Copy, Debug, Default, PartialEq, Resource)]
pub struct WaterPhase3d {
    pub flow: f64,
    pub ripple: f64,
}

impl WaterPhase3d {
    pub fn advance(&mut self, seconds: f64, flow_rate: f64, ripple_rate: f64) {
        if seconds.is_finite() && seconds > 0.0 && flow_rate.is_finite() && ripple_rate.is_finite()
        {
            self.flow += seconds * flow_rate;
            self.ripple += seconds * ripple_rate;
        }
    }

    pub fn advance_environment(&mut self, seconds: f64, frame: EnvironmentFrame3d) {
        let chill = f64::from(freeze_potential(frame));
        self.advance(seconds, 1.0 - 0.65 * chill, 1.7 - 1.15 * chill);
    }
}

pub fn freeze_potential(frame: EnvironmentFrame3d) -> f32 {
    ((-frame.temperature_c / 12.0).clamp(0.0, 1.0) * frame.surface_targets.frost.clamp(0.0, 1.0))
        .max(0.0)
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
        let stillness = (1.0 - self.flow_velocity.length() / 1.2).clamp(0.0, 1.0);
        let shallow = (1.0 - self.depth / 0.85).clamp(0.0, 1.0);
        let cold = potential * stillness * shallow * (0.7 + 0.3 * bias.clamp(0.0, 1.0));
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

    fn sample_frozen(self, world: [f64; 3], potential: f32) -> Option<(HydrologySample3d, f32)> {
        let frozen = (potential > 0.0)
            .then(|| {
                let mut mean = self.calm().sample_water(world)?;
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
            let animated_y = f64::from(wave.height) + self.origin_offset[1];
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
        let surface_y = f64::from(wave.height) + self.origin_offset[1];
        let distance = self.water.size * 0.5 - local.abs();
        let x = horizontal(self.world_from_local.transform_vector3(Vec3::X));
        let z = horizontal(self.world_from_local.transform_vector3(Vec3::Z));
        let width_scale = x.perp_dot(z).abs() / Vec2::new(z.length(), x.length());
        let bank = (distance * width_scale).min_element();
        if !self.water.infinite_ocean && bank < 0.0 {
            return None;
        }
        Some((
            HydrologySample3d {
                submerged: world[1] <= surface_y,
                surface_y,
                depth: if self.water.infinite_ocean {
                    64.0
                } else {
                    bank.clamp(0.0, 4.0)
                },
                bank_distance: if self.water.infinite_ocean {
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
        if !self.water.has_surface() {
            return None;
        }
        let [x, _, z] = self.origin_offset;
        let xz = Vec2::new((world[0] - x) as f32, (world[2] - z) as f32);
        self.water
            .evaluate_surface(self.world_from_local, xz, self.seconds, self.wind)
    }
}

/// XZ grid of channel candidates. Queries evaluate the channel at the requested coordinates.
#[derive(Clone, Debug, Default, Resource)]
pub struct HydrologyField3d {
    segments: Vec<RiverSegment>,
    ends: Vec<RiverEnds>,
    river_layers: crate::RenderLayers,
    bodies: Vec<HydrologyWaterBody3d>,
    cells: Vec<Vec<usize>>,
    min: Vec2,
    max: Vec2,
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
        self.segments.clear();
        self.ends.clear();
        self.river_layers = crate::RenderLayers::NONE;
        self.bodies.clear();
        self.bodies.extend(bodies);
        self.potential = freeze_potential(frame);
        self.min = Vec2::splat(f32::INFINITY);
        self.max = Vec2::splat(f32::NEG_INFINITY);
        for river in rivers {
            let Some(points) = river.stations() else {
                continue;
            };
            let first_segment = self.segments.len();
            for pair in points.windows(2) {
                if let Some(segment) = RiverSegment::new([pair[0], pair[1]], self.ends.len()) {
                    self.min = self.min.min(segment.min);
                    self.max = self.max.max(segment.max);
                    self.segments.push(segment);
                }
            }
            if let Some(first) = self.segments.get(first_segment) {
                let last = self.segments.last().unwrap();
                let start = horizontal(points[0].position);
                let end = horizontal(points[points.len() - 1].position);
                self.ends.push(RiverEnds {
                    start,
                    end,
                    start_dir: (horizontal(points[1].position) - start).normalize_or(first.dir),
                    end_dir: (end - horizontal(points[points.len() - 2].position))
                        .normalize_or(last.dir),
                });
                self.river_layers = self.river_layers.union(river.render_layers);
            }
        }
        self.resolution = if self.segments.is_empty() { 0 } else { 32 };
        self.cells
            .resize_with(self.resolution * self.resolution, Vec::new);
        self.cells.iter_mut().for_each(Vec::clear);
        for (index, &segment) in self.segments.iter().enumerate() {
            let [x0, z0] = self.cell(segment.min);
            let [x1, z1] = self.cell(segment.max);
            for z in z0..=z1 {
                for x in x0..=x1 {
                    self.cells[z * self.resolution + x].push(index);
                }
            }
        }
    }

    pub fn river_bounds(&self) -> Option<[Vec2; 2]> {
        (self.resolution != 0).then_some([self.min, self.max])
    }

    pub fn river_render_layers(&self) -> crate::RenderLayers {
        self.river_layers
    }

    fn cell(&self, xz: Vec2) -> [usize; 2] {
        let scaled = (xz - self.min) / (self.max - self.min) * self.resolution as f32;
        scaled
            .to_array()
            .map(|value| (value as usize).min(self.resolution - 1))
    }

    pub fn sample_river(&self, world: [f64; 3]) -> Option<HydrologySample3d> {
        let point = Vec2::new(world[0] as f32, world[2] as f32);
        if self.resolution == 0 || !point.cmpge(self.min).all() || !point.cmple(self.max).all() {
            return None;
        }
        let [x, z] = self.cell(point);
        let mut nearest: Option<(f32, HydrologySample3d)> = None;
        for &index in &self.cells[z * self.resolution + x] {
            let segment = self.segments[index];
            let ends = self.ends[segment.river];
            if (point - ends.start).dot(ends.start_dir) < 0.0
                || (point - ends.end).dot(ends.end_dir) > 0.0
            {
                continue;
            }
            let [a, b] = segment.points;
            let start = horizontal(a.position);
            let offset = point - start;
            let t = (offset.dot(segment.dir) * segment.inv_len).clamp(0.0, 1.0);
            let distance = point.distance(start + t * segment.delta);
            let lerp = |a: f32, b: f32| (1.0 - t) * a + t * b;
            let width = lerp(a.half_width, b.half_width).max(0.01);
            if distance > width || nearest.is_some_and(|(best, _)| distance >= best) {
                continue;
            }
            let across = distance / width;
            let profile = (1.0 - across * across).max(0.0);
            let surface_y = f64::from(a.position.y)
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
            nearest = Some((distance, sample));
        }
        nearest.map(|(_, sample)| sample)
    }

    /// Evaluates the calm column used to construct the renderer's hydrology field.
    pub fn sample_mean_water(&self, world: [f64; 3]) -> Option<HydrologySample3d> {
        if !world.into_iter().all(f64::is_finite) {
            return None;
        }
        self.bodies
            .iter()
            .filter_map(|body| {
                let mut sample = body.calm().sample_water(world)?;
                sample.apply_freeze(self.potential, 0.5);
                Some(sample)
            })
            .chain(self.sample_river(world))
            .max_by(|a, b| a.surface_y.total_cmp(&b.surface_y))
    }

    /// Includes the vertical surface speed of animated water bodies for buoyancy.
    pub fn sample_with_vertical_speed(&self, world: [f64; 3]) -> Option<(HydrologySample3d, f32)> {
        if !world.into_iter().all(f64::is_finite) {
            return None;
        }
        let river = self.sample_river(world).map(|mut sample| {
            sample.surface_y +=
                f64::from(sample.ice_thickness) * f64::from(HydrologySample3d::ICE_FREEBOARD_RATIO);
            sample.submerged = world[1] <= sample.surface_y;
            (sample, 0.0)
        });
        self.bodies
            .iter()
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
struct RiverEnds {
    start: Vec2,
    end: Vec2,
    start_dir: Vec2,
    end_dir: Vec2,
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
