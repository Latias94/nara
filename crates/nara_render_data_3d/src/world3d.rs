//! Shared world authoring data and CPU surface evaluation.
use nara_render_data::{RenderLayers, RenderQualityTier};

use crate::sanitize::finite_or as finite;
use crate::{GpuParticleEmitter3d, GpuParticleSpawnShape3d};
use bytemuck::{Pod, Zeroable};
use nara_core::{Affine3A, Color, Vec2, Vec3};
use nara_ecs::{Component, Entity, Resource};
use nara_reflect::{Schema, SchemaValue};
use nara_scene::WorldWind3d;
use nara_scene::{
    WorldOriginOffset3d, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    spatial::{GlobalTransform, Transform},
};
use std::{
    collections::HashMap,
    f32::consts::{PI, TAU},
    ops::Range,
};
fn sanitized_tint(color: Color) -> Color {
    Color::rgba(
        finite(color.r, 0.0).clamp(0.0, nara_core::MAX_HALF_FLOAT),
        finite(color.g, 0.0).clamp(0.0, nara_core::MAX_HALF_FLOAT),
        finite(color.b, 0.0).clamp(0.0, nara_core::MAX_HALF_FLOAT),
        finite(color.a, 1.0).clamp(0.0, 1.0),
    )
}
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.VolumetricClouds3d",
    version = 1,
    group = "World",
    default,
    authoring_initial
)]
pub struct VolumetricClouds3d {
    pub enabled: bool,
    /// Radius in metres of the planet beneath the view.
    pub planet_radius: f32,
    pub base_altitude: f32,
    pub layer_thickness: f32,
    pub coverage: f32,
    pub density: f32,
    pub detail_erosion: f32,
    /// Couple cloud drift and shadow gusts to the active [`WorldWind3d`].
    pub use_world_wind: bool,
    pub wind_velocity: Vec2,
    pub cloud_scale: f32,
    /// Reciprocal of the weather tile's world-space width in metres.
    pub weather_scale: f32,
    pub weather_contrast: f32,
    /// Favors broad tops on vertically developed clouds.
    pub anvil_bias: f32,
    pub temporal_blend: f32,
    pub shadow_strength: f32,
    /// Width in metres of the square ground shadow projection around each view.
    pub shadow_extent: f32,
    pub ray_steps: u32,
    pub light_steps: u32,
    pub forward_scattering: f32,
    pub silver_lining: f32,
    /// Reflectance tint for the ambient and multiply scattered light from this view.
    pub ambient_tint: Color,
    pub resolution_scale: f32,
}

impl Default for VolumetricClouds3d {
    fn default() -> Self {
        Self {
            enabled: true,
            planet_radius: 500_000.0,
            base_altitude: 140.0,
            layer_thickness: 130.0,
            coverage: 0.48,
            density: 0.045,
            detail_erosion: 0.35,
            use_world_wind: true,
            wind_velocity: Vec2::new(4.5, 1.8),
            cloud_scale: 0.0022,
            weather_scale: 1.0 / 12_000.0,
            weather_contrast: 0.92,
            anvil_bias: 0.25,
            temporal_blend: 0.88,
            shadow_strength: 0.72,
            shadow_extent: 4096.0,
            ray_steps: 32,
            light_steps: 6,
            forward_scattering: 0.68,
            silver_lining: 0.45,
            ambient_tint: Color::WHITE,
            resolution_scale: 0.5,
        }
    }
}

impl VolumetricClouds3d {
    render_setters!(
        with_enabled(enabled: bool),
        with_coverage(coverage: f32),
        with_density(density: f32),
        with_temporal_blend(temporal_blend: f32),
        with_shadow_strength(shadow_strength: f32),
        with_ray_steps(ray_steps: u32),
        with_light_steps(light_steps: u32),
        with_resolution_scale(resolution_scale: f32),
    );

    pub fn for_quality_tier(tier: RenderQualityTier) -> Self {
        Self::default().with_quality_tier(tier)
    }

    /// Scales sampling budgets by the quality tier without changing authored weather settings.
    #[must_use]
    pub fn with_quality_tier(mut self, tier: RenderQualityTier) -> Self {
        let defaults = Self::default();
        let scale = tier.cloud_step_scale();
        self.ray_steps =
            ((f64::from(self.ray_steps) * f64::from(scale)).round() as u32).clamp(8, 64);
        self.light_steps =
            ((f64::from(self.light_steps) * f64::from(scale)).round() as u32).clamp(2, 12);
        let resolution = finite(self.resolution_scale, defaults.resolution_scale);
        self.resolution_scale = (resolution * tier.cloud_resolution_scale()).clamp(0.25, 1.0);
        self
    }

    /// Replaces nonfinite settings and clamps the layer, scattering, and sampling budget.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let defaults = Self::default();
        let wind = |value, fallback| finite(value, fallback).clamp(-1000.0, 1000.0);
        let planet_radius =
            finite(self.planet_radius, defaults.planet_radius).clamp(10_000.0, 100_000_000.0);
        Self {
            enabled: self.enabled,
            planet_radius,
            base_altitude: finite(self.base_altitude, defaults.base_altitude)
                .clamp((-planet_radius + 1.0).max(-16_000.0), 16_000.0),
            layer_thickness: finite(self.layer_thickness, defaults.layer_thickness)
                .clamp(0.01, 8192.0),
            coverage: finite(self.coverage, defaults.coverage).clamp(0.0, 1.0),
            density: finite(self.density, defaults.density).clamp(0.0, 2.0),
            detail_erosion: finite(self.detail_erosion, defaults.detail_erosion).clamp(0.0, 1.0),
            use_world_wind: self.use_world_wind,
            wind_velocity: Vec2::new(
                wind(self.wind_velocity.x, defaults.wind_velocity.x),
                wind(self.wind_velocity.y, defaults.wind_velocity.y),
            ),
            cloud_scale: finite(self.cloud_scale, defaults.cloud_scale).clamp(1e-5, 1.0),
            weather_scale: finite(self.weather_scale, defaults.weather_scale).clamp(1e-7, 0.02),
            weather_contrast: finite(self.weather_contrast, defaults.weather_contrast)
                .clamp(0.0, 2.0),
            anvil_bias: finite(self.anvil_bias, defaults.anvil_bias).clamp(0.0, 1.0),
            temporal_blend: finite(self.temporal_blend, defaults.temporal_blend).clamp(0.0, 0.97),
            shadow_strength: finite(self.shadow_strength, defaults.shadow_strength).clamp(0.0, 1.0),
            shadow_extent: finite(self.shadow_extent, defaults.shadow_extent)
                .clamp(64.0, 100_000.0),
            ray_steps: self.ray_steps.clamp(8, 64),
            light_steps: self.light_steps.clamp(2, 12),
            forward_scattering: finite(self.forward_scattering, defaults.forward_scattering)
                .clamp(0.0, 0.95),
            silver_lining: finite(self.silver_lining, defaults.silver_lining).clamp(0.0, 1.0),
            ambient_tint: sanitized_tint(self.ambient_tint),
            resolution_scale: finite(self.resolution_scale, defaults.resolution_scale)
                .clamp(0.25, 1.0),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.VolumetricGodrays3d",
    version = 1,
    group = "World",
    default,
    authoring_initial
)]
pub struct VolumetricGodrays3d {
    pub enabled: bool,
    pub intensity: f32,
    pub density: f32,
    pub anisotropy: f32,
    pub temporal_blend: f32,
    pub dust_strength: f32,
    /// Base dust noise frequency in inverse metres.
    pub dust_scale: f32,
    pub max_distance: f32,
    pub ray_steps: u32,
    /// Multiplies the directional light scattered by this view's shafts.
    pub tint: Color,
    pub resolution_scale: f32,
}

