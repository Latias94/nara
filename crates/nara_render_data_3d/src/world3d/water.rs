use super::{
    GRAVITY, Gerstner, OceanSpectrumConfig, WaterWaveModel, WorldInteractorState3d, horizontal,
    surface_eval::xz_vector,
};
use crate::{GpuParticleEmitter3d, GpuParticleSpawnShape3d, sanitize::finite_or as finite};
use nara_core::{Affine3A, Color, Vec2, Vec3};
use nara_ecs::Component;
use nara_reflect::{Schema, SchemaValue};
use nara_render_data::{RenderLayers, RenderQualityTier};
use nara_scene::{
    WorldWind3d,
    spatial::{GlobalTransform, Transform},
};
use std::f32::consts::TAU;

/// Local dimensions before applying the full affine transform. Cylinders follow local Y;
/// hulls orient bow along `+Z`, stern along `-Z`, beam along `±X`, and keel-to-deck along `+Y`.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub enum WaterExclusionShape3d {
    #[schema(discriminant = 0)]
    Box { half_extents: Vec3 },
    #[schema(discriminant = 1)]
    Cylinder { radius: f32, half_height: f32 },
    #[schema(discriminant = 2)]
    Hull {
        half_length: f32,
        half_beam: f32,
        keel_y: f32,
        deck_y: f32,
        bow_power: f32,
        stern_power: f32,
        transom_ratio: f32,
        wall_inset: f32,
    },
}

/// Evaluates the closed-form analytic signed distance (negative inside) for an open-top
/// [`WaterExclusionShape3d::Hull`] in hull-local coordinates (`+Z` bow, `+X` beam, `+Y` up).
/// Mirrors the WGSL implementation in `water.wesl` to keep CPU hydrology, waterline evaluation,
/// and GPU rendering bit-consistent.
impl WaterExclusionShape3d {
    /// Returns the analytic signed distance (negative inside) when `self` is a valid `Hull`.
    #[must_use]
    pub fn hull_sdf_local(&self, local: Vec3) -> Option<f32> {
        let Self::Hull {
            half_length,
            half_beam,
            keel_y,
            deck_y,
            bow_power,
            stern_power,
            transom_ratio,
            wall_inset,
        } = *self
        else {
            return None;
        };
        if ![
            half_length,
            half_beam,
            keel_y,
            deck_y,
            bow_power,
            stern_power,
            transom_ratio,
            wall_inset,
        ]
        .into_iter()
        .all(f32::is_finite)
            || half_length <= 0.0
            || half_beam <= 0.0
            || deck_y <= keel_y
        {
            return None;
        }
        let inset = wall_inset.max(0.0);
        let inner_keel = keel_y + inset;
        let inner_len = (half_length - inset).max(0.0);
        let d_y = (local.y - deck_y).max(inner_keel - local.y);
        let d_z = local.z.abs() - inner_len;
        let u = (local.z / half_length.max(1.0e-5)).clamp(-1.0, 1.0);
        let transom = transom_ratio.clamp(0.0, 1.0);
        let plan = if u >= 0.0 {
            (1.0 - u.powf(bow_power.clamp(0.25, 12.0))).max(0.0)
        } else {
            transom + (1.0 - transom) * (1.0 - (-u).powf(stern_power.clamp(0.25, 12.0))).max(0.0)
        };
        let v_t = ((local.y - keel_y) / (deck_y - keel_y).max(1.0e-5)).clamp(0.0, 1.0);
        let half_w = (half_beam * plan * v_t.sqrt() - inset).max(0.0);
        let d_x = local.x.abs() - half_w;
        Some(d_x.max(d_y).max(d_z))
    }
}

/// Keeps matching water surfaces and buoyancy probes dry inside the closed volume.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.WaterExclusion3d",
    version = 1,
    group = "World",
    default,
    authoring_initial
)]
#[require(Transform, nara_scene::spatial::Visibility)]
pub struct WaterExclusion3d {
    pub shape: WaterExclusionShape3d,
    pub enabled: bool,
    /// Affects water bodies and river ribbons sharing at least one layer.
    pub render_layers: RenderLayers,
}

impl Default for WaterExclusion3d {
    fn default() -> Self {
        Self {
            shape: WaterExclusionShape3d::Box {
                half_extents: Vec3::ONE,
            },
            enabled: true,
            render_layers: RenderLayers::ALL,
        }
    }
}

