//! Continuous 4-season ring state (`season_t in [0, 4)`), independent time-of-day presets,
//! smooth reversible season transitions, climate palette interpolation, and pre-resident 3D LUTs.

#![allow(dead_code)]

use std::str::FromStr;

use nara::prelude::*;

/// Discrete cardinal seasons corresponding to `season_t = 0.0, 1.0, 2.0, 3.0`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SeasonId {
    #[default]
    Spring,
    Summer,
    Autumn,
    Winter,
}

impl SeasonId {
    pub const ALL: [Self; 4] = [Self::Spring, Self::Summer, Self::Autumn, Self::Winter];

    #[must_use]
    pub const fn season_t(self) -> f32 {
        match self {
            Self::Spring => 0.0,
            Self::Summer => 1.0,
            Self::Autumn => 2.0,
            Self::Winter => 3.0,
        }
    }

    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Spring => "spring",
            Self::Summer => "summer",
            Self::Autumn => "autumn",
            Self::Winter => "winter",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Spring => "Spring · Cherry Bloom",
            Self::Summer => "Summer · Emerald Creek",
            Self::Autumn => "Autumn · Crimson Maple",
            Self::Winter => "Winter · Lantern Snow",
        }
    }
}

impl FromStr for SeasonId {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "spring" => Ok(Self::Spring),
            "summer" => Ok(Self::Summer),
            "autumn" | "fall" => Ok(Self::Autumn),
            "winter" => Ok(Self::Winter),
            other => Err(format!(
                "unknown season {other:?} (expected spring|summer|autumn|winter)"
            )),
        }
    }
}

/// Independent diurnal lighting moods layered over any season.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TimeOfDay {
    #[default]
    Noon,
    GoldenHour,
    BlueHour,
    Moonlight,
}

impl TimeOfDay {
    pub const ALL: [Self; 4] = [
        Self::Noon,
        Self::GoldenHour,
        Self::BlueHour,
        Self::Moonlight,
    ];

    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Noon => "noon",
            Self::GoldenHour => "golden",
            Self::BlueHour => "blue_hour",
            Self::Moonlight => "moonlight",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Noon => "Noon",
            Self::GoldenHour => "Golden Hour",
            Self::BlueHour => "Blue Hour",
            Self::Moonlight => "Moonlight",
        }
    }

    /// Approximate solar hour in 24-hour local time.
    #[must_use]
    pub const fn hour(self) -> f32 {
        match self {
            Self::Noon => 13.0,
            Self::GoldenHour => 17.35,
            Self::BlueHour => 18.65,
            Self::Moonlight => 22.5,
        }
    }
}

impl FromStr for TimeOfDay {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "noon" | "day" => Ok(Self::Noon),
            "golden" | "sunset" | "golden_hour" => Ok(Self::GoldenHour),
            "blue" | "blue_hour" | "twilight" => Ok(Self::BlueHour),
            "moon" | "moonlight" | "night" => Ok(Self::Moonlight),
            other => Err(format!(
                "unknown time {other:?} (expected noon|golden|blue_hour|moonlight)"
            )),
        }
    }
}

/// Season transition duration modes (seconds per full season step).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TransitionSpeed {
    /// 1 second per season (stress-tests temporal stability & responsive DDGI).
    Stress1s,
    /// 12 seconds per season (default smooth natural pacing).
    #[default]
    Default12s,
    /// 60 seconds per season (cinematic showcase pacing).
    Cinema60s,
}

impl TransitionSpeed {
    #[must_use]
    pub const fn seconds_per_season(self) -> f32 {
        match self {
            Self::Stress1s => 1.0,
            Self::Default12s => 12.0,
            Self::Cinema60s => 60.0,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stress1s => "1s Stress",
            Self::Default12s => "12s Default",
            Self::Cinema60s => "60s Cinema",
        }
    }
}

/// Cyclic `smoothstep` 4-season weights summing strictly to `1.0`.
#[must_use]
pub fn season_weights(season_t: f32) -> [f32; 4] {
    let wrapped = season_t.rem_euclid(4.0);
    let idx = (wrapped.floor() as usize) % 4;
    let next = (idx + 1) % 4;
    let f = wrapped - wrapped.floor();
    let blend = f * f * (3.0 - 2.0 * f);
    let mut weights = [0.0_f32; 4];
    weights[idx] = 1.0 - blend;
    weights[next] = blend;
    weights
}