impl Default for VolumetricGodrays3d {
    fn default() -> Self {
        Self {
            enabled: true,
            intensity: 0.42,
            density: 0.022,
            anisotropy: 0.78,
            temporal_blend: 0.78,
            dust_strength: 0.52,
            dust_scale: 0.11,
            max_distance: 110.0,
            ray_steps: 24,
            tint: Color::WHITE,
            resolution_scale: 0.5,
        }
    }
}

impl VolumetricGodrays3d {
    render_setters!(
        with_enabled(enabled: bool),
        with_intensity(intensity: f32),
        with_density(density: f32),
        with_temporal_blend(temporal_blend: f32),
        with_max_distance(max_distance: f32),
        with_ray_steps(ray_steps: u32),
        with_tint(tint: Color),
        with_resolution_scale(resolution_scale: f32),
    );

    /// Applies the tier's Godray preset. Apply explicit overrides after this call.
    #[must_use]
    pub fn with_quality_tier(mut self, tier: RenderQualityTier) -> Self {
        self.enabled = tier.godrays_enabled();
        self.ray_steps = tier.godrays_ray_steps();
        self.resolution_scale = tier.godrays_resolution_scale();
        self
    }

    /// Replaces nonfinite settings and clamps scattering, range, and the sampling budget.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let defaults = Self::default();
        Self {
            enabled: self.enabled,
            intensity: finite(self.intensity, defaults.intensity).clamp(0.0, 64.0),
            density: finite(self.density, defaults.density).clamp(0.0, 2.0),
            anisotropy: finite(self.anisotropy, defaults.anisotropy).clamp(-0.95, 0.95),
            temporal_blend: finite(self.temporal_blend, defaults.temporal_blend).clamp(0.0, 0.97),
            dust_strength: finite(self.dust_strength, defaults.dust_strength).clamp(0.0, 1.0),
            dust_scale: finite(self.dust_scale, defaults.dust_scale).clamp(1e-4, 4.0),
            max_distance: finite(self.max_distance, defaults.max_distance).clamp(0.0, 20_000.0),
            ray_steps: self.ray_steps.clamp(8, 48),
            tint: sanitized_tint(self.tint),
            resolution_scale: finite(self.resolution_scale, defaults.resolution_scale)
                .clamp(0.25, 1.0),
        }
    }
}

/// Samples water under a dynamic hull and applies hydrostatic buoyancy and drag through
/// the physics step force accumulator.
#[derive(Clone, Debug, Component, Schema)]
#[schema(
    id = "nara.WaterFloater3d",
    version = 1,
    group = "World",
    default,
    authoring_initial
)]
#[require(Transform)]
pub struct WaterFloater3d {
    pub sample_points: Vec<Vec3>,
    /// Total buoyancy at the maximum draft, per unit fluid density.
    pub buoyancy_force: f32,
    /// Fluid density multiplier (1.0 for fresh water).
    pub fluid_density: f32,
    /// Point drag coefficient. It scales a combination of linear and quadratic drag.
    pub linear_drag: f32,
    pub angular_drag: f32,
    pub max_submersion_depth: f32,
    pub enabled: bool,
}

impl Default for WaterFloater3d {
    fn default() -> Self {
        Self {
            sample_points: vec![Vec3::ZERO],
            buoyancy_force: 30.0,
            fluid_density: 1.0,
            linear_drag: 5.0,
            angular_drag: 2.0,
            max_submersion_depth: 1.0,
            enabled: true,
        }
    }
}

impl WaterFloater3d {
    /// Four probes on a rectangle at local Y = `draft_offset_y`.
    pub fn hull_box(half_extents: Vec3, draft_offset_y: f32) -> Self {
        Self {
            sample_points: [-1.0, 1.0]
                .into_iter()
                .flat_map(|x| {
                    [-1.0, 1.0].into_iter().map(move |z| {
                        Vec3::new(x * half_extents.x, draft_offset_y, z * half_extents.z)
                    })
                })
                .collect(),
            ..Default::default()
        }
    }
}

/// Maximum number of interactor rows bound by one shader consumer.
pub const MAX_WORLD_INTERACTORS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub enum InteractorShape3d {
    #[schema(discriminant = 0)]
    Sphere { radius: f32 },
    /// Axis and dimensions are authored in local space.
    #[schema(discriminant = 1)]
    Capsule {
        half_height: f32,
        radius: f32,
        axis: Vec3,
    },
}

#[derive(Clone, Copy, Debug, Component, Schema)]
#[schema(
    id = "nara.WorldInteractor3d",
    version = 1,
    group = "World",
    default,
    authoring_initial
)]
#[require(Transform)]
pub struct WorldInteractor3d {
    pub shape: InteractorShape3d,
    /// Extra influence distance in world units.
    pub radius_falloff: f32,
    pub bend_strength: f32,
    pub wake_strength: f32,
    /// Explicit world-space velocity, in units per virtual second.
    pub velocity_override: Option<Vec3>,
    /// Set on teleport to zero finite-difference velocity. World3d clears this after sampling
    /// an enabled interactor with a finite global transform.
    pub reset_velocity: bool,
    pub enabled: bool,
}