impl WaterExclusion3d {
    /// Valid local bounds shared by simulation and render extraction.
    pub fn half_extents(&self) -> Option<Vec3> {
        let half = match self.shape {
            WaterExclusionShape3d::Box { half_extents } => half_extents,
            WaterExclusionShape3d::Cylinder {
                radius,
                half_height,
            } => Vec3::new(radius, half_height, radius),
            WaterExclusionShape3d::Hull {
                half_length,
                half_beam,
                keel_y,
                deck_y,
                bow_power,
                stern_power,
                transom_ratio,
                wall_inset,
            } => {
                if ![
                    half_length,
                    half_beam,
                    keel_y,
                    deck_y,
                    bow_power,
                    stern_power,
                    transom_ratio,
                    wall_inset,
                ]
                .into_iter()
                .all(f32::is_finite)
                    || deck_y <= keel_y
                {
                    return None;
                }
                Vec3::new(half_beam, 0.5 * (deck_y - keel_y), half_length)
            }
        };
        (self.enabled && half.is_finite() && half.min_element() > 0.0).then_some(half)
    }

    /// Both arguments must use the same world origin. Singular transforms never exclude water.
    pub fn contains_world_point(&self, world_point: Vec3, inverse_transform: Affine3A) -> bool {
        let Some(half) = self.half_extents() else {
            return false;
        };
        let determinant = inverse_transform.matrix3.determinant();
        if !inverse_transform.is_finite() || !determinant.is_finite() || determinant == 0.0 {
            return false;
        }
        let local = inverse_transform.transform_point3(world_point);
        match self.shape {
            WaterExclusionShape3d::Box { .. } => local.abs().cmple(half).all(),
            WaterExclusionShape3d::Cylinder { radius, .. } => {
                local.abs().cmple(half).all()
                    && (horizontal(local) / radius).length_squared() <= 1.0
            }
            WaterExclusionShape3d::Hull { .. } => self
                .shape
                .hull_sdf_local(local)
                .is_some_and(|sdf| sdf <= 0.0),
        }
    }
}

/// A local XZ water surface, optionally rendered as a camera-centered ocean.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.Water3d",
    version = 1,
    group = "World",
    default,
    authoring_initial
)]
#[require(Transform)]
pub struct Water3d {
    /// Undisplaced size of the finite surface.
    pub size: Vec2,
    pub subdivisions: u32,
    /// Extend the surface with a camera-centered clipmap.
    pub infinite_ocean: bool,
    /// Use the view's mean global wind for the FFT spectrum and foam drift.
    /// CPU surface queries use the authored spectrum wind.
    pub use_world_wind: bool,
    /// Linear reflectance of the shallow water body.
    pub shallow_color: Color,
    /// Linear reflectance of the deep water body.
    pub deep_color: Color,
    /// Linear tint of sunlight transmitted through wave crests.
    pub subsurface_color: Color,
    /// Per-channel Beer-Lambert extinction in inverse world units.
    pub absorption: Vec3,
    /// Linear diffuse reflectance of contact, crest and wake foam.
    pub foam_color: Color,
    /// Maximum perpendicular distance from the water surface that receives contact foam.
    pub foam_depth: f32,
    /// Exponential decay rate of crest and wake foam, in inverse seconds.
    pub foam_decay_rate: f32,
    pub wave_model: WaterWaveModel,
    pub wave_amplitude: f32,
    /// Base wave number in radians per local unit.
    pub wave_frequency: f32,
    /// Gerstner base phase velocity in radians per virtual second, or FFT time multiplier.
    pub wave_speed: f32,
    /// Maximum distortion scale relative to the viewport dimensions.
    pub refraction_strength: f32,
    /// Screen-space reflection strength. Set to zero to disable it.
    #[schema(range(min_inclusive = 0.0, max_inclusive = 1.0))]
    pub ssr_strength: f32,
    pub fresnel_f0: f32,
    pub roughness: f32,
    /// Mirrors the reflection UV horizontally (`1 - u`), matching standard right-handed
    /// mirrored reflection cameras. Set `false` if the reflection target is pre-flipped.
    pub planar_reflection_flip_x: bool,
    /// Quantizes water ripple evaluation to a world-space texel grid (texels per meter).
    /// Zero preserves smooth analytical water.
    #[schema(default)]
    pub pixel_ripple_texels_per_meter: f32,
    /// Quantizes direct specular highlights into discrete pixel-art steps.
    /// Zero preserves smooth GGX specular shading.
    #[schema(default)]
    pub specular_steps: u32,
    /// Raymarches FFT ocean crests at the vertex stage to self-shadow troughs and compute
    /// optical thickness for Beer-Lambert crest translucency.
    #[schema(default = true)]
    pub wave_self_shadow: bool,
    pub render_layers: RenderLayers,
}

