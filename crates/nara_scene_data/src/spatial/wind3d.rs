use glam::DVec2;
use nara_app::{
    FixedBytes, FixedCapturedResource, FixedCheckpointError, FixedResourceCheckpoint,
    FixedRestorePhase,
};
use nara_core::Vec2;
use nara_ecs::{Component, Entity, Resource, World};
#[cfg(feature = "schema")]
use nara_reflect::Schema;
use std::f32::consts::TAU;
/// Global horizontal wind in world-space XZ coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Component)]
#[cfg_attr(
    feature = "schema",
    derive(Schema),
    schema(
        id = "nara.WorldWind3d",
        validate = Self::validate,
        version = 1,
        group = "World",
        default,
        authoring_initial
    )
)]
pub struct WorldWind3d {
    pub direction: Vec2,
    /// Base wind in meters per second.
    pub speed: f32,
    pub gust_strength: f32,
    /// Gust oscillation in hertz.
    pub gust_frequency: f32,
    /// World-space meters per noise tile.
    pub noise_scale: f32,
    pub turbulence: f32,
}

#[cfg(feature = "schema")]
impl WorldWind3d {
    fn validate(&self) -> Result<(), nara_reflect::ComponentCodecError> {
        if self.direction.try_normalize().is_none()
            || (Self {
                direction: self.direction,
                ..self.sanitized()
            }) != *self
        {
            return Err(nara_reflect::ComponentCodecError::invalid_field(
                "direction",
                "a nonzero direction and finite wind parameters in range",
            ));
        }
        Ok(())
    }
}

impl Default for WorldWind3d {
    fn default() -> Self {
        Self {
            direction: Vec2::new(0.866, 0.5).normalize(),
            speed: 4.0,
            gust_strength: 0.45,
            gust_frequency: 0.35,
            noise_scale: 48.0,
            turbulence: 0.3,
        }
    }
}

impl WorldWind3d {
    /// Chooses the active wind with the lowest entity ID, when one is present.
    pub fn select<'a>(authored: impl Iterator<Item = (Entity, &'a Self)>) -> Option<Self> {
        authored
            .min_by_key(|(entity, _)| *entity)
            .map(|(_, wind)| *wind)
    }

    /// Reads the active wind, including in offscreen worlds without an application schedule.
    pub fn from_world(world: &World) -> Option<Self> {
        world
            .try_query::<(Entity, &Self)>()
            .and_then(|mut authored| Self::select(authored.iter(world)))
    }

    pub fn sanitized(self) -> Self {
        let default = Self::default();
        let bounded = |value: f32, fallback: f32, min: f32, max: f32| {
            if value.is_finite() {
                value.clamp(min, max)
            } else {
                fallback
            }
        };
        Self {
            direction: self.direction.try_normalize().unwrap_or(default.direction),
            speed: bounded(self.speed, default.speed, 0.0, 1e4),
            gust_strength: bounded(self.gust_strength, default.gust_strength, 0.0, 1.0),
            gust_frequency: bounded(self.gust_frequency, default.gust_frequency, 0.0, 1e3),
            noise_scale: bounded(self.noise_scale, default.noise_scale, 1e-3, f32::MAX),
            turbulence: bounded(self.turbulence, default.turbulence, 0.0, 1.0),
        }
    }

    /// Samples the periodic GPU field with the equivalent of linear repeat filtering.
    #[must_use]
    pub fn sample_wind(&self, world_xz: Vec2, time_seconds: f32) -> Vec2 {
        self.sample_wind_at_phase(
            world_xz,
            &WindPhase3d::at_time(self, f64::from(time_seconds)),
        )
    }

    /// Samples the same field using the simulation's integrated phase.
    #[must_use]
    pub fn sample_wind_at_phase(&self, world_xz: Vec2, phase: &WindPhase3d) -> Vec2 {
        let wind = self.sanitized();
        let position = phase.tile_uv(world_xz.as_dvec2(), wind.noise_scale) * SIZE as f32 - 0.5;
        let base = position.floor();
        let weight = position - base;
        let corner = |x, y| texel(base.x as i32 + x, base.y as i32 + y);
        let samples = [corner(0, 0), corner(1, 0), corner(0, 1), corner(1, 1)];
        let [rolling, detail, curl_x, curl_z] = std::array::from_fn(|channel| {
            let [a, b, c, d] = samples.map(|pixel| f32::from(pixel[channel]));
            let top = a + (b - a) * weight.x;
            let bottom = c + (d - c) * weight.x;
            (top + (bottom - top) * weight.y) * (2.0 / 255.0) - 1.0
        });
        let gust = (0.75 * rolling + 0.25 * detail) * phase.gust_cosine();
        let direction = wind.direction * (1.0 + wind.gust_strength * gust)
            + Vec2::new(curl_x, curl_z) * wind.turbulence;
        direction * wind.speed
    }
}