/// Pair of adjacent seasonal LUT indices and smooth blend factor `t in [0, 1]`.
#[must_use]
pub fn season_lut_pair(season_t: f32) -> (usize, usize, f32) {
    let wrapped = season_t.rem_euclid(4.0);
    let a = (wrapped.floor() as usize) % 4;
    let b = (a + 1) % 4;
    let f = wrapped - wrapped.floor();
    let t = f * f * (3.0 - 2.0 * f);
    (a, b, t)
}

/// Shortest signed angular delta on the `[0, 4)` season ring.
#[must_use]
pub fn ring_delta(from: f32, to: f32) -> f32 {
    let mut d = (to - from).rem_euclid(4.0);
    if d > 2.0 {
        d -= 4.0;
    }
    d
}

/// Live showcase state driven by keyboard, Fret HUD transactional slider, or `--verify`.
#[derive(Clone, Debug, Resource)]
pub struct SeasonController {
    pub season_t: f32,
    pub target_season_t: f32,
    pub velocity: f32,
    pub auto_cycle: bool,
    pub speed: TransitionSpeed,
    pub time_of_day: TimeOfDay,
    pub painterly_enabled: bool,
    pub ink_enabled: bool,
    pub active_shot: crate::world_layout::CameraShotKind,
    pub paused: bool,
    /// Smoothed physical snow/ice/litter accumulation states with distinct deposit vs melt inertia.
    pub snow_state: f32,
    pub wetness_state: f32,
    pub litter_state: f32,
    pub frost_state: f32,
    pub wheel_angle_rad: f32,
}

impl Default for SeasonController {
    fn default() -> Self {
        Self::at(SeasonId::Spring.season_t(), TimeOfDay::Noon)
    }
}

impl SeasonController {
    #[must_use]
    pub fn at(season_t: f32, time_of_day: TimeOfDay) -> Self {
        let mut s = Self {
            season_t: season_t.rem_euclid(4.0),
            target_season_t: season_t.rem_euclid(4.0),
            velocity: 0.0,
            auto_cycle: false,
            speed: TransitionSpeed::Default12s,
            time_of_day,
            painterly_enabled: true,
            ink_enabled: true,
            active_shot: crate::world_layout::CameraShotKind::HeroPanorama,
            paused: false,
            snow_state: 0.0,
            wetness_state: 0.0,
            litter_state: 0.0,
            frost_state: 0.0,
            wheel_angle_rad: 0.0,
        };
        s.snap_accumulation_to_season();
        s
    }

    pub fn set_target_season(&mut self, target: f32) {
        self.auto_cycle = false;
        self.target_season_t = target.rem_euclid(4.0);
    }

    /// Immediately positions season and physical accumulation states (used by deterministic `--verify`).
    pub fn snap_to(&mut self, season_t: f32, time_of_day: TimeOfDay) {
        self.season_t = season_t.rem_euclid(4.0);
        self.target_season_t = self.season_t;
        self.velocity = 0.0;
        self.time_of_day = time_of_day;
        self.snap_accumulation_to_season();
    }

    pub fn snap_accumulation_to_season(&mut self) {
        let targets = target_surface_accumulation(season_weights(self.season_t));
        self.snow_state = targets.snow;
        self.wetness_state = targets.wetness;
        self.litter_state = targets.litter;
        self.frost_state = targets.frost;
    }