impl Default for Water3d {
    fn default() -> Self {
        Self {
            size: Vec2::splat(20.0),
            subdivisions: 32,
            infinite_ocean: false,
            use_world_wind: true,
            shallow_color: Color::rgb(0.06, 0.45, 0.38),
            deep_color: Color::rgb(0.008, 0.055, 0.10),
            subsurface_color: Color::rgb(0.025, 0.72, 0.43),
            absorption: Vec3::new(0.8, 0.30, 0.14),
            foam_color: Color::rgb(0.82, 0.95, 0.94),
            foam_depth: 0.35,
            foam_decay_rate: 0.85,
            wave_model: WaterWaveModel::Gerstner,
            wave_amplitude: 0.10,
            wave_frequency: 1.2,
            wave_speed: 1.0,
            refraction_strength: 0.025,
            ssr_strength: 0.65,
            fresnel_f0: 0.02,
            roughness: 0.16,
            planar_reflection_flip_x: true,
            pixel_ripple_texels_per_meter: 0.0,
            specular_steps: 0,
            wave_self_shadow: true,
            render_layers: RenderLayers::DEFAULT,
        }
    }
}

/// Resolves the mesh side used for a finite surface or a clipmap with even-aligned holes.
#[must_use]
pub fn resolve_water_subdivisions(subdivisions: u32, infinite_ocean: bool) -> u32 {
    if infinite_ocean {
        subdivisions.clamp(16, 128).next_multiple_of(4)
    } else {
        subdivisions.clamp(2, 256)
    }
}

impl Water3d {
    render_setters!(
        with_size(size: Vec2),
        with_subdivisions(subdivisions: u32),
        with_infinite_ocean(infinite_ocean: bool),
        with_wave_model(wave_model: WaterWaveModel),
        with_wave_amplitude(wave_amplitude: f32),
        with_wave_frequency(wave_frequency: f32),
        with_wave_speed(wave_speed: f32),
        with_refraction_strength(refraction_strength: f32),
        with_ssr_strength(ssr_strength: f32),
        with_roughness(roughness: f32),
        with_pixel_ripple_texels_per_meter(pixel_ripple_texels_per_meter: f32),
        with_specular_steps(specular_steps: u32),
        with_wave_self_shadow(wave_self_shadow: bool),
        with_render_layers(render_layers: RenderLayers),
    );

    pub fn for_quality_tier(tier: RenderQualityTier) -> Self {
        Self::default().with_quality_tier(tier)
    }

    /// Scales the water grid's linear resolution by the quality tier. The reflection target
    /// belongs to the camera and must be sized separately using the same reflection resolution
    /// scale.
    #[must_use]
    pub fn with_quality_tier(mut self, tier: RenderQualityTier) -> Self {
        let base = resolve_water_subdivisions(self.subdivisions, self.infinite_ocean);
        let scaled =
            (f64::from(base) * f64::from(tier.reflection_resolution_scale())).round() as u32;
        self.subdivisions = resolve_water_subdivisions(scaled, self.infinite_ocean);
        if matches!(tier, RenderQualityTier::Low) {
            self.wave_self_shadow = false;
        }
        self
    }

    /// Resolves the time and wind shared by rendering and buoyancy on this surface.
    pub fn environment_inputs(
        &self,
        snapshot: nara_scene::spatial::wind3d::EnvironmentSnapshot3d,
        seconds: f64,
    ) -> (f64, Option<WorldWind3d>) {
        if self.use_world_wind
            && let Some(wind) = snapshot.authored_wind()
        {
            return (
                snapshot.current(seconds).wind_phase.virtual_seconds(),
                Some(wind),
            );
        }
        (seconds, None)
    }

    pub fn has_surface(&self) -> bool {
        self.infinite_ocean || (self.size.is_finite() && self.size.min_element() > 0.0)
    }

    /// Creates a short-lived foam spray emitter. Use it on the water body or place it near
    /// the player or vessel for a large ocean. Synchronize it before the particle spawn system.
    pub fn default_spray_emitter(&self) -> GpuParticleEmitter3d {
        let mut emitter = GpuParticleEmitter3d {
            max_particles: 4_096,
            lifetime_range: Vec2::new(0.35, 1.1),
            gravity: -Vec3::Y * GRAVITY,
            drag: 0.75,
            wind_influence: 0.06,
            start_size: 0.22,
            end_size: 0.09,
            start_color: Color::rgba(0.85, 0.97, 0.95, 0.8),
            end_color: Color::rgba(0.75, 0.92, 0.91, 0.0),
            restitution: 0.08,
            soft_depth: 0.12,
            ..Default::default()
        };
        self.sync_spray_emitter(
            &GlobalTransform::IDENTITY,
            &WorldWind3d::default(),
            &WorldInteractorState3d::default(),
            &mut emitter,
        );
        emitter
    }