/// A world-space phase clock. Use one clock per simulation, not one per view.
/// Rate changes preserve phase, but an instantaneous rate change still changes its derivative.
#[derive(Clone, Copy, Debug, Default, PartialEq, Resource)]
pub struct WindPhase3d {
    advection: DVec2,
    gust_phase: f64,
    wave_phase: f64,
    virtual_seconds: f64,
}

impl WindPhase3d {
    /// Seeds a clock as though the wind had been constant since time zero.
    #[must_use]
    pub fn at_time(wind: &WorldWind3d, seconds: f64) -> Self {
        let mut phase = Self::default();
        phase.integrate(wind, seconds);
        phase
    }

    /// Integrates the given rates over a forward simulation step. Invalid steps are ignored.
    pub fn advance(&mut self, wind: &WorldWind3d, dt_seconds: f64) {
        if dt_seconds > 0.0 {
            self.integrate(wind, dt_seconds);
        }
    }

    fn integrate(&mut self, wind: &WorldWind3d, seconds: f64) {
        let wind = wind.sanitized();
        let distance = f64::from(wind.speed) * seconds;
        let advection = self.advection + wind.direction.as_dvec2() * distance;
        let gust = self.gust_phase + f64::from(wind.gust_frequency) * seconds;
        let wave_phase = self.wave_phase + distance;
        let virtual_seconds = self.virtual_seconds + seconds;
        if advection.is_finite()
            && gust.is_finite()
            && wave_phase.is_finite()
            && virtual_seconds.is_finite()
        {
            *self = Self {
                advection,
                gust_phase: wrap(gust, 1.0),
                wave_phase,
                virtual_seconds,
            };
        }
    }

    #[must_use]
    pub const fn advection(&self) -> DVec2 {
        self.advection
    }

    /// Gust phase in turns, in `[0, 1)`.
    #[must_use]
    pub const fn gust_phase(&self) -> f64 {
        self.gust_phase
    }

    #[must_use]
    pub fn gust_cosine(&self) -> f32 {
        (self.gust_phase * std::f64::consts::TAU).cos() as f32
    }

    /// Unwrapped distance traveled by the wind in meters, including when it changes direction.
    /// Ripple fields can scale this by their own spatial frequency before wrapping.
    #[must_use]
    pub const fn wave_phase(&self) -> f64 {
        self.wave_phase
    }

    #[must_use]
    pub const fn virtual_seconds(&self) -> f64 {
        self.virtual_seconds
    }

    /// Periodic noise coordinates at an absolute world position, reduced before narrowing.
    #[must_use]
    pub fn tile_uv(&self, world_xz: DVec2, tile_size: f32) -> Vec2 {
        let tile = f64::from(tile_size);
        let coordinate = |world, advection| {
            let value = (world - advection) / tile;
            let wrapped = wrap(value, 1.0) as f32;
            if wrapped < 1.0 { wrapped } else { 0.0 }
        };
        Vec2::new(
            coordinate(world_xz.x, self.advection.x),
            coordinate(world_xz.y, self.advection.y),
        )
    }
}

fn wrap(value: f64, period: f64) -> f64 {
    let wrapped = value.rem_euclid(period);
    if wrapped < period { wrapped } else { 0.0 }
}

/// Normalized target coverages for systems that accumulate material on a surface.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SurfaceAccumulationTargets3d {
    pub snow: f32,
    pub wetness: f32,
    pub litter: f32,
    pub frost: f32,
}

impl SurfaceAccumulationTargets3d {
    #[must_use]
    pub fn sanitized(self) -> Self {
        Self {
            snow: unit(self.snow),
            wetness: unit(self.wetness),
            litter: unit(self.litter),
            frost: unit(self.frost),
        }
    }
}

/// Simulation snapshot shared by environment consumers across every camera and target.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EnvironmentFrame3d {
    pub wind: WorldWind3d,
    pub wind_phase: WindPhase3d,
    pub climate_weights: [f32; 4],
    pub cyclic_phase: f32,
    pub temperature_c: f32,
    /// Normalized ambient moisture.
    pub moisture: f32,
    /// Normalized precipitation intensity.
    pub precipitation: f32,
    pub surface_targets: SurfaceAccumulationTargets3d,
}

impl Default for EnvironmentFrame3d {
    fn default() -> Self {
        Self {
            wind: WorldWind3d::default(),
            wind_phase: WindPhase3d::default(),
            climate_weights: [1.0, 0.0, 0.0, 0.0],
            cyclic_phase: 0.0,
            temperature_c: 20.0,
            moisture: 0.0,
            precipitation: 0.0,
            surface_targets: SurfaceAccumulationTargets3d::default(),
        }
    }
}