impl Default for WorldInteractor3d {
    fn default() -> Self {
        Self {
            shape: InteractorShape3d::Sphere { radius: 0.5 },
            radius_falloff: 0.5,
            bend_strength: 1.0,
            wake_strength: 1.0,
            velocity_override: None,
            reset_velocity: false,
            enabled: true,
        }
    }
}

/// One 64-byte storage row. A sphere has zero axial half-height.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct GpuWorldInteractor3d {
    pub position_radius: [f32; 4],
    pub axis_half_height: [f32; 4],
    /// XYZ world velocity and W bend strength.
    pub velocity_strength: [f32; 4],
    /// X extra falloff, Y wake strength, ZW reserved.
    pub params: [f32; 4],
}

const _: () = assert!(size_of::<GpuWorldInteractor3d>() == 64);

#[derive(Clone, Default, Resource)]
pub struct WorldInteractorState3d {
    previous: HashMap<Entity, (Vec3, u64)>,
    entities: Vec<Entity>,
    rows: Vec<GpuWorldInteractor3d>,
    generation: u64,
    origin: [f64; 3],
    origin_generation: u64,
    layers: Option<HashMap<Entity, RenderLayers>>,
}

#[cfg(feature = "runtime")]
impl nara_app::FixedResourceCheckpoint for WorldInteractorState3d {
    const KEY: &'static str = "nara.WorldInteractorState3d";
    fn optional() -> bool {
        true
    }
    fn capture(
        &self,
        _: &nara_ecs::World,
    ) -> Result<nara_app::FixedCapturedResource, nara_app::FixedCheckpointError> {
        Ok(crate::capture_resource(self.clone()))
    }
    fn related(&self, _: &nara_ecs::World, entities: &mut Vec<Entity>) {
        entities.extend_from_slice(&self.entities);
    }
    fn encode(&self, _: &nara_ecs::World, out: &mut nara_app::FixedBytes<'_>) {
        out.u64(self.generation);
        out.u64(self.origin_generation);
        for axis in self.origin {
            out.f64(axis);
        }
        out.flag(self.layers.is_some());
        // History and layer maps contain only entities from the current sample.
        let mut samples: Vec<_> = self.samples().collect();
        samples.sort_unstable_by_key(|(entity, _)| out.order(*entity));
        out.len_prefix(samples.len());
        for (entity, row) in samples {
            out.entity(entity);
            out.floats(row.position_radius);
            out.floats(row.axis_half_height);
            out.floats(row.velocity_strength);
            out.floats(row.params);
            out.option(self.previous.get(&entity), |out, (position, generation)| {
                out.floats(position.to_array());
                out.u64(*generation);
            });
            out.option(self.sample_layers(entity, || None), |out, layers| {
                out.u64(layers.bits())
            });
        }
    }
}

impl WorldInteractorState3d {
    /// All active sampled rows. Each render view applies its own GPU budget.
    pub fn rows(&self) -> &[GpuWorldInteractor3d] {
        &self.rows
    }

    /// Returns the rows with their entity identities for deterministic view selection.
    pub fn samples(&self) -> impl ExactSizeIterator<Item = (Entity, GpuWorldInteractor3d)> {
        self.entities.iter().copied().zip(self.rows.iter().copied())
    }

    /// Samples shared interactor data into this state's own velocity history and snapshots.
    pub fn extract<'a>(
        &mut self,
        dt: f32,
        origin: WorldOriginOffset3d,
        interactors: impl Iterator<Item = (Entity, &'a WorldInteractor3d, &'a GlobalTransform)>,
    ) {
        self.layers = None;
        self.sample(
            dt,
            origin,
            interactors.map(|(entity, data, pose)| (entity, data, pose, None)),
        );
    }

    /// Captures each interactor's layer membership together with its transform.
    pub fn extract_layered<'a>(
        &mut self,
        dt: f32,
        origin: WorldOriginOffset3d,
        interactors: impl Iterator<
            Item = (
                Entity,
                &'a WorldInteractor3d,
                &'a GlobalTransform,
                Option<&'a RenderLayers>,
            ),
        >,
    ) {
        self.layers.get_or_insert_default().clear();
        self.sample(dt, origin, interactors);
    }

    /// Resolves a sample's layers. Callers can supply current ECS layers for manual samples.
    pub fn sample_layers(
        &self,
        entity: Entity,
        fallback: impl FnOnce() -> Option<RenderLayers>,
    ) -> Option<RenderLayers> {
        match &self.layers {
            Some(layers) => layers.get(&entity).copied(),
            None => fallback(),
        }
    }

    /// Shifts the current snapshot and the finite-difference baseline into the new origin basis.
    pub fn rebase(&mut self, event: &WorldOriginRebaseEvent, poses: &WorldOriginRebasePoses3d) {
        if self.origin == event.accumulated_offset && self.origin_generation == event.generation {
            return;
        }
        if self.origin_generation.wrapping_add(1) == event.generation {
            for (&entity, row) in self.entities.iter().zip(&mut self.rows) {
                let position = Vec3::from_slice(&row.position_radius);
                row.position_radius[..3].copy_from_slice(
                    &poses
                        .translate_position(entity, position, -event.delta)
                        .to_array(),
                );
            }
            for (&entity, (position, _)) in &mut self.previous {
                *position = poses.translate_position(entity, *position, -event.delta);
            }
        } else {
            self.entities.clear();
            self.rows.clear();
            self.previous.clear();
            if let Some(layers) = &mut self.layers {
                layers.clear();
            }
        }
        self.origin = event.accumulated_offset;
        self.origin_generation = event.generation;
    }

    fn sample<'a>(
        &mut self,
        dt: f32,
        origin: WorldOriginOffset3d,
        interactors: impl Iterator<
            Item = (
                Entity,
                &'a WorldInteractor3d,
                &'a GlobalTransform,
                Option<&'a RenderLayers>,
            ),
        >,
    ) {
        if self.origin != origin.accumulated_offset || self.origin_generation != origin.generation {
            self.previous.clear();
            self.origin = origin.accumulated_offset;
            self.origin_generation = origin.generation;
        }
        self.generation = self.generation.wrapping_add(1);
        self.entities.clear();
        self.rows.clear();
        for (entity, interactor, transform, layers) in interactors {
            let position = transform.translation();
            if !interactor.enabled || !transform.affine().is_finite() {
                continue;
            }
            if let Some((snapshot, &layers)) = self.layers.as_mut().zip(layers) {
                snapshot.insert(entity, layers);
            }
            let previous = self.previous.insert(entity, (position, self.generation));
            let velocity = interactor.velocity_override.unwrap_or_else(|| {
                if interactor.reset_velocity {
                    Vec3::ZERO
                } else {
                    previous
                        .filter(|_| dt > 0.0)
                        .map_or(Vec3::ZERO, |(last, _)| (position - last) / dt)
                }
            });
            self.entities.push(entity);
            self.rows.push(pack(interactor, transform, velocity));
        }
        self.previous
            .retain(|_, (_, generation)| *generation == self.generation);
    }
}