    /// Updates an emitter above this water from the sea state, wind and nearby moving hulls.
    /// `transform` is the emitter's anchor on the mean plane. Returns the estimated local
    /// crest height so the caller can place the emitter's center in the spray layer.
    /// Call once per simulation update to queue bursts from the current hull velocities.
    pub fn sync_spray_emitter(
        &self,
        transform: &GlobalTransform,
        wind: &WorldWind3d,
        interactors: &WorldInteractorState3d,
        emitter: &mut GpuParticleEmitter3d,
    ) -> f32 {
        if !transform.affine().is_finite() || !transform.rotation().is_normalized() {
            emitter.spawn_rate = 0.0;
            return 0.0;
        }
        let air_speed = finite(wind.speed, 0.0).clamp(0.0, 80.0);
        let (crest, breaking) = match self.wave_model {
            WaterWaveModel::Gerstner => {
                let waves = Gerstner::new(self, 0.0);
                let steepness = waves.amplitude * waves.frequency;
                (waves.amplitude, (steepness - 0.22).clamp(0.0, 2.0))
            }
            WaterWaveModel::FftSpectrum(config) => {
                let mut config = config.sanitized();
                if self.use_world_wind {
                    config.wind_speed = air_speed;
                }
                let (peak, alpha) = config.peak_and_alpha();
                let wind_crest = if config.wind_speed > 0.0 {
                    (alpha * 0.35).sqrt() * GRAVITY * config.amplitude_scale / peak.powi(2)
                } else {
                    0.0
                };
                let swell_crest = 0.45 * config.swell_strength * config.amplitude_scale;
                let crest = wind_crest + swell_crest;
                let wind_steepness = wind_crest * peak.powi(2) / GRAVITY * config.choppiness;
                let swell_steepness =
                    swell_crest * (TAU / config.swell_wavelength) * config.choppiness;
                let steepness = wind_steepness + swell_steepness;
                (crest, (steepness * 7.0).min(2.0) * config.foam_strength)
            }
        };
        let crest = crest.min(4.0);
        let region = if self.infinite_ocean {
            Vec2::splat(12.0)
        } else {
            self.size.map(|size| finite(size, 0.0).clamp(0.0, 24.0)) * 0.5
        };
        let rotation = transform.rotation();
        let wake = interactors
            .rows()
            .iter()
            .map(|row| {
                let position = Vec3::from_slice(&row.position_radius);
                let relative = rotation.inverse() * (position - transform.translation());
                let speed =
                    horizontal(rotation.inverse() * Vec3::from_slice(&row.velocity_strength))
                        .length()
                        .min(30.0);
                let radius = (row.position_radius[3] + row.params[0] + row.axis_half_height[3])
                    .clamp(0.25, 32.0);
                let reaches_surface = relative.y.abs() <= radius + crest;
                let within_region = horizontal(relative).abs().cmple(region + radius).all();
                if reaches_surface && within_region {
                    row.params[1].min(4.0) * ((speed - 0.2) / 7.0).clamp(0.0, 1.0)
                } else {
                    0.0
                }
            })
            .sum::<f32>()
            .min(4.0);
        let direction = wind
            .direction
            .try_normalize()
            .unwrap_or_else(|| WorldWind3d::default().direction);
        let drift = rotation.inverse() * xz_vector(direction * (0.18 * air_speed));
        emitter.initial_velocity = drift + Vec3::Y * (1.0 + crest + 0.45 * wake);
        emitter.velocity_spread = Vec3::new(0.65, 0.8, 0.65) * (1.0 + crest);
        emitter.spawn_rate = (65.0 * breaking + 120.0 * wake) * (1.0 + air_speed / 35.0);
        emitter.spawn_shape = GpuParticleSpawnShape3d::Box {
            half_extents: Vec3::new(region.x, (0.35 * crest).max(0.035), region.y),
        };
        crest
    }

    /// Resolves the effective FFT ocean spectrum for this surface, incorporating [`WorldWind3d`]
    /// when `use_world_wind` is enabled and `wind` is supplied.
    pub fn effective_spectrum(
        &self,
        transform: Affine3A,
        wind: Option<WorldWind3d>,
    ) -> Option<OceanSpectrumConfig> {
        match self.wave_model {
            WaterWaveModel::Gerstner => None,
            WaterWaveModel::FftSpectrum(config) => {
                let config = config.sanitized();
                Some(match wind {
                    Some(wind)
                        if self.use_world_wind
                            && transform.is_finite()
                            && transform.matrix3.determinant().abs() > 1e-7 =>
                    {
                        let local_from_world = transform.inverse();
                        if local_from_world.is_finite() {
                            config.with_world_wind(wind, local_from_world)
                        } else {
                            config
                        }
                    }
                    _ => config,
                })
            }
        }
    }
}
