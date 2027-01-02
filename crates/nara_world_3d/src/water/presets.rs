//! Curated 3D water presets and unified CPU water surface sampling.

use nara_core::{Affine3A, Color, Vec2, Vec3};
use nara_render_data::RenderLayers;
use nara_render_data_3d::{
    OceanSpectrumConfig, River3d, RiverControlPoint3d, Water3d, WaterSample3d, WaterWaveModel,
    compose_water_sample, finite_water_bank_distance, river_channel_profile, world3d::Gerstner,
};
use nara_scene::WorldWind3d;

const RIVER_RIPPLE_AMPLITUDE: f32 = 0.035;

/// Curated physical and optical presets for authoring 3D water surfaces.
///
/// Each preset returns a ready-to-spawn [`Water3d`] component (and companion
/// [`OceanSpectrumConfig`] / [`River3d`] / [`WaterSurfaceSampler3d`] helpers)
/// tuned for realistic absorption, foam, roughness, and wave motion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WaterPreset3d {
    /// Sheltered freshwater pond or reflecting basin with crisp reflections and gentle ripples.
    StillPond,
    /// A sheltered HD-2D pond with three glint levels.
    PixelPond,
    /// Clear flowing mountain stream or canal with brisk surface ripples and shoreline foam.
    MountainRiver,
    /// Sheltered coastal harbor or bay with bounded Gerstner swells, emerald-teal absorption,
    /// crisp seawall contact foam, and mirror-like planar reflections.
    CoastalHarbor,
    /// Deep infinite open ocean driven by a three-cascade JONSWAP FFT wave spectrum.
    OpenOcean,
}

impl WaterPreset3d {
    /// All curated water presets in order from calmest to most energetic.
    pub const ALL: [Self; 5] = [
        Self::StillPond,
        Self::PixelPond,
        Self::MountainRiver,
        Self::CoastalHarbor,
        Self::OpenOcean,
    ];

    /// Builds a ready-to-use [`Water3d`] component for this preset.
    #[must_use]
    pub fn water(self) -> Water3d {
        match self {
            Self::StillPond => Water3d {
                size: Vec2::splat(24.0),
                subdivisions: 48,
                infinite_ocean: false,
                use_world_wind: false,
                shallow_color: Color::rgb(0.08, 0.42, 0.36),
                deep_color: Color::rgb(0.012, 0.065, 0.085),
                subsurface_color: Color::rgb(0.05, 0.56, 0.42),
                absorption: Vec3::new(0.65, 0.28, 0.18),
                foam_color: Color::rgb(0.88, 0.96, 0.95),
                foam_depth: 0.16,
                foam_decay_rate: 1.25,
                wave_model: WaterWaveModel::Gerstner,
                wave_amplitude: 0.018,
                wave_frequency: 1.85,
                wave_speed: 0.55,
                refraction_strength: 0.018,
                ssr_strength: 0.72,
                fresnel_f0: 0.022,
                roughness: 0.075,
                planar_reflection_flip_x: true,
                render_layers: RenderLayers::DEFAULT,
                ..Default::default()
            },
            Self::PixelPond => Water3d {
                pixel_ripple_texels_per_meter: 8.0,
                specular_steps: 3,
                wave_amplitude: 0.035,
                roughness: 0.16,
                ..Self::StillPond.water()
            },
            Self::MountainRiver => Water3d {
                size: Vec2::new(16.0, 64.0),
                subdivisions: 64,
                infinite_ocean: false,
                use_world_wind: true,
                shallow_color: Color::rgb(0.10, 0.52, 0.44),
                deep_color: Color::rgb(0.015, 0.095, 0.135),
                subsurface_color: Color::rgb(0.08, 0.72, 0.56),
                absorption: Vec3::new(0.55, 0.22, 0.12),
                foam_color: Color::rgb(0.92, 0.98, 0.98),
                foam_depth: 0.28,
                foam_decay_rate: 1.10,
                wave_model: WaterWaveModel::Gerstner,
                wave_amplitude: 0.045,
                wave_frequency: 2.15,
                wave_speed: 1.55,
                refraction_strength: 0.028,
                ssr_strength: 0.58,
                fresnel_f0: 0.02,
                roughness: 0.13,
                planar_reflection_flip_x: true,
                render_layers: RenderLayers::DEFAULT,
                ..Default::default()
            },
            Self::CoastalHarbor => Water3d {
                size: Vec2::new(240.0, 160.0),
                subdivisions: 96,
                infinite_ocean: true,
                use_world_wind: true,
                shallow_color: Color::rgb(0.075, 0.48, 0.39),
                deep_color: Color::rgb(0.010, 0.095, 0.145),
                subsurface_color: Color::rgb(0.035, 0.68, 0.48),
                absorption: Vec3::new(0.76, 0.27, 0.13),
                foam_color: Color::rgb(0.86, 0.96, 0.96),
                foam_depth: 0.44,
                foam_decay_rate: 0.80,
                wave_model: WaterWaveModel::Gerstner,
                wave_amplitude: 0.16,
                wave_frequency: 0.78,
                wave_speed: 1.05,
                refraction_strength: 0.024,
                ssr_strength: 0.68,
                fresnel_f0: 0.024,
                roughness: 0.14,
                planar_reflection_flip_x: true,
                render_layers: RenderLayers::DEFAULT,
                ..Default::default()
            },
            Self::OpenOcean => {
                let spectrum = self
                    .ocean_spectrum()
                    .expect("OpenOcean preset defines an FFT spectrum");
                Water3d {
                    size: Vec2::splat(256.0),
                    subdivisions: 96,
                    infinite_ocean: true,
                    use_world_wind: true,
                    shallow_color: Color::rgb(0.04, 0.34, 0.38),
                    deep_color: Color::rgb(0.005, 0.038, 0.085),
                    subsurface_color: Color::rgb(0.02, 0.58, 0.46),
                    absorption: Vec3::new(0.92, 0.34, 0.14),
                    foam_color: Color::rgb(0.88, 0.96, 0.98),
                    foam_depth: 0.48,
                    foam_decay_rate: 0.65,
                    wave_model: WaterWaveModel::FftSpectrum(spectrum),
                    wave_amplitude: 0.36,
                    wave_frequency: 0.52,
                    wave_speed: 1.0,
                    refraction_strength: 0.022,
                    ssr_strength: 0.62,
                    fresnel_f0: 0.02,
                    roughness: 0.17,
                    planar_reflection_flip_x: true,
                    render_layers: RenderLayers::DEFAULT,
                    ..Default::default()
                }
            }
        }
    }