fn pack(
    interactor: &WorldInteractor3d,
    transform: &GlobalTransform,
    velocity: Vec3,
) -> GpuWorldInteractor3d {
    let (radius, segment) = match interactor.shape {
        InteractorShape3d::Sphere { radius } => (radius, Vec3::ZERO),
        InteractorShape3d::Capsule {
            half_height,
            radius,
            axis,
        } => (
            radius,
            transform
                .affine()
                .transform_vector3(axis.normalize_or(Vec3::Y))
                * positive(half_height),
        ),
    };
    let velocity = if velocity.is_finite() {
        velocity
    } else {
        Vec3::ZERO
    };
    GpuWorldInteractor3d {
        position_radius: transform
            .translation()
            .extend(positive(radius * transform.scale().abs().max_element()))
            .to_array(),
        axis_half_height: segment
            .normalize_or(Vec3::Y)
            .extend(positive(segment.length()))
            .to_array(),
        velocity_strength: velocity
            .extend(positive(interactor.bend_strength))
            .to_array(),
        params: [
            positive(interactor.radius_falloff),
            positive(interactor.wake_strength),
            0.0,
            0.0,
        ],
    }
}

use crate::sanitize::nonneg_finite as positive;

pub const CASCADE_COUNT: u32 = 3;
const CASCADE_RATIOS: [f32; CASCADE_COUNT as usize] = [1.0, 0.27, 0.073];
const GRAVITY: f32 = 9.81;
const SURFACE_TENSION: f32 = 7.4e-5; // Surface tension divided by seawater density.

/// Directional JONSWAP spectrum on three repeating square patches in water-local space.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct OceanSpectrumConfig {
    /// Number of frequency samples per axis (64, 128, or 256).
    pub resolution: u32,
    /// Side length in water-local units of the largest (swell) patch.
    pub patch_size: f32,
    pub wind_speed: f32,
    pub wind_direction: Vec2,
    pub choppiness: f32,
    pub amplitude_scale: f32,
    pub foam_threshold: f32,
    pub foam_strength: f32,
    pub caustic_strength: f32,
    pub seed: u32,
}

impl Default for OceanSpectrumConfig {
    fn default() -> Self {
        Self {
            resolution: 128,
            patch_size: 64.0,
            wind_speed: 10.0,
            wind_direction: Vec2::new(0.85, 0.52).normalize(),
            choppiness: 1.15,
            amplitude_scale: 1.0,
            foam_threshold: 0.35,
            foam_strength: 0.85,
            caustic_strength: 0.25,
            seed: 0,
        }
    }
}

impl OceanSpectrumConfig {
    /// Rounds to the nearest supported grid and bounds optical and wave parameters for the GPU.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let defaults = Self::default();
        let largest = self.wind_direction.abs().max_element();
        let wind_direction = if self.wind_direction.is_finite() && largest > 0.0 {
            (self.wind_direction / largest).normalize()
        } else {
            defaults.wind_direction
        };
        Self {
            resolution: match self.resolution {
                0..=95 => 64,
                96..=191 => 128,
                _ => 256,
            },
            patch_size: finite(self.patch_size, defaults.patch_size).clamp(1.0, 16_384.0),
            wind_speed: finite(self.wind_speed, defaults.wind_speed).clamp(0.0, 80.0),
            wind_direction,
            choppiness: finite(self.choppiness, defaults.choppiness).clamp(0.0, 4.0),
            amplitude_scale: finite(self.amplitude_scale, defaults.amplitude_scale).clamp(0.0, 8.0),
            foam_threshold: finite(self.foam_threshold, defaults.foam_threshold).clamp(0.0, 1.0),
            foam_strength: finite(self.foam_strength, defaults.foam_strength).clamp(0.0, 1.0),
            caustic_strength: finite(self.caustic_strength, defaults.caustic_strength)
                .clamp(0.0, 1.0),
            seed: self.seed,
        }
    }

    /// Each cascade's patch size and half-open radial angular wavenumber range, swell first.
    #[must_use]
    pub fn cascade_bands(self) -> [(f32, Range<f32>); CASCADE_COUNT as usize] {
        self.sanitized()
            .bands()
            .map(|[patch, min, max, _]| (patch, min..max))
    }

    pub fn bands(self) -> [[f32; 4]; CASCADE_COUNT as usize] {
        let mut min = 0.0;
        CASCADE_RATIOS.map(|ratio| {
            let patch = self.patch_size * ratio;
            // Use the circular band inside each grid's Nyquist square, with room for filtering.
            let max = 0.8 * PI * self.resolution as f32 / patch;
            let band = [patch, min, max, 0.0];
            min = max;
            band
        })
    }

    pub fn with_world_wind(mut self, wind: WorldWind3d, local_from_world: Affine3A) -> Self {
        self.wind_speed = finite(wind.speed, self.wind_speed);
        let direction = horizontal(local_from_world.transform_vector3(xz_vector(wind.direction)));
        if direction.is_finite() && direction != Vec2::ZERO {
            self.wind_direction = direction;
        }
        self.sanitized()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Default, SchemaValue)]
pub enum WaterWaveModel {
    #[default]
    #[schema(discriminant = 0)]
    Gerstner,
    #[schema(discriminant = 1)]
    FftSpectrum(OceanSpectrumConfig),
}

/// Local dimensions before applying the full affine transform. Cylinders follow local Y.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub enum WaterExclusionShape3d {
    #[schema(discriminant = 0)]
    Box { half_extents: Vec3 },
    #[schema(discriminant = 1)]
    Cylinder { radius: f32, half_height: f32 },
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
        if !local.abs().cmple(half).all() {
            return false;
        }
        match self.shape {
            WaterExclusionShape3d::Box { .. } => true,
            WaterExclusionShape3d::Cylinder { radius, .. } => {
                (horizontal(local) / radius).length_squared() <= 1.0
            }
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
            render_layers: RenderLayers::DEFAULT,
        }
    }
}