    /// Advances continuous season ring motion, accumulation deposit/melt inertia, and waterwheel spin.
    pub fn advance(&mut self, dt: f32) {
        if self.paused || dt <= 0.0 {
            return;
        }
        let max_rate = 1.0 / self.speed.seconds_per_season().max(0.25);
        if self.auto_cycle {
            self.velocity = max_rate;
            self.season_t = (self.season_t + self.velocity * dt).rem_euclid(4.0);
            self.target_season_t = self.season_t;
        } else {
            let delta = ring_delta(self.season_t, self.target_season_t);
            if delta.abs() < 1e-4 && self.velocity.abs() < 1e-4 {
                self.season_t = self.target_season_t;
                self.velocity = 0.0;
            } else {
                // Bounded-duration smooth steering so 1s / 12s / 60s reach target on schedule
                // while preserving continuous velocity across mid-flight reversals.
                let desired_v = if delta.abs() <= max_rate * dt {
                    delta / dt
                } else {
                    let decel_band = (max_rate * 0.14).min(0.18);
                    let speed = if delta.abs() < decel_band {
                        max_rate * (delta.abs() / decel_band).max(0.28)
                    } else {
                        max_rate
                    };
                    delta.signum() * speed
                };
                let accel = (max_rate * 12.0).max(4.0);
                let dv = (desired_v - self.velocity).clamp(-accel * dt, accel * dt);
                self.velocity += dv;
                let step = self.velocity * dt;
                if step.abs() >= delta.abs() && step.signum() == delta.signum() {
                    self.season_t = self.target_season_t;
                    self.velocity = 0.0;
                } else {
                    self.season_t = (self.season_t + step).rem_euclid(4.0);
                }
            }
        }

        let weights = season_weights(self.season_t);
        let targets = target_surface_accumulation(weights);
        let rate_scale = (12.0 / self.speed.seconds_per_season()).clamp(0.4, 8.0);
        self.snow_state = approach(
            self.snow_state,
            targets.snow,
            dt,
            0.38 * rate_scale,
            0.52 * rate_scale,
        );
        self.wetness_state = approach(
            self.wetness_state,
            targets.wetness,
            dt,
            0.65 * rate_scale,
            0.45 * rate_scale,
        );
        self.litter_state = approach(
            self.litter_state,
            targets.litter,
            dt,
            0.42 * rate_scale,
            0.36 * rate_scale,
        );
        self.frost_state = approach(
            self.frost_state,
            targets.frost,
            dt,
            0.40 * rate_scale,
            0.58 * rate_scale,
        );

        // Waterwheel slows realistically in frozen winter creek, spins briskly in spring snowmelt.
        let flow_factor =
            weights[0] * 1.15 + weights[1] * 0.95 + weights[2] * 0.85 + weights[3] * 0.34;
        self.wheel_angle_rad =
            (self.wheel_angle_rad + dt * 0.62 * flow_factor) % std::f32::consts::TAU;
    }

    #[must_use]
    pub fn climate(&self) -> SeasonClimate {
        SeasonClimate::evaluate(self)
    }
}

fn approach(current: f32, target: f32, dt: f32, up_rate: f32, down_rate: f32) -> f32 {
    let rate = if target >= current {
        up_rate
    } else {
        down_rate
    };
    let alpha = 1.0 - (-rate * dt).exp();
    (current + (target - current) * alpha).clamp(0.0, 1.0)
}

fn target_surface_accumulation(w: [f32; 4]) -> SurfaceAccumulationTargets3d {
    SurfaceAccumulationTargets3d {
        snow: (w[3] * 0.94).clamp(0.0, 1.0),
        wetness: (w[0] * 0.42 + w[1] * 0.22 + w[2] * 0.28 + w[3] * 0.16).clamp(0.0, 1.0),
        litter: (w[0] * 0.20 + w[1] * 0.04 + w[2] * 0.88 + w[3] * 0.10).clamp(0.0, 1.0),
        frost: (w[3] * 0.92 + w[2] * 0.06).clamp(0.0, 1.0),
    }
}

/// Evaluated continuous climate snapshot driving all first-class Nara 3D subsystems in lockstep.
#[derive(Clone, Debug)]
pub struct SeasonClimate {
    pub weights: [f32; 4],
    pub season_t: f32,
    pub time_of_day: TimeOfDay,
    pub temperature_c: f32,
    pub moisture: f32,
    pub precipitation: f32,
    pub wind: WorldWind3d,
    pub surface_targets: SurfaceAccumulationTargets3d,
    pub sun_direction: Vec3,
    pub sun_color: Color,
    pub sun_intensity: f32,
    pub sky_shadow_tint: Vec3,
    pub ambient_intensity: f32,
    pub lantern_intensity: f32,
    pub cloud_coverage: f32,
    pub hero_cloud_scale: f32,
    pub fog_density: f32,
    pub fog_color: Color,
    pub water_shallow: Color,
    pub water_deep: Color,
    pub caustic_strength: f32,
    pub sakura_rate: f32,
    pub firefly_rate: f32,
    pub maple_rate: f32,
    pub snow_rate: f32,
    pub spray_rate: f32,
    pub lut_primary: usize,
    pub lut_secondary: usize,
    pub lut_blend: f32,
}