    /// Returns the curated [`OceanSpectrumConfig`] for FFT ocean presets (`OpenOcean`).
    #[must_use]
    pub fn ocean_spectrum(self) -> Option<OceanSpectrumConfig> {
        match self {
            Self::OpenOcean => Some(OceanSpectrumConfig {
                resolution: 128,
                patch_size: 96.0,
                wind_speed: 12.5,
                wind_direction: Vec2::new(0.84, 0.54).normalize(),
                choppiness: 1.25,
                amplitude_scale: 1.0,
                foam_threshold: 0.32,
                foam_strength: 0.90,
                caustic_strength: 0.28,
                seed: 7,
                ..Default::default()
            }),
            Self::StillPond | Self::PixelPond | Self::MountainRiver | Self::CoastalHarbor => None,
        }
    }

    /// Creates a styled [`RiverControlPoint3d`] at `position` matching this preset's hydrology.
    #[must_use]
    pub fn river_control_point(self, position: Vec3) -> RiverControlPoint3d {
        match self {
            Self::StillPond | Self::PixelPond => RiverControlPoint3d {
                position,
                half_width: 4.5,
                bed_depth: 1.2,
                flow_speed: 0.15,
                rapids: 0.02,
                shoreline_ice_bias: 0.75,
                tint: Color::rgb(0.05, 0.30, 0.26),
                clarity: 0.82,
            },
            Self::MountainRiver => RiverControlPoint3d {
                position,
                half_width: 3.2,
                bed_depth: 0.95,
                flow_speed: 2.1,
                rapids: 0.55,
                shoreline_ice_bias: 0.35,
                tint: Color::rgb(0.06, 0.42, 0.38),
                clarity: 0.88,
            },
            Self::CoastalHarbor => RiverControlPoint3d {
                position,
                half_width: 12.0,
                bed_depth: 3.4,
                flow_speed: 0.75,
                rapids: 0.12,
                shoreline_ice_bias: 0.20,
                tint: Color::rgb(0.04, 0.34, 0.32),
                clarity: 0.65,
            },
            Self::OpenOcean => RiverControlPoint3d {
                position,
                half_width: 24.0,
                bed_depth: 8.0,
                flow_speed: 1.15,
                rapids: 0.25,
                shoreline_ice_bias: 0.05,
                tint: Color::rgb(0.02, 0.22, 0.28),
                clarity: 0.58,
            },
        }
    }

    /// Builds a [`River3d`] channel from world-space centerline points using this preset's styling.
    #[must_use]
    pub fn river(self, points: impl IntoIterator<Item = Vec3>) -> River3d {
        River3d {
            points: points
                .into_iter()
                .map(|position| self.river_control_point(position))
                .collect(),
            render_layers: RenderLayers::DEFAULT,
            hydrology_only: false,
        }
    }