/// World-space geometry and material-point velocity of the sampled water surface.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaterSurfaceSample {
    pub height: f32,
    pub normal: Vec3,
    pub velocity: Vec3,
}

const WAVE_SPEEDS: [f64; 3] = [1.0, 1.37, 1.79];

pub fn horizontal(v: Vec3) -> Vec2 {
    Vec2::new(v.x, v.z)
}

fn xz_vector(v: Vec2) -> Vec3 {
    Vec3::new(v.x, 0.0, v.y)
}

pub fn wave_speed(water: &Water3d) -> f32 {
    finite(water.wave_speed, 1.0).clamp(-1024.0, 1024.0)
}

pub fn ocean_time(speed: f32, seconds: f64) -> f32 {
    let phase = f64::from(speed) * seconds;
    if phase.is_finite() {
        (phase % 1_000_000.0) as f32
    } else {
        0.0
    }
}

pub struct Gerstner {
    pub phase: [f32; 3],
    speed: f32,
    pub amplitude: f32,
    pub frequency: f32,
}

impl Gerstner {
    pub fn new(water: &Water3d, seconds: f64) -> Self {
        let speed = wave_speed(water);
        let phase = f64::from(speed) * if seconds.is_finite() { seconds } else { 0.0 };
        let phase = if phase.is_finite() { phase } else { 0.0 };
        let max_freq = if water.infinite_ocean {
            1024.0
        } else {
            (1.0e5 / water.size.max_element().max(1.0)).min(1024.0)
        };
        Self {
            phase: WAVE_SPEEDS.map(|octave| {
                let value = phase * octave;
                if value.is_finite() {
                    value.rem_euclid(std::f64::consts::TAU) as f32
                } else {
                    0.0
                }
            }),
            speed,
            amplitude: finite(water.wave_amplitude, 0.1).clamp(0.0, 1024.0),
            frequency: finite(water.wave_frequency, 1.2).clamp(0.0, max_freq),
        }
    }

    pub fn evaluate(&self, xz: Vec2) -> (Vec3, Vec3, Vec3, Vec3) {
        let mut position = Vec3::new(xz.x, 0.0, xz.y);
        let (mut dx, mut dz, mut velocity) = (Vec3::X, Vec3::Z, Vec3::ZERO);
        // Mirrors gerstner() in water.wesl. Derivatives are in the undisplaced lattice.
        for (i, direction) in [
            Vec2::new(0.8, 0.6),
            Vec2::new(-0.6, 0.8),
            Vec2::new(0.28, -0.96),
        ]
        .into_iter()
        .enumerate()
        {
            let k = self.frequency * [1.0, 1.91, 3.23][i];
            let a = self.amplitude * [0.55, 0.29, 0.16][i];
            let horizontal = (a * 0.50).min(0.24 / k.max(0.0001));
            let (sin, cos) = (k * direction.dot(xz) - self.phase[i]).sin_cos();
            position += Vec3::new(
                direction.x * horizontal * cos,
                a * sin,
                direction.y * horizontal * cos,
            );
            let derivative = Vec3::new(
                -direction.x * horizontal * sin,
                a * cos,
                -direction.y * horizontal * sin,
            );
            dx += derivative * (k * direction.x);
            dz += derivative * (k * direction.y);
            velocity -= derivative * (self.speed * WAVE_SPEEDS[i] as f32);
        }
        (position, dx, dz, velocity)
    }
}

#[derive(Clone, Debug)]
struct SwellMode {
    wave_vector: Vec2,
    angle: f32,
    amplitude: f32,
    omega: f32,
    cell: (i32, i32),
}

#[derive(Clone, Debug)]
struct Swell {
    modes: Vec<SwellMode>,
    choppiness: f32,
    patch: f32,
}

impl Swell {
    // Reconstruct the most energetic GPU swell modes analytically. Sample both the lowest
    // frequency lattice around DC and a window around the JONSWAP peak so large patches
    // (e.g. patch_size = 4096) never miss the dominant swell energy.
    fn new(config: OceanSpectrumConfig) -> Self {
        const RADIUS: i32 = 6;
        const MAX_MODES: usize = 64;
        let config = config.sanitized();
        let [patch, _, cutoff, _] = config.bands()[0];
        let spacing = TAU / patch;
        let (peak, alpha) = ocean_peak(config.wind_speed, spacing);
        let mut modes = Vec::new();
        if config.wind_speed > 0.0 && config.amplitude_scale > 0.0 {
            let n = config.resolution as i32;
            let half = n / 2;
            let k_peak = (peak * peak / GRAVITY).min(cutoff * 0.95);
            let peak_cell = (config.wind_direction * (k_peak / spacing)).round();
            let centers = [
                (0i32, 0i32),
                (
                    (peak_cell.x as i32).clamp(-(half - 1), half - 1),
                    (peak_cell.y as i32).clamp(-(half - 1), half - 1),
                ),
            ];
            for (window, (cx, cz)) in centers.into_iter().enumerate() {
                for dz in -RADIUS..=RADIUS {
                    for dx in -RADIUS..=RADIUS {
                        let x = cx + dx;
                        let z = cz + dz;
                        // The first square already covered the overlap with the peak window.
                        if x.abs() >= half
                            || z.abs() >= half
                            || (window == 1 && x.abs() <= RADIUS && z.abs() <= RADIUS)
                        {
                            continue;
                        }
                        let wave_vector = Vec2::new(x as f32, z as f32) * spacing;
                        let k = wave_vector.length();
                        if k == 0.0 || k >= cutoff {
                            continue;
                        }
                        let omega = (GRAVITY * k + SURFACE_TENSION * k.powi(3)).sqrt();
                        let density = swell_density(
                            config.wind_direction.dot(wave_vector / k),
                            k,
                            omega,
                            peak,
                            alpha,
                        );
                        if density <= 0.0 {
                            continue;
                        }
                        let index = (z.rem_euclid(n) * n + x.rem_euclid(n)) as u32;
                        let seed = index ^ ocean_hash(config.seed); // Cascade 0 has no seed offset.
                        let angle = random_open(seed ^ 0x68bc21eb) * TAU;
                        let gaussian = (-2.0 * random_open(seed ^ 0x02e5be93).ln()).sqrt();
                        // Each traveling wave appears twice in the Hermitian IFFT.
                        let amplitude =
                            density.sqrt() * spacing * gaussian * config.amplitude_scale;
                        modes.push(SwellMode {
                            wave_vector,
                            angle,
                            amplitude,
                            omega,
                            cell: (x, z),
                        });
                    }
                }
            }
            modes.sort_unstable_by(|a, b| {
                b.amplitude
                    .abs()
                    .total_cmp(&a.amplitude.abs())
                    .then(a.cell.cmp(&b.cell))
            });
            modes.truncate(MAX_MODES);
        }
        Self {
            modes,
            choppiness: config.choppiness,
            patch,
        }
    }