impl SeasonClimate {
    #[must_use]
    pub fn evaluate(ctrl: &SeasonController) -> Self {
        let w = season_weights(ctrl.season_t);
        let temperature_c = w[0] * 14.5 + w[1] * 28.0 + w[2] * 12.0 + w[3] * -4.5;
        let moisture = w[0] * 0.62 + w[1] * 0.56 + w[2] * 0.48 + w[3] * 0.72;
        let precipitation = (w[0] * 0.14 + w[1] * 0.06 + w[2] * 0.18 + w[3] * 0.78).clamp(0.0, 1.0);

        let wind_speed = w[0] * 2.8 + w[1] * 2.1 + w[2] * 3.6 + w[3] * 3.2;
        let wind_angle = w[0] * 0.35 + w[1] * 0.85 + w[2] * -0.45 + w[3] * -0.95;
        let wind = WorldWind3d {
            direction: Vec2::new(wind_angle.cos(), wind_angle.sin()).normalize_or(Vec2::X),
            speed: wind_speed,
            gust_frequency: 0.42 + 0.20 * w[2] + 0.12 * w[3],
            gust_strength: 0.45 + 0.35 * w[2] + 0.25 * w[3],
            turbulence: 0.32 + 0.28 * w[2] + 0.22 * w[3],
            noise_scale: 42.0,
        };

        // Seasonal solar elevation baseline (Spring 39 deg, Summer 63 deg, Autumn 28 deg, Winter 19 deg).
        let noon_elev_deg = w[0] * 39.0 + w[1] * 63.0 + w[2] * 28.0 + w[3] * 19.0;
        let (
            elev_deg,
            azimuth_deg,
            tod_sun_scale,
            tod_sun_tint,
            tod_ambient_scale,
            tod_lantern_boost,
        ): (f32, f32, f32, Vec3, f32, f32) = match ctrl.time_of_day {
            TimeOfDay::Noon => (
                noon_elev_deg,
                -38.0,
                1.00,
                Vec3::new(1.00, 0.98, 0.94),
                1.00,
                0.25,
            ),
            TimeOfDay::GoldenHour => (
                (noon_elev_deg * 0.24).clamp(7.5, 14.0),
                -74.0,
                0.82,
                Vec3::new(1.00, 0.66, 0.38),
                0.72,
                0.82,
            ),
            TimeOfDay::BlueHour => (4.5, -84.0, 0.34, Vec3::new(0.92, 0.56, 0.48), 0.48, 1.35),
            TimeOfDay::Moonlight => (32.0, 56.0, 0.22, Vec3::new(0.56, 0.72, 1.00), 0.32, 1.55),
        };
        let elev = elev_deg.to_radians();
        let az = azimuth_deg.to_radians();
        let sun_from =
            Vec3::new(elev.cos() * az.sin(), elev.sin(), elev.cos() * az.cos()).normalize();
        let sun_direction = -sun_from;

        let season_sun = blend4(
            w,
            Vec3::new(1.00, 0.94, 0.87), // 5100K spring
            Vec3::new(1.00, 0.99, 0.95), // 5700K summer
            Vec3::new(1.00, 0.82, 0.62), // 4050K autumn
            Vec3::new(0.94, 0.95, 1.00), // 4700K crisp winter
        );
        let sun_rgb = season_sun * tod_sun_tint;
        let sun_color = Color::rgb(sun_rgb.x, sun_rgb.y, sun_rgb.z);
        let sun_intensity = (w[0] * 3.1 + w[1] * 3.7 + w[2] * 2.8 + w[3] * 2.35) * tod_sun_scale;

        let sky_shadow_tint = blend4(
            w,
            Vec3::new(0.56, 0.54, 0.74), // pale lavender-blue spring shadow
            Vec3::new(0.30, 0.52, 0.68), // deep cyan-blue summer shadow
            Vec3::new(0.42, 0.38, 0.66), // indigo-violet autumn shadow
            Vec3::new(0.36, 0.48, 0.80), // saturated blue-violet winter shadow
        );

        let ambient_intensity =
            (w[0] * 0.52 + w[1] * 0.60 + w[2] * 0.46 + w[3] * 0.56) * tod_ambient_scale;
        let lantern_intensity =
            (w[0] * 10.0 + w[1] * 7.5 + w[2] * 14.0 + w[3] * 20.0) * tod_lantern_boost;

        let cloud_coverage =
            (w[0] * 0.46 + w[1] * 0.58 + w[2] * 0.34 + w[3] * 0.62).clamp(0.15, 0.82);
        let hero_cloud_scale = w[0] * 0.82 + w[1] * 1.28 + w[2] * 0.62 + w[3] * 0.92;

        let fog_base = blend4(
            w,
            Vec3::new(0.68, 0.78, 0.86),
            Vec3::new(0.54, 0.76, 0.92),
            Vec3::new(0.76, 0.64, 0.56),
            Vec3::new(0.58, 0.68, 0.84),
        );
        let fog_rgb = match ctrl.time_of_day {
            TimeOfDay::Noon => fog_base,
            TimeOfDay::GoldenHour => fog_base.lerp(Vec3::new(0.86, 0.58, 0.42), 0.48),
            TimeOfDay::BlueHour => fog_base.lerp(Vec3::new(0.24, 0.32, 0.54), 0.68),
            TimeOfDay::Moonlight => fog_base.lerp(Vec3::new(0.10, 0.16, 0.30), 0.82),
        };
        let fog_color = Color::rgb(fog_rgb.x, fog_rgb.y, fog_rgb.z);
        let fog_density = 0.0020 + 0.0007 * w[0] + 0.0005 * w[2] + 0.0012 * w[3];

        let shallow_rgb = blend4(
            w,
            Vec3::new(0.20, 0.58, 0.50), // spring jade creek
            Vec3::new(0.16, 0.62, 0.64), // crystal emerald summer
            Vec3::new(0.32, 0.44, 0.36), // warm reflective autumn
            Vec3::new(0.14, 0.24, 0.34), // dark chilled winter flow
        );
        let deep_rgb = blend4(
            w,
            Vec3::new(0.05, 0.22, 0.24),
            Vec3::new(0.04, 0.24, 0.32),
            Vec3::new(0.08, 0.14, 0.16),
            Vec3::new(0.03, 0.07, 0.14),
        );
        let caustic_strength =
            (w[0] * 0.75 + w[1] * 1.15 + w[2] * 0.60 + w[3] * 0.22) * tod_sun_scale;

        let surface_targets = SurfaceAccumulationTargets3d {
            snow: ctrl.snow_state,
            wetness: ctrl.wetness_state,
            litter: ctrl.litter_state,
            frost: ctrl.frost_state,
        }
        .sanitized();

        let (lut_primary, lut_secondary, lut_blend) = season_lut_pair(ctrl.season_t);

        Self {
            weights: w,
            season_t: ctrl.season_t,
            time_of_day: ctrl.time_of_day,
            temperature_c,
            moisture,
            precipitation,
            wind,
            surface_targets,
            sun_direction,
            sun_color,
            sun_intensity,
            sky_shadow_tint,
            ambient_intensity,
            lantern_intensity,
            cloud_coverage,
            hero_cloud_scale,
            fog_density,
            fog_color,
            water_shallow: Color::rgb(shallow_rgb.x, shallow_rgb.y, shallow_rgb.z),
            water_deep: Color::rgb(deep_rgb.x, deep_rgb.y, deep_rgb.z),
            caustic_strength,
            sakura_rate: (w[0] * 260.0).max(0.0),
            firefly_rate: (w[1]
                * if matches!(ctrl.time_of_day, TimeOfDay::Noon) {
                    45.0
                } else {
                    150.0
                })
            .max(0.0),
            maple_rate: (w[2] * 220.0).max(0.0),
            snow_rate: (w[3] * 480.0).max(0.0),
            spray_rate: 90.0 * (1.0 - 0.65 * ctrl.frost_state),
            lut_primary,
            lut_secondary,
            lut_blend,
        }
    }

