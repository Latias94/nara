use nara_core::Vec2;
use nara_ecs::{Component, Entity, Resource, World};
use nara_reflect::Schema;
use std::f32::consts::TAU;
/// Global horizontal wind in world-space XZ coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.WorldWind3d",
    version = 1,
    group = "World",
    default,
    authoring_initial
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

/// Code-first wind settings used when the world has no authored wind component.
#[derive(Clone, Copy, Debug, Default, Resource)]
pub struct WorldWindState3d(pub WorldWind3d);

impl WorldWind3d {
    /// Chooses the scene wind with the lowest entity ID, when one is present.
    pub fn select<'a>(authored: impl Iterator<Item = (Entity, &'a Self)>) -> Option<Self> {
        authored
            .min_by_key(|(entity, _)| *entity)
            .map(|(_, wind)| *wind)
    }

    /// Resolves authored wind and the optional global fallback in any world, including offscreen
    /// rendering worlds that do not run an application schedule.
    pub fn from_world(world: &World) -> Option<Self> {
        world
            .try_query::<(Entity, &Self)>()
            .and_then(|mut authored| Self::select(authored.iter(world)))
            .or_else(|| {
                world
                    .get_resource::<WorldWindState3d>()
                    .map(|state| state.0)
            })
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
        let wind = self.sanitized();
        let time = if time_seconds.is_finite() {
            f64::from(time_seconds)
        } else {
            0.0
        };
        let uv = (world_xz.as_dvec2() - wind.direction.as_dvec2() * (f64::from(wind.speed) * time))
            / f64::from(wind.noise_scale);
        let wrap = |v: f64| {
            if v.is_finite() {
                v.rem_euclid(1.0) as f32
            } else {
                0.0
            }
        };
        let position = Vec2::new(wrap(uv.x), wrap(uv.y)) * SIZE as f32 - 0.5;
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
        let phase = (time * f64::from(wind.gust_frequency)).rem_euclid(1.0) as f32 * TAU;
        let gust = (0.75 * rolling + 0.25 * detail) * phase.cos();
        let direction = wind.direction * (1.0 + wind.gust_strength * gust)
            + Vec2::new(curl_x, curl_z) * wind.turbulence;
        direction * wind.speed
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