    fn evaluate(&self, xz: Vec2, time: f32, speed: f32) -> (Vec3, Vec3, Vec3, Vec3) {
        let phase_position = xz % self.patch;
        // Accumulate small displacements before adding the base coordinate. Rounding
        // the base once per mode can prevent the inverse solve from converging.
        let mut displacement = Vec3::ZERO;
        let (mut dx, mut dz, mut velocity) = (Vec3::X, Vec3::Z, Vec3::ZERO);
        for mode in &self.modes {
            let direction = xz_vector(mode.wave_vector.normalize()) * self.choppiness;
            let (sin, cos) =
                (mode.wave_vector.dot(phase_position) + (mode.angle - mode.omega * time)).sin_cos();
            displacement += (Vec3::Y * cos - direction * sin) * mode.amplitude;
            let derivative = (-Vec3::Y * sin - direction * cos) * mode.amplitude;
            dx += derivative * mode.wave_vector.x;
            dz += derivative * mode.wave_vector.y;
            velocity -= derivative * (mode.omega * speed);
        }
        (xz_vector(xz) + displacement, dx, dz, velocity)
    }
}

fn ocean_peak(wind: f32, dk: f32) -> (f32, f32) {
    let wind = wind.max(0.05);
    let peak = (0.877 * GRAVITY / wind).max((1.5 * GRAVITY * dk).sqrt());
    let alpha = 0.076 * (peak * wind / (22.0 * GRAVITY)).powf(0.66);
    (peak, alpha)
}

// Matches the swell layer of fft_ocean.wesl, including the capillary dispersion correction.
fn swell_density(alignment: f32, k: f32, omega: f32, peak: f32, alpha: f32) -> f32 {
    let ratio = omega / peak;
    let sigma = if ratio <= 1.0 { 0.07 } else { 0.09 };
    let peak_shape = (-0.5 * ((ratio - 1.0) / sigma).powi(2)).exp();
    let jonswap = alpha * GRAVITY.powi(2) / omega.powi(5)
        * (-1.25 / ratio.powi(4)).exp()
        * 3.3_f32.powf(peak_shape);
    let beta = if ratio < 0.95 {
        2.61 * ratio.max(0.56).powf(1.3)
    } else if ratio < 1.6 {
        2.28 * ratio.powf(-1.3)
    } else {
        10.0_f32.powf(-0.4 + 0.8393 * ratio.powf(-1.134))
    };
    let theta = alignment.clamp(-1.0, 1.0).acos();
    let spread = beta / (2.0 * (beta * PI).tanh() * (beta * theta).cosh().powi(2));
    let dispersion_derivative = (GRAVITY + 3.0 * SURFACE_TENSION * k * k) / (2.0 * omega);
    jonswap * spread * dispersion_derivative / k
}

fn ocean_hash(value: u32) -> u32 {
    let mut hash = (value ^ (value >> 16)).wrapping_mul(0x7feb352d);
    hash = (hash ^ (hash >> 15)).wrapping_mul(0x846ca68b);
    hash ^ (hash >> 16)
}

fn random_open(value: u32) -> f32 {
    ((ocean_hash(value) >> 9) as f32 + 0.5) / 8_388_608.0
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
                let config = config.sanitized();
                let speed = if self.use_world_wind {
                    air_speed
                } else {
                    config.wind_speed
                };
                let (peak, alpha) = ocean_peak(speed, TAU / config.patch_size);
                let crest = if speed > 0.0 {
                    (alpha * 0.35).sqrt() * GRAVITY * config.amplitude_scale / peak.powi(2)
                } else {
                    0.0
                };
                let steepness = crest * peak.powi(2) / GRAVITY * config.choppiness;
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

    /// Samples a water body placed at the origin, with its base plane at Y=0.
    /// For a placed body, use [`Self::sample_transformed_surface`] or
    /// [`Self::sample_transformed_surface_with_wind`]. FFT water reconstructs the dominant swell
    /// modes using the authored seed and wind for deterministic buoyancy.
    pub fn sample_surface(&self, world_xz: Vec2, time_seconds: f32) -> WaterSurfaceSample {
        self.sample_transformed_surface(Affine3A::IDENTITY, world_xz, f64::from(time_seconds))
            .unwrap_or(WaterSurfaceSample {
                height: 0.0,
                normal: Vec3::Y,
                velocity: Vec3::ZERO,
            })
    }

    /// Samples a placed body at horizontal world coordinates using the component's authored wind.
    /// Returns `None` when the surface cannot be projected along world Y, or the solver cannot
    /// find a local solution.
    pub fn sample_transformed_surface(
        &self,
        transform: Affine3A,
        world_xz: Vec2,
        seconds: f64,
    ) -> Option<WaterSurfaceSample> {
        self.evaluate_surface(transform, world_xz, seconds, None)
            .map(|(_, sample)| sample)
    }

    /// Samples a placed body at horizontal world coordinates, applying [`WorldWind3d`] when
    /// `use_world_wind` is enabled so CPU buoyancy matches the rendered ocean spectrum.
    pub fn sample_transformed_surface_with_wind(
        &self,
        transform: Affine3A,
        world_xz: Vec2,
        seconds: f64,
        wind: Option<WorldWind3d>,
    ) -> Option<WaterSurfaceSample> {
        self.evaluate_surface(transform, world_xz, seconds, wind)
            .map(|(_, sample)| sample)
    }

    pub fn evaluate_surface(
        &self,
        transform: Affine3A,
        world_xz: Vec2,
        seconds: f64,
        wind: Option<WorldWind3d>,
    ) -> Option<(Vec2, WaterSurfaceSample)> {
        self.prepare_surface(transform, wind)?
            .evaluate(world_xz, seconds)
    }

    /// Prepare the static spectrum once for all probes sharing this placement and wind.
    pub fn prepare_surface(
        &self,
        transform: Affine3A,
        wind: Option<WorldWind3d>,
    ) -> Option<WaterSurfaceEvaluator> {
        let determinant = transform.matrix3.determinant();
        if !transform.is_finite() || !determinant.is_finite() || determinant.abs() <= 1e-7 {
            return None;
        }
        Some(WaterSurfaceEvaluator {
            water: *self,
            transform,
            swell: self.effective_spectrum(transform, wind).map(Swell::new),
        })
    }
}