    /// Converts this climate snapshot into Nara's shared [`EnvironmentFrame3d`].
    #[must_use]
    pub fn to_environment_frame(&self) -> EnvironmentFrame3d {
        EnvironmentFrame3d {
            wind: self.wind,
            wind_phase: WindPhase3d::default(),
            climate_weights: self.weights,
            cyclic_phase: self.season_t,
            temperature_c: self.temperature_c,
            moisture: self.moisture,
            precipitation: self.precipitation,
            surface_targets: self.surface_targets,
        }
        .sanitized()
    }
}

#[inline]
fn blend4(w: [f32; 4], a: Vec3, b: Vec3, c: Vec3, d: Vec3) -> Vec3 {
    a * w[0] + b * w[1] + c * w[2] + d * w[3]
}

/// Generates four pre-resident Ghibli seasonal 3D color-grading LUTs (Spring, Summer, Autumn, Winter)
/// designed for zero-allocation continuous dual-LUT crossfading via [`ColorGradingSettings`].
#[must_use]
pub fn seasonal_luts() -> [ColorGradingLut; 4] {
    let recipes: [(Vec3, Vec3, Vec3, f32); 4] = [
        // (shadow_tint, midtone_gain, highlight_tint, saturation)
        // Spring: delicate blossom warmth + pastel sky lift
        (
            Vec3::new(0.98, 0.96, 1.04),
            Vec3::new(1.03, 1.00, 1.01),
            Vec3::new(1.04, 1.01, 0.99),
            1.06,
        ),
        // Summer: vivid emerald-cyan Ghibli film print
        (
            Vec3::new(0.93, 1.00, 1.05),
            Vec3::new(0.98, 1.03, 1.02),
            Vec3::new(1.03, 1.02, 0.97),
            1.12,
        ),
        // Autumn: golden-amber crimson warmth with cool indigo shadow lift
        (
            Vec3::new(0.96, 0.94, 1.07),
            Vec3::new(1.06, 0.99, 0.93),
            Vec3::new(1.08, 1.00, 0.91),
            1.10,
        ),
        // Winter: crisp cobalt-violet shadows keeping warm paper lanterns glowing amber
        (
            Vec3::new(0.91, 0.96, 1.09),
            Vec3::new(0.96, 0.99, 1.05),
            Vec3::new(1.02, 1.01, 0.98),
            1.03,
        ),
    ];
    recipes.map(|(shadow, mid, high, sat)| build_lut(16, shadow, mid, high, sat))
}