    /// Creates a [`WaterSurfaceSampler3d`] configured with this preset's [`Water3d`] parameters.
    #[must_use]
    pub fn sampler(self) -> WaterSurfaceSampler3d {
        WaterSurfaceSampler3d::from_preset(self)
    }
}

impl From<WaterPreset3d> for Water3d {
    fn from(preset: WaterPreset3d) -> Self {
        preset.water()
    }
}

#[derive(Clone, Debug)]
struct CompiledRiverChannel {
    anchor: [f64; 3],
    stations: Vec<RiverControlPoint3d>,
}

/// Pure-CPU water surface sampler sharing the engine's exact Gerstner, FFT ocean swell,
/// and river spline math so buoyancy, vessels, buoys, and shoreline checks share one
/// authoritative source of truth.
#[derive(Clone, Debug)]
pub struct WaterSurfaceSampler3d {
    water: Option<Water3d>,
    evaluator: Option<nara_render_data_3d::WaterSurfaceEvaluator>,
    transform: Affine3A,
    tide_offset: f32,
    current_velocity: Vec3,
    wind: Option<WorldWind3d>,
    rivers: Vec<CompiledRiverChannel>,
}

impl Default for WaterSurfaceSampler3d {
    fn default() -> Self {
        Self::from_water(Water3d::default())
    }
}

impl WaterSurfaceSampler3d {
    fn refresh_surface(&mut self) {
        let transform = Affine3A::from_translation(Vec3::Y * self.tide_offset) * self.transform;
        self.evaluator = self
            .water
            .as_ref()
            .and_then(|water| water.prepare_surface(transform, self.wind));
    }

    /// Creates a sampler backed by a [`Water3d`] surface placed at the world origin.
    #[must_use]
    pub fn from_water(water: Water3d) -> Self {
        Self {
            water: Some(water),
            evaluator: water.prepare_surface(Affine3A::IDENTITY, None),
            transform: Affine3A::IDENTITY,
            tide_offset: 0.0,
            current_velocity: Vec3::ZERO,
            wind: None,
            rivers: Vec::new(),
        }
    }

    /// Creates a sampler from a curated [`WaterPreset3d`].
    #[must_use]
    pub fn from_preset(preset: WaterPreset3d) -> Self {
        Self::from_water(preset.water())
    }

    /// Creates a sampler backed solely by a [`River3d`] spline channel.
    #[must_use]
    pub fn from_river(river: River3d) -> Self {
        Self {
            water: None,
            evaluator: None,
            transform: Affine3A::IDENTITY,
            tide_offset: 0.0,
            current_velocity: Vec3::ZERO,
            wind: None,
            rivers: Vec::new(),
        }
        .with_river(river)
    }

    /// Sets the world-from-local affine transform of the primary [`Water3d`] body.
    #[must_use]
    pub fn with_transform(mut self, transform: Affine3A) -> Self {
        if transform.is_finite() && self.transform != transform {
            self.transform = transform;
            self.refresh_surface();
        }
        self
    }

    /// Sets the base Y elevation of the primary [`Water3d`] body without altering rotation or scale.
    #[must_use]
    pub fn with_base_height(mut self, base_height: f32) -> Self {
        if base_height.is_finite() && self.transform.translation.y != base_height {
            let translation = Vec3::from(self.transform.translation);
            self.transform.translation =
                Vec3::new(translation.x, base_height, translation.z).into();
            self.refresh_surface();
        }
        self
    }

    /// Applies an additive vertical tide surge offset in world units.
    #[must_use]
    pub fn with_tide_offset(mut self, tide_offset: f32) -> Self {
        let tide_offset = crate::sanitize::finite(tide_offset, 0.);
        if self.tide_offset != tide_offset {
            self.tide_offset = tide_offset;
            self.refresh_surface();
        }
        self
    }

    /// Adds a steady world-space ambient current velocity (in units per second).
    #[must_use]
    pub fn with_current(mut self, flow_velocity: Vec3) -> Self {
        self.current_velocity = if flow_velocity.is_finite() {
            flow_velocity
        } else {
            Vec3::ZERO
        };
        self
    }

    /// Supplies [`WorldWind3d`] so FFT spectrum queries match the rendered ocean wind.
    #[must_use]
    pub fn with_wind(mut self, wind: WorldWind3d) -> Self {
        if self.wind != Some(wind) {
            self.wind = Some(wind);
            self.refresh_surface();
        }
        self
    }

    /// Adds a [`River3d`] channel to be evaluated alongside any primary water body.
    #[must_use]
    pub fn with_river(mut self, river: River3d) -> Self {
        if let Some((anchor, stations)) = river.local_stations()
            && stations.len() >= 2
        {
            self.rivers.push(CompiledRiverChannel { anchor, stations });
        }
        self
    }

    /// Returns the primary [`Water3d`] configuration, if present.
    #[must_use]
    pub const fn water(&self) -> Option<&Water3d> {
        self.water.as_ref()
    }