/// A reusable water surface. Static modes are independent of probe position and time.
#[derive(Clone, Debug)]
pub struct WaterSurfaceEvaluator {
    water: Water3d,
    transform: Affine3A,
    swell: Option<Swell>,
}

impl WaterSurfaceEvaluator {
    pub fn evaluate(&self, world_xz: Vec2, seconds: f64) -> Option<(Vec2, WaterSurfaceSample)> {
        let transform = self.transform;
        if !world_xz.is_finite() || !seconds.is_finite() {
            return None;
        }
        let x = transform.transform_vector3(Vec3::X);
        let z = transform.transform_vector3(Vec3::Z);
        let y = transform.transform_vector3(Vec3::Y);
        let solve = |x: Vec2, z: Vec2, rhs: Vec2| {
            let det = x.perp_dot(z);
            if !det.is_finite() || det.abs() <= 1e-7 {
                return None;
            }
            Some(Vec2::new(rhs.perp_dot(z), x.perp_dot(rhs)) / det)
        };
        let mut xz = solve(
            horizontal(x),
            horizontal(z),
            world_xz - horizontal(transform.translation.into()),
        )?;
        let gerstner = Gerstner::new(&self.water, seconds);
        let swell = &self.swell;
        let time = ocean_time(gerstner.speed, seconds);
        if swell.is_none() && gerstner.amplitude == 0.0 {
            let position = transform.transform_point3(xz_vector(xz));
            let normal = z.cross(x).normalize_or(Vec3::Y);
            return position.is_finite().then_some((
                if self.water.infinite_ocean {
                    Vec2::ZERO
                } else {
                    xz
                },
                WaterSurfaceSample {
                    height: position.y,
                    normal: if normal.dot(y) < 0.0 { -normal } else { normal },
                    velocity: Vec3::ZERO,
                },
            ));
        }
        // Reverse horizontal wave displacement so a hull probe samples at its own world XZ.
        for _ in 0..16 {
            let (position, dx, dz, velocity) = swell.as_ref().map_or_else(
                || gerstner.evaluate(xz),
                |swell| swell.evaluate(xz, time, gerstner.speed),
            );
            let position = transform.transform_point3(position);
            let dx = transform.transform_vector3(dx);
            let dz = transform.transform_vector3(dz);
            let error = world_xz - horizontal(position);
            if !error.is_finite() || !position.is_finite() {
                break;
            }
            if error.abs().max_element() <= (world_xz.abs().max_element() * 2e-7).max(1e-5) {
                let normal = dz.cross(dx).normalize_or(Vec3::Y);
                let world_velocity = transform.transform_vector3(velocity);
                if !world_velocity.is_finite() || !position.y.is_finite() {
                    return None;
                }
                return Some((
                    // The buoyancy query uses this coordinate for its finite footprint check.
                    if self.water.infinite_ocean {
                        Vec2::ZERO
                    } else {
                        xz
                    },
                    WaterSurfaceSample {
                        height: position.y,
                        normal: if normal.dot(y) < 0.0 { -normal } else { normal },
                        velocity: world_velocity,
                    },
                ));
            }
            xz += solve(horizontal(dx), horizontal(dz), error)?;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "runtime")]
    #[test]
    fn restored_interactors_replay_the_same_velocity_and_digest() {
        use nara_app::{FixedBytes, FixedResourceCheckpoint, FixedRestorePhase};
        let mut world = nara_ecs::World::new();
        let entity = world.spawn_empty().id();
        let actor = WorldInteractor3d::default();
        let mut state = WorldInteractorState3d::default();
        state.extract(
            1.,
            Default::default(),
            [(entity, &actor, &GlobalTransform::IDENTITY)].into_iter(),
        );
        let saved = state.capture(&world).unwrap();
        let moved = GlobalTransform::from_transform(Transform::from_translation(Vec3::X));
        let step = |state: &mut WorldInteractorState3d| {
            state.extract(
                0.5,
                Default::default(),
                [(entity, &actor, &moved)].into_iter(),
            );
            assert_eq!(state.rows()[0].velocity_strength[0], 2.0);
            let mut bytes = FixedBytes::new(&|_| Some(0));
            state.encode(&nara_ecs::World::new(), &mut bytes);
            bytes.try_finish().unwrap()
        };
        let expected = step(&mut state);
        world.insert_resource(state);
        (saved.restore)(&mut world, FixedRestorePhase::Write).unwrap();
        assert_eq!(
            expected,
            step(&mut world.resource_mut::<WorldInteractorState3d>())
        );
    }

    #[test]
    fn quality_tiers_scale_from_stock_and_custom_baselines_within_bounds() {
        for tier in RenderQualityTier::ALL {
            let water = Water3d::for_quality_tier(tier);
            let clouds = VolumetricClouds3d::for_quality_tier(tier);
            assert_eq!(water, Water3d::default().with_quality_tier(tier));
            assert_eq!(
                clouds,
                VolumetricClouds3d::default().with_quality_tier(tier)
            );
            assert!((8..=64).contains(&clouds.ray_steps));
            assert!((2..=12).contains(&clouds.light_steps));
            assert!((0.25..=1.0).contains(&clouds.resolution_scale));
        }
        let custom_clouds = VolumetricClouds3d::default()
            .with_ray_steps(40)
            .with_quality_tier(RenderQualityTier::Low);
        assert_eq!(custom_clouds.ray_steps, 20);
        let custom_water = Water3d::default()
            .with_subdivisions(64)
            .with_quality_tier(RenderQualityTier::Low);
        assert_eq!(custom_water.subdivisions, 32);
    }