impl EnvironmentFrame3d {
    /// Transitions between adjacent states at phases 0, 1, 2, and 3 with a smooth wrap to 0.
    #[must_use]
    pub fn from_cyclic_phase(phase: f32) -> Self {
        let cyclic_phase = if phase.is_finite() {
            phase.rem_euclid(4.0)
        } else {
            0.0
        };
        let cyclic_phase = if cyclic_phase < 4.0 {
            cyclic_phase
        } else {
            0.0
        };
        let state = cyclic_phase as usize;
        let fraction = cyclic_phase - state as f32;
        let blend = fraction * fraction * (3.0 - 2.0 * fraction);
        let mut climate_weights = [0.0; 4];
        climate_weights[state] = 1.0 - blend;
        climate_weights[(state + 1) % 4] = blend;
        Self {
            cyclic_phase,
            climate_weights,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn sanitized(mut self) -> Self {
        self.wind = self.wind.sanitized();
        let cyclic = Self::from_cyclic_phase(self.cyclic_phase);
        self.cyclic_phase = cyclic.cyclic_phase;
        let weights = self.climate_weights.map(|weight| {
            if weight.is_finite() {
                f64::from(weight.max(0.0))
            } else {
                0.0
            }
        });
        let total: f64 = weights.iter().sum();
        self.climate_weights = if total > 0.0 {
            weights.map(|weight| (weight / total) as f32)
        } else {
            cyclic.climate_weights
        };
        if !self.temperature_c.is_finite() {
            self.temperature_c = Self::default().temperature_c;
        }
        self.moisture = unit(self.moisture);
        self.precipitation = unit(self.precipitation);
        self.surface_targets = self.surface_targets.sanitized();
        self
    }
}

fn unit(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Published environment state. The simulation owner calls `advance` or `advance_with` once
/// per fixed tick to integrate wind. Extraction and rendering read the snapshots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Resource)]
pub struct EnvironmentHistory3d {
    current: EnvironmentFrame3d,
    previous: EnvironmentFrame3d,
}

impl EnvironmentHistory3d {
    #[must_use]
    pub fn new(initial: EnvironmentFrame3d) -> Self {
        let current = initial.sanitized();
        Self {
            current,
            previous: current,
        }
    }

    #[must_use]
    pub const fn current(&self) -> &EnvironmentFrame3d {
        &self.current
    }

    #[must_use]
    pub const fn previous(&self) -> &EnvironmentFrame3d {
        &self.previous
    }

    /// Publishes an immediate change in both snapshots while retaining the integrated wind clock.
    /// Use [`Self::advance`] to continue the clock at the new wind rates on the next tick.
    pub fn snap_preserving_wind_phase(&mut self, frame: EnvironmentFrame3d) {
        let mut frame = frame.sanitized();
        frame.wind_phase = self.current.wind_phase;
        self.current = frame;
        self.previous = frame;
    }

    /// Advances the wind clock using the current environment's rates.
    pub fn advance(&mut self, dt_seconds: f64) {
        self.advance_with(self.current, dt_seconds);
    }

    /// Publishes new inputs and integrates the existing phase using the new wind rates.
    /// `next.wind_phase` is ignored; use [`Self::new`] to seed or reset the history.
    pub fn advance_with(&mut self, next: EnvironmentFrame3d, dt_seconds: f64) {
        if !dt_seconds.is_finite() || dt_seconds <= 0.0 {
            return;
        }
        let mut current = next.sanitized();
        current.wind_phase = self.current.wind_phase;
        current.wind_phase.advance(&current.wind, dt_seconds);
        self.previous = self.current;
        self.current = current;
    }
}

/// Captures the environment sources once for simulation or render extraction.
#[derive(Clone, Copy, Debug, Default)]
pub struct EnvironmentSnapshot3d {
    history: Option<EnvironmentHistory3d>,
    wind: Option<WorldWind3d>,
    phase: Option<WindPhase3d>,
}

impl EnvironmentSnapshot3d {
    pub fn capture(world: &World) -> Self {
        let history = world.get_resource::<EnvironmentHistory3d>();
        Self::resolve(history, world.get_resource::<WindPhase3d>(), || {
            WorldWind3d::from_world(world)
        })
    }

    /// Resolves the same sources in an ECS system that borrows wind through a query.
    pub fn resolve(
        history: Option<&EnvironmentHistory3d>,
        phase: Option<&WindPhase3d>,
        active_wind: impl FnOnce() -> Option<WorldWind3d>,
    ) -> Self {
        if let Some(history) = history {
            return Self {
                history: Some(*history),
                ..Self::default()
            };
        }
        let wind = active_wind().map(WorldWind3d::sanitized);
        Self {
            history: None,
            wind,
            phase: wind.and(phase.copied()),
        }
    }

    pub fn authored_wind(self) -> Option<WorldWind3d> {
        self.history
            .map(|history| history.current().wind)
            .or(self.wind)
    }

    /// Uses the caller's clock to seed a constant wind when there is no integrated clock.
    pub fn current(self, seconds: f64) -> EnvironmentFrame3d {
        if let Some(history) = self.history {
            return *history.current();
        }
        let wind = self.wind.unwrap_or_default();
        EnvironmentFrame3d {
            wind,
            wind_phase: self
                .phase
                .unwrap_or_else(|| WindPhase3d::at_time(&wind, seconds)),
            ..EnvironmentFrame3d::default()
        }
    }

    /// Without history, estimates the prior integrated sample using the active rates.
    pub fn previous(self, seconds: f64, delta: f64) -> EnvironmentFrame3d {
        if !delta.is_finite() || delta <= 0.0 {
            return self.current(seconds);
        }
        if let Some(history) = self.history {
            return *history.previous();
        }
        if let Some(mut phase) = self.phase {
            let wind = self.wind.unwrap_or_default();
            phase.integrate(&wind, -delta.min(phase.virtual_seconds().max(0.0)));
            return Self {
                phase: Some(phase),
                ..self
            }
            .current(seconds);
        }
        let previous_seconds = if seconds >= 0.0 {
            (seconds - delta).max(0.0)
        } else {
            seconds - delta
        };
        self.current(previous_seconds)
    }
}

pub const SIZE: i32 = 256;

pub fn texel(x: i32, y: i32) -> [u8; 4] {
    let x = (x.rem_euclid(SIZE) as f32 + 0.5) * (TAU / SIZE as f32);
    let y = (y.rem_euclid(SIZE) as f32 + 0.5) * (TAU / SIZE as f32);
    let curl_a = (2.0 * x + y).cos();
    let curl_b = (x - 3.0 * y).cos();
    [
        0.65 * (x + y).sin() + 0.35 * (2.0 * x - y).sin(),
        0.6 * (5.0 * x + 3.0 * y).sin() + 0.4 * (4.0 * x - 7.0 * y).cos(),
        (curl_a - 3.0 * curl_b) * 0.25,
        -(2.0 * curl_a + curl_b) / 3.0,
    ]
    .map(|v| ((v * 0.5 + 0.5) * 255.0).round() as u8)
}

fn capture_environment<T: Resource + Copy + PartialEq>(saved: T) -> FixedCapturedResource {
    FixedCapturedResource {
        preflight: None,
        restore: Box::new(move |world, phase| {
            if phase == FixedRestorePhase::Write && world.get_resource::<T>() != Some(&saved) {
                world.insert_resource(saved);
            }
            Ok(())
        }),
    }
}
impl FixedResourceCheckpoint for WindPhase3d {
    const KEY: &'static str = "nara.wind-phase-3d.v1";
    fn optional() -> bool {
        true
    }
    fn capture(&self, _: &World) -> Result<FixedCapturedResource, FixedCheckpointError> {
        Ok(capture_environment(*self))
    }
    fn encode(&self, _: &World, out: &mut FixedBytes<'_>) {
        for v in [
            self.advection.x,
            self.advection.y,
            self.gust_phase,
            self.wave_phase,
            self.virtual_seconds,
        ] {
            out.f64(v);
        }
    }
}
impl FixedResourceCheckpoint for EnvironmentHistory3d {
    const KEY: &'static str = "nara.environment-history-3d.v1";
    fn optional() -> bool {
        true
    }
    fn capture(&self, _: &World) -> Result<FixedCapturedResource, FixedCheckpointError> {
        Ok(capture_environment(*self))
    }
    fn encode(&self, world: &World, out: &mut FixedBytes<'_>) {
        for frame in [self.previous, self.current] {
            let w = frame.wind;
            let t = frame.surface_targets;
            out.floats([
                w.direction.x,
                w.direction.y,
                w.speed,
                w.gust_strength,
                w.gust_frequency,
                w.noise_scale,
                w.turbulence,
            ]);
            frame.wind_phase.encode(world, out);
            out.floats(frame.climate_weights);
            out.floats([
                frame.cyclic_phase,
                frame.temperature_c,
                frame.moisture,
                frame.precipitation,
                t.snow,
                t.wetness,
                t.litter,
                t.frost,
            ]);
        }
    }
}