    /// Returns the active vertical tide offset in world units.
    #[must_use]
    pub const fn tide_offset(&self) -> f32 {
        self.tide_offset
    }

    /// Returns the active ambient current velocity in world units per second.
    #[must_use]
    pub const fn current_velocity(&self) -> Vec3 {
        self.current_velocity
    }

    /// Returns a conservative upper bound on the primary water surface crest elevation
    /// (base height + tide offset + maximum wave crest amplitude).
    #[must_use]
    pub fn max_crest_height(&self) -> f32 {
        let base_y = Vec3::from(self.transform.translation).y + self.tide_offset;
        let Some(water) = &self.water else {
            return base_y + RIVER_RIPPLE_AMPLITUDE;
        };
        let y_scale = self.transform.transform_vector3(Vec3::Y).y.abs();
        let amplitude = match water.wave_model {
            WaterWaveModel::Gerstner => Gerstner::new(water, 0.0).amplitude,
            WaterWaveModel::FftSpectrum(config) => {
                let mut config = config.sanitized();
                if water.use_world_wind
                    && let Some(wind) = self.wind.filter(|wind| wind.speed.is_finite())
                {
                    config.wind_speed = wind.speed.clamp(0.0, 80.0);
                }
                config.max_crest_bound()
            }
        };
        base_y + amplitude * y_scale
    }

    /// Evaluates exact world-space water surface height, upward unit normal, velocity, depth,
    /// bank distance, and foam at `(x, y, z)` and `time` seconds.
    ///
    /// Returns `None` if `(x, y, z, time)` is non-finite or lies outside every configured
    /// finite water surface and river channel.
    #[must_use]
    pub fn sample(&self, x: f32, y: f32, z: f32, time: f32) -> Option<WaterSample3d> {
        if !x.is_finite() || !y.is_finite() || !z.is_finite() || !time.is_finite() {
            return None;
        }
        let mut best = self.sample_water_body(x, z, time);
        for river in &self.rivers {
            if let Some(candidate) = self.sample_river_channel(river, x, z, time)
                && best.is_none_or(|current| candidate.surface_y > current.surface_y)
            {
                best = Some(candidate);
            }
        }
        best
    }

    /// Convenience wrapper around [`Self::sample`] taking a world-space [`Vec3`].
    #[must_use]
    pub fn sample_point(&self, point: Vec3, time: f32) -> Option<WaterSample3d> {
        self.sample(point.x, point.y, point.z, time)
    }

    /// Evaluates [`Self::sample_point`], falling back to the calm base water plane if the
    /// query lies outside a finite surface or cannot be solved.
    #[must_use]
    pub fn sample_or_flat(&self, point: Vec3, time: f32) -> WaterSample3d {
        if let Some(sample) = self.sample_point(point, time) {
            return sample;
        }
        let height = Vec3::from(self.transform.translation).y + self.tide_offset;
        WaterSample3d {
            surface_y: f64::from(height),
            normal: Vec3::Y,
            velocity: self.current_velocity,
            depth: 0.0,
            bank_distance: 0.0,
            ice_thickness: 0.0,
            foam: 0.0,
        }
    }