fn build_lut(size: u32, shadow: Vec3, mid: Vec3, high: Vec3, sat: f32) -> ColorGradingLut {
    let mut texels = Vec::with_capacity((size * size * size) as usize);
    let inv = 1.0 / (size - 1) as f32;
    for b in 0..size {
        for g in 0..size {
            for r in 0..size {
                let c = Vec3::new(r as f32 * inv, g as f32 * inv, b as f32 * inv);
                let luma = c.dot(Vec3::new(0.2126, 0.7152, 0.0722));
                let w_shadow = (1.0 - luma).powi(2);
                let w_high = luma * luma;
                let w_mid = (1.0 - w_shadow - w_high).max(0.0);
                let gain = shadow * w_shadow + mid * w_mid + high * w_high;
                let graded = c * gain;
                let g_luma = graded.dot(Vec3::new(0.2126, 0.7152, 0.0722));
                let out = (Vec3::splat(g_luma).lerp(graded, sat)).clamp(Vec3::ZERO, Vec3::ONE);
                texels.push([
                    (out.x * 255.0).round() as u8,
                    (out.y * 255.0).round() as u8,
                    (out.z * 255.0).round() as u8,
                    255,
                ]);
            }
        }
    }
    let mut lut = ColorGradingLut::try_new(size, texels).expect("16^3 seasonal LUT valid");
    lut.domain = LutDomain::Srgb;
    lut
}