    #[test]
    fn prepared_swell_is_ordered_and_reusable_across_probes_and_times() {
        let water = Water3d::default()
            .with_wave_model(WaterWaveModel::FftSpectrum(OceanSpectrumConfig::default()));
        let evaluator = water.prepare_surface(Affine3A::IDENTITY, None).unwrap();
        let modes = &evaluator.swell.as_ref().unwrap().modes;
        assert_eq!(modes.len(), 64);
        assert!(
            evaluator
                .evaluate(Vec2::new(302.0 * 0.1 - 2.0, 48.0 * 0.1 - 12.0), 12.5)
                .is_some()
        );
        assert!(
            modes
                .windows(2)
                .all(|pair| pair[0].amplitude > pair[1].amplitude
                    || (pair[0].amplitude == pair[1].amplitude && pair[0].cell < pair[1].cell))
        );
        for i in 0..1000 {
            let xz = Vec2::new(i as f32 * 0.01, 1.0);
            let t = i as f64 * 0.1;
            let result = evaluator.evaluate(xz, t);
            if i % 100 == 0 {
                assert!(result.is_some());
                assert_eq!(
                    result,
                    water.evaluate_surface(Affine3A::IDENTITY, xz, t, None)
                );
            }
        }
    }

    #[test]
    fn tracks_velocity_and_packs_scaled_capsules_and_spheres() {
        let mut state = WorldInteractorState3d::default();
        let mut world = nara_ecs::World::new();
        let entity = world.spawn_empty().id();
        let mut interactor = WorldInteractor3d::default();
        state.extract(
            1.0,
            Default::default(),
            [(entity, &interactor, &GlobalTransform::IDENTITY)].into_iter(),
        );
        assert_eq!(state.rows()[0].axis_half_height, [0., 1., 0., 0.]);
        interactor.shape = InteractorShape3d::Capsule {
            half_height: 2.0,
            radius: 0.5,
            axis: Vec3::X,
        };
        let transform = GlobalTransform::from_transform(Transform {
            translation: Vec3::X,
            scale: Vec3::splat(2.0),
            ..Default::default()
        });
        state.extract(
            0.5,
            Default::default(),
            [(entity, &interactor, &transform)].into_iter(),
        );
        let row = state.rows()[0];
        assert_eq!(row.position_radius, [1., 0., 0., 1.]);
        assert_eq!(row.axis_half_height, [1., 0., 0., 4.]);
        assert_eq!(row.velocity_strength, [2., 0., 0., 1.]);
        let teleported = GlobalTransform::from_transform(Transform::from_xyz(100.0, 0.0, 0.0));
        interactor.reset_velocity = true;
        state.extract(
            0.5,
            Default::default(),
            [(entity, &interactor, &teleported)].into_iter(),
        );
        assert_eq!(state.rows()[0].velocity_strength, [0., 0., 0., 1.]);
        assert!(interactor.reset_velocity);
        interactor.velocity_override = Some(Vec3::Y);
        state.extract(
            0.5,
            Default::default(),
            [(entity, &interactor, &transform)].into_iter(),
        );
        assert_eq!(state.rows()[0].velocity_strength, [0., 1., 0., 1.]);
    }

    #[cfg(feature = "runtime")]
    #[test]
    fn rebase_uses_per_entity_displacement_and_never_compensates_twice() {
        use nara_app::App;
        use nara_ecs::{ChildOf, Messages};
        use nara_scene::spatial::{FloatingOrigin3d, OriginExempt, SpatialPlugin};

        let mut app = App::new();
        app.add_plugin(SpatialPlugin).unwrap();
        let world = app.world_mut().unwrap();
        world.spawn((FloatingOrigin3d, Transform::from_xyz(8192.0, 0.0, 0.0)));
        let exempt_root = world.spawn(OriginExempt).id();
        let exempt = world
            .spawn((
                ChildOf(exempt_root),
                WorldInteractor3d::default(),
                Transform::from_xyz(3.0, 0.0, 0.0),
            ))
            .id();
        let movable = world
            .spawn((
                WorldInteractor3d::default(),
                Transform::from_xyz(8195.0, 0.0, 0.0),
            ))
            .id();
        world
            .run_system_cached(nara_scene::spatial::propagate_spatial)
            .unwrap();
        let mut state = WorldInteractorState3d::default();
        state.extract(
            1.0,
            Default::default(),
            [exempt, movable].into_iter().map(|entity| {
                (
                    entity,
                    world.get::<WorldInteractor3d>(entity).unwrap(),
                    world.get::<GlobalTransform>(entity).unwrap(),
                )
            }),
        );
        app.update_with_delta(std::time::Duration::ZERO).unwrap();
        let world = app.world();
        let events = world.resource::<Messages<WorldOriginRebaseEvent>>();
        let event = *events.get_cursor().read(events).next().unwrap();
        let poses = world.resource::<WorldOriginRebasePoses3d>();
        state.rebase(&event, poses);
        assert!(state.rows().iter().all(|row| row.position_radius[0] == 3.0));
        state.rebase(&event, poses);
        assert!(state.rows().iter().all(|row| row.position_radius[0] == 3.0));
        state.extract(
            0.5,
            *world.resource::<WorldOriginOffset3d>(),
            [exempt, movable].into_iter().map(|entity| {
                (
                    entity,
                    world.get::<WorldInteractor3d>(entity).unwrap(),
                    world.get::<GlobalTransform>(entity).unwrap(),
                )
            }),
        );
        assert!(
            state
                .rows()
                .iter()
                .all(|row| row.velocity_strength[..3] == [0.0; 3])
        );
        state.rebase(&event, poses);
        assert!(state.rows().iter().all(|row| row.position_radius[0] == 3.0));
    }

    #[test]
    fn retains_all_samples_and_expires_velocity_history() {
        let mut state = WorldInteractorState3d::default();
        let mut world = nara_ecs::World::new();
        let samples: Vec<_> = (0..100)
            .map(|index| {
                (
                    world.spawn_empty().id(),
                    WorldInteractor3d::default(),
                    GlobalTransform::from_transform(Transform::from_xyz(index as f32, 0., 0.)),
                )
            })
            .collect();
        state.extract(
            1.0,
            Default::default(),
            samples
                .iter()
                .map(|(entity, interactor, transform)| (*entity, interactor, transform)),
        );
        assert_eq!(state.rows().len(), samples.len());
        for ((entity, row), (expected, _, transform)) in state.samples().zip(&samples) {
            assert_eq!(entity, *expected);
            assert_eq!(
                Vec3::from_slice(&row.position_radius),
                transform.translation()
            );
        }
        state.extract(1.0, Default::default(), std::iter::empty());
        assert!(state.previous.is_empty() && state.rows().is_empty());
    }
}