    /// Evaluates a 4-probe vessel hull footprint (bow, stern, port, starboard) around
    /// `center_xz` rotated by `yaw` radians around `+Y`, returning a smooth hull elevation,
    /// upward unit pitch/roll normal, and average surface velocity.
    #[must_use]
    pub fn sample_hull_plane(
        &self,
        center_xz: Vec2,
        time: f32,
        half_length: f32,
        half_beam: f32,
        yaw: f32,
    ) -> Option<WaterSample3d> {
        if !center_xz.is_finite()
            || !time.is_finite()
            || !half_length.is_finite()
            || !half_beam.is_finite()
            || !yaw.is_finite()
        {
            return None;
        }
        let half_length = half_length.max(0.05);
        let half_beam = half_beam.max(0.05);
        let (sin_y, cos_y) = yaw.sin_cos();
        // Matches right-handed Quat::from_rotation_y(yaw) applied to +X (forward) and +Z (right).
        let forward = Vec2::new(cos_y, -sin_y);
        let right = Vec2::new(sin_y, cos_y);

        let bow_xz = center_xz + forward * half_length;
        let stern_xz = center_xz - forward * half_length;
        let starboard_xz = center_xz + right * half_beam;
        let port_xz = center_xz - right * half_beam;

        let bow = self.sample(bow_xz.x, 0.0, bow_xz.y, time)?;
        let stern = self.sample(stern_xz.x, 0.0, stern_xz.y, time)?;
        let starboard = self.sample(starboard_xz.x, 0.0, starboard_xz.y, time)?;
        let port = self.sample(port_xz.x, 0.0, port_xz.y, time)?;

        let surface_y =
            0.25 * (bow.surface_y + stern.surface_y + starboard.surface_y + port.surface_y);
        let bow_pos = Vec3::new(bow_xz.x, bow.surface_y as f32, bow_xz.y);
        let stern_pos = Vec3::new(stern_xz.x, stern.surface_y as f32, stern_xz.y);
        let starboard_pos = Vec3::new(starboard_xz.x, starboard.surface_y as f32, starboard_xz.y);
        let port_pos = Vec3::new(port_xz.x, port.surface_y as f32, port_xz.y);

        let pitch_vec = bow_pos - stern_pos;
        let roll_vec = starboard_pos - port_pos;
        let raw_normal = roll_vec.cross(pitch_vec).normalize_or(Vec3::Y);
        let normal = if raw_normal.y < 0.0 {
            -raw_normal
        } else {
            raw_normal
        };
        let velocity = 0.25 * (bow.velocity + stern.velocity + starboard.velocity + port.velocity);
        let depth = 0.25 * (bow.depth + stern.depth + starboard.depth + port.depth);
        let bank_distance = bow
            .bank_distance
            .min(stern.bank_distance)
            .min(starboard.bank_distance)
            .min(port.bank_distance);
        let ice_thickness = 0.25
            * (bow.ice_thickness
                + stern.ice_thickness
                + starboard.ice_thickness
                + port.ice_thickness);
        let foam = 0.25 * (bow.foam + stern.foam + starboard.foam + port.foam);
        Some(WaterSample3d {
            surface_y,
            normal,
            velocity,
            depth,
            bank_distance,
            ice_thickness,
            foam,
        })
    }

    fn sample_water_body(&self, x: f32, z: f32, time: f32) -> Option<WaterSample3d> {
        let water = self.water.as_ref()?;
        if !water.has_surface() {
            return None;
        }
        let (local_xz, sample) = self
            .evaluator
            .as_ref()?
            .evaluate(Vec2::new(x, z), f64::from(time))?;
        let world_from_local =
            Affine3A::from_translation(Vec3::Y * self.tide_offset) * self.transform;
        let bank = finite_water_bank_distance(water, world_from_local, local_xz)?;
        let normal = if sample.normal.y < 0.0 {
            -sample.normal
        } else {
            sample.normal
        }
        .normalize_or(Vec3::Y);
        Some(WaterSample3d {
            surface_y: f64::from(sample.height),
            normal,
            velocity: sample.velocity + self.current_velocity,
            depth: if water.infinite_ocean {
                64.0
            } else {
                bank.clamp(0.0, 4.0)
            },
            bank_distance: bank,
            ice_thickness: 0.0,
            foam: sample.foam,
        })
    }

    fn sample_river_channel(
        &self,
        river: &CompiledRiverChannel,
        x: f32,
        z: f32,
        time: f32,
    ) -> Option<WaterSample3d> {
        let local_xz = Vec2::new(
            (f64::from(x) - river.anchor[0]) as f32,
            (f64::from(z) - river.anchor[2]) as f32,
        );
        let mut closest: Option<(f32, f64, Vec3, f32, f32, f32, f32)> = None;
        for pair in river.stations.windows(2) {
            let a = pair[0];
            let b = pair[1];
            let a_xz = Vec2::new(a.position.x, a.position.z);
            let b_xz = Vec2::new(b.position.x, b.position.z);
            let seg = b_xz - a_xz;
            let len_sq = seg.length_squared();
            if len_sq <= 1e-8 {
                continue;
            }
            let t = ((local_xz - a_xz).dot(seg) / len_sq).clamp(0.0, 1.0);
            let across = (local_xz - a_xz.lerp(b_xz, t)).length();
            let half_width = (a.half_width + (b.half_width - a.half_width) * t).max(0.0);
            if across > half_width {
                continue;
            }
            if closest.is_some_and(|(best_across, ..)| across >= best_across) {
                continue;
            }
            let base_y = river.anchor[1]
                + f64::from(a.position.y + (b.position.y - a.position.y) * t)
                + f64::from(self.tide_offset);
            let tangent = (b.position - a.position).try_normalize().unwrap_or(Vec3::Z);
            let profile = river_channel_profile(across, half_width);
            let flow_speed = (a.flow_speed + (b.flow_speed - a.flow_speed) * t) * profile;
            let bed_depth = (a.bed_depth + (b.bed_depth - a.bed_depth) * t).max(0.0) * profile;
            let rapids = (a.rapids + (b.rapids - a.rapids) * t).clamp(0.0, 1.0);
            closest = Some((
                across,
                base_y,
                tangent,
                flow_speed,
                bed_depth,
                half_width - across,
                rapids,
            ));
        }

        let (_, base_y, tangent, flow_speed, depth, bank_distance, foam) = closest?;
        let ripple_water = Water3d {
            wave_amplitude: RIVER_RIPPLE_AMPLITUDE,
            ..Default::default()
        };
        let gerstner = Gerstner::new(&ripple_water, f64::from(time));
        let (ripple_pos, dx, dz, ripple_vel) = gerstner.evaluate(Vec2::new(x, z));
        let ripple_normal = dz.cross(dx).normalize_or(Vec3::Y);
        let side = Vec3::new(-tangent.z, 0.0, tangent.x).normalize_or(Vec3::X);
        let mut slope_normal = side.cross(tangent).normalize_or(Vec3::Y);
        if slope_normal.y < 0.0 {
            slope_normal = -slope_normal;
        }
        let base_sample = WaterSample3d {
            surface_y: base_y,
            normal: slope_normal,
            velocity: tangent * flow_speed + self.current_velocity,
            depth,
            bank_distance,
            ice_thickness: 0.0,
            foam,
        };
        let ripple_sample = WaterSample3d {
            surface_y: f64::from(ripple_pos.y),
            normal: ripple_normal,
            velocity: ripple_vel,
            ..Default::default()
        };
        Some(compose_water_sample(base_sample, ripple_sample))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_presets_produce_finite_physically_sane_water_configs() {
        for preset in WaterPreset3d::ALL {
            let water = preset.water();
            assert!(water.has_surface(), "{preset:?} must have a surface");
            assert!(water.size.is_finite() && water.size.min_element() > 0.0);
            assert!(water.subdivisions >= 16);
            assert!(water.absorption.is_finite() && water.absorption.min_element() > 0.0);
            assert!(water.foam_depth.is_finite() && water.foam_depth > 0.0);
            assert!(water.foam_decay_rate.is_finite() && water.foam_decay_rate > 0.0);
            assert!(water.wave_amplitude.is_finite() && water.wave_amplitude >= 0.0);
            assert!(water.wave_frequency.is_finite() && water.wave_frequency > 0.0);
            assert!(water.wave_speed.is_finite() && water.wave_speed > 0.0);
            assert!((0.0..=1.0).contains(&water.refraction_strength));
            assert!((0.0..=1.0).contains(&water.ssr_strength));
            assert!((0.0..=1.0).contains(&water.fresnel_f0));
            assert!((0.045..=1.0).contains(&water.roughness));
            assert!(water.planar_reflection_flip_x);
            assert_eq!(Water3d::from(preset), water);

            if preset == WaterPreset3d::OpenOcean {
                assert!(water.infinite_ocean);
                assert!(matches!(water.wave_model, WaterWaveModel::FftSpectrum(_)));
                assert!(preset.ocean_spectrum().is_some());
            } else {
                assert!(matches!(water.wave_model, WaterWaveModel::Gerstner));
                assert!(preset.ocean_spectrum().is_none());
            }
        }
        assert!(
            WaterPreset3d::StillPond.water().wave_amplitude
                < WaterPreset3d::CoastalHarbor.water().wave_amplitude
        );
        assert!(
            WaterPreset3d::StillPond.water().roughness < WaterPreset3d::OpenOcean.water().roughness
        );
    }

    #[test]
    fn sampler_evaluates_exact_gerstner_height_normal_tide_current_and_submergence() {
        let water = WaterPreset3d::CoastalHarbor.water();
        let base_y = -1.0_f32;
        let tide = 1.35_f32;
        let current = Vec3::new(0.4, 0.0, 1.25);
        let sampler = WaterSurfaceSampler3d::from_water(water)
            .with_base_height(base_y)
            .with_tide_offset(tide)
            .with_current(current);

        let time = 4.25_f32;
        let query_xz = Vec2::new(6.5, -4.2);
        let expected_transform = Affine3A::from_translation(Vec3::Y * (base_y + tide));
        let expected = water
            .sample_transformed_surface(expected_transform, query_xz, f64::from(time))
            .unwrap();

        let above_y = expected.height + 1.5;
        let above = sampler
            .sample(query_xz.x, above_y, query_xz.y, time)
            .unwrap();
        assert!((above.surface_y as f32 - expected.height).abs() < 1e-5);
        assert!(above.normal.is_normalized() && above.normal.y > 0.5);
        assert!(above.normal.abs_diff_eq(expected.normal, 1e-5));
        assert!(
            above
                .velocity
                .abs_diff_eq(expected.velocity + current, 1e-5)
        );
        assert!(!above.is_submerged(f64::from(above_y)));
        assert_eq!(above.submersion(f64::from(above_y)), 0.0);

        let below_y = expected.height - 0.85;
        let below = sampler
            .sample(query_xz.x, below_y, query_xz.y, time)
            .unwrap();
        assert!(below.is_submerged(f64::from(below_y)));
        assert!((below.submersion(f64::from(below_y)) as f32 - 0.85).abs() < 1e-5);
        assert!(below.surface_y as f32 <= sampler.max_crest_height() + 1e-4);
    }

    #[test]
    fn sampler_respects_finite_bounds_rivers_and_hull_plane_orientation() {
        let pond = WaterPreset3d::StillPond.sampler();
        assert!(pond.sample(0.0, 0.0, 0.0, 1.0).is_some());
        assert!(pond.sample(500.0, 0.0, 0.0, 1.0).is_none());
        assert!(pond.sample(f32::NAN, 0.0, 0.0, 1.0).is_none());

        let river = WaterPreset3d::MountainRiver.river([
            Vec3::new(0.0, 10.0, 0.0),
            Vec3::new(0.0, 9.0, 10.0),
            Vec3::new(0.0, 8.0, 20.0),
        ]);
        let river_sampler = WaterSurfaceSampler3d::from_river(river).with_tide_offset(0.5);
        let mid = river_sampler.sample(0.0, 8.0, 10.0, 2.0).unwrap();
        assert!((mid.surface_y as f32 - 9.5).abs() <= RIVER_RIPPLE_AMPLITUDE + 0.02);
        assert!(mid.normal.is_normalized() && mid.normal.y > 0.9);
        assert!(mid.velocity.z > 1.5, "{:?}", mid.velocity);
        assert!(mid.is_submerged(8.0) && mid.submersion(8.0) > 1.0);
        assert!(river_sampler.sample(20.0, 8.0, 10.0, 2.0).is_none());

        let harbor = WaterPreset3d::CoastalHarbor
            .sampler()
            .with_base_height(-1.0)
            .with_tide_offset(0.8);
        let hull = harbor
            .sample_hull_plane(Vec2::new(11.0, 12.0), 3.5, 2.6, 1.0, 0.4)
            .unwrap();
        assert!(hull.surface_y.is_finite());
        assert!(hull.normal.is_normalized() && hull.normal.y > 0.7);
        assert!(hull.velocity.is_finite());

        let ocean = WaterPreset3d::OpenOcean.sampler();
        let ocean_sample = ocean.sample(15.0, -2.0, -8.0, 5.0).unwrap();
        assert!(ocean_sample.surface_y.is_finite());
        assert!(ocean_sample.normal.is_normalized() && ocean_sample.normal.y > 0.0);
        assert!(ocean_sample.is_submerged(-2.0));
    }

    #[test]
    fn swell_only_and_wind_plus_swell_crest_bounds_and_spray_are_conservative() {
        let swell_only = Water3d {
            infinite_ocean: true,
            use_world_wind: false,
            wave_model: WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
                wind_speed: 0.0,
                swell_strength: 1.0,
                swell_wavelength: 32.0,
                ..Default::default()
            }),
            ..Default::default()
        };
        let swell_sampler = WaterSurfaceSampler3d::from_water(swell_only);
        let swell_bound = swell_sampler.max_crest_height();
        assert!(swell_bound > 0.5, "pure swell bound too low: {swell_bound}");
        for i in 0..40 {
            let sample = swell_sampler
                .sample(
                    i as f32 * 2.1 - 30.0,
                    0.0,
                    i as f32 * -1.7 + 15.0,
                    i as f32 * 0.25,
                )
                .unwrap();
            assert!(
                (sample.surface_y as f32) <= swell_bound,
                "pure swell sample {} exceeded max_crest_height {swell_bound}",
                sample.surface_y
            );
        }
        let mut emitter = swell_only.default_spray_emitter();
        let spray_crest = swell_only.sync_spray_emitter(
            &nara_scene::spatial::GlobalTransform::IDENTITY,
            &WorldWind3d {
                speed: 0.0,
                ..Default::default()
            },
            &nara_render_data_3d::WorldInteractorState3d::default(),
            &mut emitter,
        );
        assert!(spray_crest > 0.2 && emitter.spawn_rate > 0.0);

        let wind_only = Water3d {
            infinite_ocean: true,
            use_world_wind: false,
            wave_model: WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
                wind_speed: 10.0,
                swell_strength: 0.0,
                ..Default::default()
            }),
            ..Default::default()
        };
        let wind_plus_swell = Water3d {
            wave_model: WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
                wind_speed: 10.0,
                swell_strength: 1.0,
                swell_wavelength: 32.0,
                ..Default::default()
            }),
            ..wind_only
        };
        let combined_bound = WaterSurfaceSampler3d::from_water(wind_plus_swell).max_crest_height();
        assert!(
            combined_bound > WaterSurfaceSampler3d::from_water(wind_only).max_crest_height()
                && combined_bound > swell_bound
        );
    }
}

#[test]
fn ocean_crest_ignores_invalid_wind() {
    let mut water = WaterPreset3d::OpenOcean.water();
    water.use_world_wind = true;
    let sampler = WaterSurfaceSampler3d::from_water(water);
    let expected = sampler.max_crest_height();
    assert!(expected > 0.);
    assert_eq!(
        sampler
            .with_wind(WorldWind3d {
                speed: f32::NAN,
                ..Default::default()
            })
            .max_crest_height(),
        expected
    );
}

#[test]
fn fft_sampler_refreshes_when_placement_or_wind_changes() {
    let water = WaterPreset3d::OpenOcean.water();
    let wind = WorldWind3d {
        speed: 7.,
        ..Default::default()
    };
    let sampler = WaterSurfaceSampler3d::from_water(water)
        .with_transform(Affine3A::from_translation(Vec3::X * -8192.))
        .with_base_height(3.)
        .with_tide_offset(0.5)
        .with_wind(wind);
    let reference = water
        .prepare_surface(
            Affine3A::from_translation(Vec3::new(-8192., 3.5, 0.)),
            Some(wind),
        )
        .unwrap();
    for i in 0..20 {
        let xz = Vec2::new(i as f32 * 0.03, -1.25);
        let sample = sampler.sample(xz.x, 0., xz.y, 1.5).unwrap();
        let expected = reference.evaluate(xz, 1.5).unwrap().1;
        assert_eq!(sample.surface_y as f32, expected.height);
        assert!(sample.normal.distance(expected.normal) < 1e-6);
    }
}

#[test]
fn sampler_matches_hydrology_field_on_scaled_finite_water_and_river_bank_profile() {
    use nara_render_data_3d::{HydrologyField3d, HydrologyWaterBody3d};
    use nara_scene::EnvironmentFrame3d;

    // 1. Scaled finite water body: world-space bank distance and depth must match exactly.
    let water = Water3d {
        size: Vec2::new(4.0, 4.0),
        wave_amplitude: 0.0,
        ..Default::default()
    };
    let transform = Affine3A::from_scale(Vec3::new(3.0, 1.0, 2.0));
    let sampler = WaterSurfaceSampler3d::from_water(water).with_transform(transform);
    let mut field = HydrologyField3d::default();
    field.rebuild(
        [],
        [HydrologyWaterBody3d {
            water,
            world_from_local: transform,
            origin_offset: [0.0; 3],
            seconds: 0.0,
            wind: None,
        }],
        EnvironmentFrame3d::default(),
    );
    // World point x = 5.0 is 1.0 m from the scaled X bank at x = 6.0 (vs 0.333 in local space).
    let s_preset = sampler.sample(5.0, 0.0, 0.0, 0.0).unwrap();
    let s_field = field.sample([5.0, 0.0, 0.0]).unwrap();
    assert!((s_preset.bank_distance - 1.0).abs() < 1.0e-5);
    assert!((s_preset.bank_distance - s_field.bank_distance).abs() < 1.0e-5);
    assert!((s_preset.depth - s_field.depth).abs() < 1.0e-5);

    // 2. River cross-section near bank: depth and flow speed both attenuate by parabolic profile.
    let river = River3d {
        points: vec![
            RiverControlPoint3d {
                position: Vec3::ZERO,
                half_width: 4.0,
                bed_depth: 2.0,
                flow_speed: 2.0,
                ..Default::default()
            },
            RiverControlPoint3d {
                position: Vec3::new(0.0, 0.0, 20.0),
                half_width: 4.0,
                bed_depth: 2.0,
                flow_speed: 2.0,
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let river_sampler = WaterSurfaceSampler3d::from_river(river.clone());
    field.rebuild([&river], [], EnvironmentFrame3d::default());
    // At x = 3.9 (0.1 m from bank), profile = 1 - (3.9/4)^2 = 0.049375.
    let bank_preset = river_sampler.sample(3.9, 0.0, 10.0, 0.0).unwrap();
    let bank_field = field.sample_river([3.9, 0.0, 10.0]).unwrap();
    assert!((bank_preset.depth - bank_field.depth).abs() < 1.0e-4);
    assert!((bank_preset.bank_distance - bank_field.bank_distance).abs() < 1.0e-4);
    // Ripple orbital velocity is tiny (<= ~0.04 m/s), so bank velocity must be strongly attenuated
    // matching HydrologyField3d (~0.10 m/s), NOT full 2.0 m/s centerline speed.
    assert!(
        (bank_preset.velocity.z - bank_field.velocity.z).abs() < 0.08
            && bank_preset.velocity.z < 0.25,
        "bank flow must attenuate by profile: preset={:?} field={:?}",
        bank_preset.velocity,
        bank_field.velocity
    );
}
